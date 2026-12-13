//! Queued input: the item model, the lanes, admission, delivery batching,
//! and queue recovery.
use super::{
    emit_worker_event_with, json, oneshot, Arc, Duration, EventPump, Mutex, Notify, Result,
    SessionCore, Value, VecDeque, WorkerRecoveryJournal, AGENT_MESSAGE_SOURCE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Steering,
    FollowUp,
}

impl Lane {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Lane::Steering => "steering",
            Lane::FollowUp => "follow_up",
        }
    }
}

/// How long the close paths (`shutdown`, `kill`) wait for aborted side
/// question runs to queue their terminal cancelled events: headroom, not a gate.
pub(crate) const SIDE_QUESTION_SETTLE_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) const QUEUED_INPUT_SUSPENDED: &str =
    "Cannot admit a session action while queued session input is suspended.";

/// Whether a queued-input suspension still has work it is meant to hold. The
/// gate parks the rows that existed when it was set (user work); an agent-message
/// delivery that arrives during the hold rides it but never extends it, so agent
/// traffic cannot keep a session deaf on its own (issue #33).
pub(crate) fn hold_is_protected(core: &SessionCore) -> bool {
    core.steering
        .iter()
        .chain(core.follow_up.iter())
        .any(|item| item.agent_message.is_none())
}

/// The item's turn-execution class: items co-deliver as one batched turn only
/// within the same class; the direct-prompt hand-off never joins a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnPolicy {
    Queued,
    Injected,
    Direct,
}

impl TurnPolicy {
    /// The journal record's string form (`worker.recovery` queue
    /// snapshots); the restore maps it back through the same names.
    pub(crate) fn journal_value(self) -> &'static str {
        match self {
            TurnPolicy::Queued => "queued",
            TurnPolicy::Injected => "injected",
            TurnPolicy::Direct => "direct",
        }
    }
}

/// The turn-execution class restored from a wire `restore_actions` payload;
/// an absent or unknown policy restores as the queued class.
pub(crate) fn restored_turn_policy(payload: &Value) -> TurnPolicy {
    let timing = payload
        .get("executionPolicy")
        .and_then(|policy| policy.get("nextTurnContextTiming"))
        .and_then(Value::as_str);
    match timing {
        Some("preparation") => TurnPolicy::Direct,
        _ => TurnPolicy::Queued,
    }
}

/// The wire text of an aborted turn's settle (the `turn_end` error frame and
/// the waiting prompt's failure): aborted before an assistant message.
pub(crate) const ABORTED_TURN_SETTLE_ERROR: &str = "No response produced.";

/// The wire text of a prompt cancelled before delivery (the
/// queue-invisible abort path).
pub(crate) const PROMPT_ABORTED_BEFORE_DELIVERY: &str = "Prompt aborted before delivery.";

/// The wire text of a queued prompt deleted through a queue mutation (TS
/// `QueuedMessageError` verbatim).
pub(crate) const QUEUED_PROMPT_DELETED: &str = "Queued prompt was deleted before delivery.";

/// The typed settle of one queued prompt: the variants classify the
/// settle without reading the (provider-controllable) error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TurnSettle {
    Completed,
    Aborted,
    /// The prompt was withdrawn before delivery; the text is the
    /// wire-facing reason.
    Withdrawn(String),
    /// The turn settled with an error; the text surfaces to the waiting
    /// caller.
    Failed(String),
}

impl TurnSettle {
    /// The wire-facing failure text of the settle (`None` when the
    /// settle is a success).
    pub(crate) fn wire_error(&self) -> Option<String> {
        match self {
            TurnSettle::Completed => None,
            TurnSettle::Aborted => Some(ABORTED_TURN_SETTLE_ERROR.to_string()),
            TurnSettle::Withdrawn(text) | TurnSettle::Failed(text) => Some(text.clone()),
        }
    }
}

/// Priority is applied only at admission. Existing lane positions (including user
/// moves and restored snapshots) remain authoritative until another item arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuePriority {
    Human,
    Pinned,
    #[serde(other)]
    Background,
}

impl QueuePriority {
    fn rank(self) -> u8 {
        match self {
            Self::Background => 0,
            Self::Human => 1,
            Self::Pinned => 2,
        }
    }
}

/// Priority insertion: walk back only across a lower-priority suffix. Never
/// re-sort a lane (moves and restored order can cross; equal priorities stay FIFO).
pub(crate) fn enqueue_priority(lane: &mut VecDeque<QueuedItem>, item: QueuedItem) {
    let mut index = lane.len();
    while index > 0 && lane[index - 1].priority.rank() < item.priority.rank() {
        index -= 1;
    }
    lane.insert(index, item);
}

#[derive(Debug)]
pub(crate) struct QueuedItem {
    pub(crate) message: String,
    pub(crate) priority: QueuePriority,
    /// The labeled queue-strip row (the snapshot and the active-action
    /// label read it); the turn's prompt text stays `message`.
    pub(crate) preview: Option<String>,
    /// An injected custom row that replaces this turn's user message (the
    /// RLM child terminal notices ride the follow-up lane this way).
    pub(crate) custom_message: Option<Value>,
    /// The original agent-message text when this item came from an
    /// `agent_message` delivery (the markers remove queued items by).
    pub(crate) agent_message: Option<String>,
    /// The scheduler's queue key: a later fire replaces the queued
    /// item with the same key instead of stacking.
    pub(crate) queue_key: Option<String>,
    /// The prompt-admission id (the `cancel_prompt_admission`
    /// bookkeeping); `None` when it carried none.
    pub(crate) admission_id: Option<String>,
    /// Images attached to the prompt (wire `images`: base64 plus mime
    /// type).
    pub(crate) images: Vec<pa_agent::types::ImageContent>,
    /// User-named media paths (wire `mediaPaths`) expanded by the engine
    /// once the live model's input facts are known.
    pub(crate) media_paths: Vec<String>,
    pub(crate) done: Option<oneshot::Sender<TurnSettle>>,
    /// The item shows in the queue projection and projects the active-action
    /// phases; injected continuations and a direct prompt admission stay invisible.
    pub(crate) queue_visible: bool,
    /// The item's turn-execution class (see [`TurnPolicy`]): the batch
    /// gathering's compatibility gate.
    pub(crate) policy: TurnPolicy,
    /// Membership of the one-shot forced steering batch: armed items co-deliver as
    /// one batched turn even under "one-at-a-time". Never journaled.
    pub(crate) forced_batch: bool,
}

/// Parse the wire `images` array: entries without payload data or a
/// mime type are dropped, not failed — the text still admits.
pub(crate) fn parse_media_paths(payload: &Value) -> Vec<String> {
    let Some(paths) = payload.get("mediaPaths").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut parsed: Vec<String> = Vec::new();
    for path in paths.iter().filter_map(Value::as_str) {
        if !path.is_empty() && !parsed.iter().any(|seen| seen == path) {
            parsed.push(path.to_string());
        }
    }
    parsed
}

pub(crate) fn parse_prompt_images(payload: &Value) -> Vec<pa_agent::types::ImageContent> {
    let Some(images) = payload.get("images").and_then(Value::as_array) else {
        return Vec::new();
    };
    images
        .iter()
        .filter_map(|image| {
            if image.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            let data = image.get("data").and_then(Value::as_str)?;
            let mime_type = image.get("mimeType").and_then(Value::as_str)?;
            Some(pa_agent::types::ImageContent {
                data: data.to_string(),
                mime_type: mime_type.to_string(),
                rest: serde_json::Map::new(),
            })
        })
        .collect()
}

/// The pending queue lanes of a session (journal persistence payload): the
/// full parked rows, so recovery restores a queued heartbeat's component.
pub(crate) struct QueueLanes {
    pub(crate) steering: Vec<crate::journal::WorkerQueueItemRecord>,
    pub(crate) follow_up: Vec<crate::journal::WorkerQueueItemRecord>,
}

/// The wire `customMessage` of a prompt/follow-up command: an injected custom
/// row that replaces the turn's user row. `Err` rejects loudly — a malformed
/// notice must not degrade into a plain prompt.
pub(crate) fn parse_custom_message(value: Option<&Value>) -> Result<Option<Value>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let invalid = "Invalid customMessage: expected a custom message object with a customType";
    let Some(object) = value.as_object() else {
        return Err(invalid.to_string());
    };
    if object.get("role").and_then(Value::as_str) != Some("custom") {
        return Err(invalid.to_string());
    }
    let custom_type = object
        .get("customType")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty());
    if custom_type.is_none() {
        return Err(invalid.to_string());
    }
    Ok(Some(value.clone()))
}

/// One queue-lane recovery checkpoint: the verdict and the persisted
/// snapshot come from one locked read (no stale verdict).
#[derive(Clone, Copy)]
pub(crate) enum QueueCheckpoint {
    /// The lanes hold admitted live work: `busy = true`.
    Admitted { operation: &'static str },
    /// The verdict follows the lanes (`busy = lanes remain queued`); mutations
    /// with no TS record use it too, so the journal keeps no stale verdict.
    Settle { operation: &'static str },
}

/// Clear a withdrawn run's note before publishing an idle, empty queue.
/// Call while holding the core lock; summary readers take core then note too.
pub(crate) fn clear_withdrawn_progress_note(
    core: &SessionCore,
    engine: &dyn crate::engine::SessionEngine,
) {
    if !core.busy && core.steering.is_empty() && core.follow_up.is_empty() {
        engine.clear_progress_note();
    }
}

/// Write one queue-lane recovery checkpoint: under the recovery lock (then
/// the core lock) the lanes and the busy verdict record from the same read.
pub(crate) fn checkpoint_queue_recovery(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core_lock: &std::sync::Mutex<SessionCore>,
    checkpoint: QueueCheckpoint,
) {
    let mut guard = recovery.lock().unwrap();
    let Some(journal) = guard.as_mut() else {
        return;
    };
    // The lanes are read under the recovery lock (a microsecond core hold —
    // never across the journal's fsyncs): no persist interleaves this read.
    let (active_session_id, session_id, session_file, lanes, turn_in_flight) = {
        let core = core_lock.lock().unwrap();
        (
            core.active_session_id.clone(),
            core.store
                .as_ref()
                .map(|s| s.session_id().to_string())
                .unwrap_or_default(),
            core.store
                .as_ref()
                .map(|s| s.path.to_string_lossy().to_string()),
            queue_lanes(&core),
            core.busy,
        )
    };
    let (busy, operation) = match checkpoint {
        QueueCheckpoint::Admitted { operation } => (true, operation),
        // A settled verdict never comes from the lanes alone: a withdrawal landing
        // mid-turn must not flip the journal to idle while the turn still streams,
        // or a crash in that window parks live work.
        QueueCheckpoint::Settle { operation } => (
            turn_in_flight || !lanes.steering.is_empty() || !lanes.follow_up.is_empty(),
            operation,
        ),
    };
    // The verdict never publishes over a snapshot that did not
    // persist: the pair rides ONE durable append.
    let _ = journal.record_queue_checkpoint(
        &active_session_id,
        &session_id,
        session_file.as_deref(),
        busy,
        operation,
        &lanes.steering,
        &lanes.follow_up,
    );
}

pub(crate) const PLUGIN_EVENT_WAKE_PREFIX: &str = "plugin-event-wake@";

/// Event wakes are best-effort: they never enter the recovery journal and a
/// restart cannot replay one.
pub(crate) fn is_plugin_event_wake(item: &QueuedItem) -> bool {
    item.queue_key
        .as_deref()
        .is_some_and(|key| key.starts_with(PLUGIN_EVENT_WAKE_PREFIX))
}

pub(crate) fn plugin_event_wake_source(item: &QueuedItem) -> Option<(String, String)> {
    let rest = item
        .queue_key
        .as_deref()?
        .strip_prefix(PLUGIN_EVENT_WAKE_PREFIX)?;
    let mut parts = rest.split('@');
    Some((parts.next()?.to_string(), parts.next()?.to_string()))
}

fn plugin_event_wake_branch(item: &QueuedItem) -> Option<&str> {
    let rest = item
        .queue_key
        .as_deref()?
        .strip_prefix(PLUGIN_EVENT_WAKE_PREFIX)?;
    let mut parts = rest.split('@');
    let _plugin = parts.next()?;
    let _source = parts.next()?;
    parts.next()
}

pub(crate) fn queue_lanes(core: &SessionCore) -> QueueLanes {
    fn items(lane: &VecDeque<QueuedItem>) -> Vec<crate::journal::WorkerQueueItemRecord> {
        lane.iter()
            .filter(|item| !is_plugin_event_wake(item))
            .map(|item| crate::journal::WorkerQueueItemRecord {
                message: item.message.clone(),
                priority: Some(item.priority),
                preview: item.preview.clone(),
                custom_message: item.custom_message.clone(),
                queue_key: item.queue_key.clone(),
                queue_visible: item.queue_visible,
                policy: item.policy.journal_value().to_string(),
            })
            .collect()
    }
    QueueLanes {
        steering: items(&core.steering),
        follow_up: items(&core.follow_up),
    }
}

/// The lane's front item anchors the delivery; under queue mode "all" — or
/// the forced steering batch — the same-class prefix behind it joins as
/// co-delivered rows of ONE turn. A non-batchable front delivers solo.
pub(crate) fn gather_delivery_batch(core: &mut SessionCore, lane: Lane) -> Vec<QueuedItem> {
    let branch_ids = core
        .store
        .as_ref()
        .map(crate::session_store::SessionFile::branch_ids);
    let (items, mode) = match lane {
        Lane::Steering => (&mut core.steering, core.steering_mode.as_str()),
        Lane::FollowUp => (&mut core.follow_up, core.follow_up_mode.as_str()),
    };
    // An event wake captured the branch it was admitted on. A true branch
    // move makes it stale; descendants of the captured anchor are the same
    // branch (every turn appends a leaf).
    let mut stale = 0usize;
    while let Some(front) = items.get(stale) {
        let Some(branch) = plugin_event_wake_branch(front) else {
            break;
        };
        let same_branch = branch_ids.as_ref().is_some_and(|ids| ids.contains(branch));
        if same_branch {
            break;
        }
        stale += 1;
    }
    for _ in 0..stale {
        items.pop_front();
    }
    let Some(first) = items.front() else {
        return Vec::new();
    };
    // The armed set forces "all" only when the front item is armed; an un-armed
    // front disarms the batch once no armed item remains queued.
    let forced = lane == Lane::Steering && core.forced_all_steering && first.forced_batch;
    let mut batch = Vec::new();
    if lane == Lane::Steering
        && core.forced_all_steering
        && !forced
        && !items.iter().any(|item| item.forced_batch)
    {
        core.forced_all_steering = false;
    }
    if first.custom_message.is_some()
        || first.policy == TurnPolicy::Direct
        || crate::session_commands::parse_prompt_session_command(&first.message).is_some()
    {
        batch.push(items.pop_front().expect("front checked"));
        return batch;
    }
    let first_policy = first.policy;
    batch.push(items.pop_front().expect("front checked"));
    if forced || mode == "all" {
        while let Some(next) = items.front() {
            if next.policy != first_policy
                || next.custom_message.is_some()
                || (forced && !next.forced_batch)
                || crate::session_commands::parse_prompt_session_command(&next.message).is_some()
            {
                break;
            }
            batch.push(items.pop_front().expect("front checked"));
        }
    }
    batch
}

/// Queue snapshot restore from the worker recovery journal (crash/respawn
/// recovery): the latest persisted lanes for this session.
pub(crate) fn restore_queue_snapshot(
    journal: &WorkerRecoveryJournal,
    active_session_id: &str,
) -> (VecDeque<QueuedItem>, VecDeque<QueuedItem>) {
    fn pending(lanes: Vec<crate::journal::WorkerQueueItemRecord>) -> VecDeque<QueuedItem> {
        // Images on a queued prompt do not survive the restart; the
        // delivery rows ride the item record without them.
        lanes
            .into_iter()
            .map(|record| {
                let policy = record.policy();
                // The journal retains the custom row, including the original
                // body. Reconstruct the marker used by clear/pause/status.
                let agent_message = record.custom_message.as_ref().and_then(|row| {
                    (row.get("customType").and_then(Value::as_str) == Some(AGENT_MESSAGE_SOURCE))
                        .then(|| {
                            row.get("details")?
                                .get("message")?
                                .as_str()
                                .map(str::to_string)
                        })
                        .flatten()
                });
                QueuedItem {
                    preview: record.preview,
                    message: record.message,
                    priority: record.priority.unwrap_or_else(|| {
                        if record.custom_message.is_some() {
                            QueuePriority::Background
                        } else {
                            QueuePriority::Human
                        }
                    }),
                    custom_message: record.custom_message,
                    agent_message,
                    queue_key: record.queue_key,
                    admission_id: None,
                    images: Vec::new(),
                    media_paths: Vec::new(),
                    done: None,
                    queue_visible: record.queue_visible,
                    policy,
                    forced_batch: false,
                }
            })
            .collect()
    }

    let mut steering = VecDeque::new();
    let mut follow_up = VecDeque::new();
    if let Some((steering_lanes, follow_up_lanes)) =
        journal.latest_queue_snapshot(active_session_id)
    {
        steering = pending(steering_lanes);
        follow_up = pending(follow_up_lanes);
    }
    (steering, follow_up)
}

pub(crate) fn admit_goal_follow_up(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    work_notify: &Arc<Notify>,
    work: crate::engine::GoalTurnEndWork,
) {
    let (lane, follow_up) = match work {
        crate::engine::GoalTurnEndWork::BudgetLimitSteer(follow_up) => (Lane::Steering, follow_up),
        crate::engine::GoalTurnEndWork::Continuation(follow_up) => (Lane::FollowUp, follow_up),
    };
    if let Some(goal) = &follow_up.goal_update {
        emit_worker_event_with(core, events, json!({ "type": "goal_update", "goal": goal }));
    }
    {
        let mut core = core.lock().unwrap();
        let item = QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: follow_up.request.message,
            custom_message: follow_up.request.custom_message,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: follow_up.request.images,
            media_paths: Vec::new(),
            done: None,
            queue_visible: false,
            policy: TurnPolicy::Injected,
            forced_batch: false,
        };
        match lane {
            Lane::Steering => enqueue_priority(&mut core.steering, item),
            Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
        }
    }
    // The admission checkpoint: an idle admission is live work the
    // journal must prove.
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: match lane {
                Lane::Steering => "steer_queued",
                Lane::FollowUp => "follow_up_queued",
            },
        },
    );
    // The runner re-checks the queue at its loop head, so the minted
    // turn runs as the next admitted turn.
    work_notify.notify_one();
}

/// Admit one detached kernel bash completion notice: the row queues on the
/// steering lane (busy sessions keep a visible steer row, idle sessions wake
/// into it); a crash before the delivery revives with the row replaying.
pub(crate) fn admit_bash_completion_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<Notify>,
    notice: &crate::engine::BashCompletionNotice,
    session_is_closed: impl Fn() -> bool,
) {
    let row = pa_core::session_engine::messages::create_async_bash_completion_message(
        notice.pid,
        &notice.command,
        notice.exit_code,
        crate::util::now_ms(),
    );
    let content = match &row.content {
        pa_types::ai::UserContent::Text(text) => text.clone(),
        pa_types::ai::UserContent::Blocks(_) => String::new(),
    };
    // The busy sample and the push share ONE critical section: a turn starting
    // between them would queue an invisible row for a busy session.
    let mut core_guard = core.lock().unwrap();
    // A notice that raced past the sink's first check is refused here or wiped
    // by the close's clear — never a completion turn for a closed session.
    if session_is_closed() {
        return;
    }
    let (policy, queue_visible) = if core_guard.busy {
        (TurnPolicy::Queued, true)
    } else {
        (TurnPolicy::Injected, false)
    };
    {
        core_guard.steering.push_back(QueuedItem {
            priority: QueuePriority::Background,
            // The queue strip's labeled preview (TS `previewLabel`).
            preview: Some(format!(
                "{}: {content}",
                pa_core::session_engine::messages::ASYNC_BASH_COMPLETION_PREVIEW_LABEL
            )),
            message: content,
            custom_message: Some(crate::session_commands::custom_message_value(&row)),
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            media_paths: Vec::new(),
            done: None,
            queue_visible,
            policy,
            forced_batch: false,
        });
    }
    // The checkpoint re-locks the core (documented order: recovery lock
    // first), so the admission's guard must release first.
    drop(core_guard);
    // The busy-evidence checkpoint: the notice is undelivered live
    // work until its turn settles.
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "steer_queued",
        },
    );
    work_notify.notify_one();
}

/// Withdraw one queued bash completion notice: the kernel read the result
/// before the notice delivered (pids are reused, so the command disambiguates).
pub(crate) fn withdraw_bash_completion_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    notice: &crate::engine::BashConsumedNotice,
    engine: Option<&dyn crate::engine::SessionEngine>,
) {
    let removed = {
        let mut core_guard = core.lock().unwrap();
        let before = core_guard.steering.len() + core_guard.follow_up.len();
        // The front-most match across the two lanes, never the
        // whole set.
        let mut withdrawn = false;
        let mut withdraw_one = |item: &QueuedItem| {
            if !withdrawn && is_bash_completion_notice_for(item, notice) {
                withdrawn = true;
                false
            } else {
                true
            }
        };
        core_guard.steering.retain(&mut withdraw_one);
        core_guard.follow_up.retain(withdraw_one);
        if let Some(engine) = engine {
            clear_withdrawn_progress_note(&core_guard, engine);
        }
        before != core_guard.steering.len() + core_guard.follow_up.len()
    };
    if removed {
        // The withdrawal refreshes the verdict so a consumed notice cannot keep
        // busy=true promising a revive the withdrawn row would replay.
        checkpoint_queue_recovery(
            recovery,
            core,
            QueueCheckpoint::Settle {
                operation: "queue_purged",
            },
        );
    }
}

/// Whether one queued item is the completion notice for this pid+command
/// (the details carry both — pids alone are reused).
fn is_bash_completion_notice_for(
    item: &QueuedItem,
    notice: &crate::engine::BashConsumedNotice,
) -> bool {
    let Some(row) = item.custom_message.as_ref() else {
        return false;
    };
    if row.get("customType").and_then(Value::as_str)
        != Some(pa_core::session_engine::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE)
    {
        return false;
    }
    let details = row.get("details").unwrap_or(&Value::Null);
    details.get("pid").and_then(Value::as_u64) == Some(u64::from(notice.pid))
        && details.get("command").and_then(Value::as_str) == Some(notice.command.as_str())
}

/// The queue adapter for a plugin event wake. The durable row is already on
/// the session; this only schedules (or coalesces) the best-effort turn.
pub(crate) struct EventWakeSink {
    /// Weak: a sink cached by an engine, event service, or plugin must never
    /// keep the canonical session core (and its runtime lease) alive.
    pub(crate) core: std::sync::Weak<Mutex<SessionCore>>,
    pub(crate) work_notify: Arc<Notify>,
    pub(crate) engine: std::sync::Weak<crate::agent_engine::AgentSessionEngine>,
}

fn admit_plugin_event_wake(
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Notify,
    wake: &pa_core::session_engine::plugin_events::PluginEventWake,
    session_is_closed: impl Fn() -> bool,
) -> bool {
    let mut core = core
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if session_is_closed() {
        return false;
    }
    let same_branch = wake.branch_id.as_deref().is_none_or(|branch| {
        core.store
            .as_ref()
            .is_some_and(|store| store.branch_contains(branch))
    });
    if !same_branch {
        return false;
    }
    let prefix = format!("{}@{}@", wake.plugin, wake.source);
    let mut coalesced = false;
    core.steering.retain(|item| {
        let hit = item.queue_key.as_deref().is_some_and(|key| {
            key.starts_with(PLUGIN_EVENT_WAKE_PREFIX)
                && key[PLUGIN_EVENT_WAKE_PREFIX.len()..].starts_with(&prefix)
        });
        coalesced |= hit;
        !hit
    });
    core.follow_up.retain(|item| {
        let hit = item.queue_key.as_deref().is_some_and(|key| {
            key.starts_with(PLUGIN_EVENT_WAKE_PREFIX)
                && key[PLUGIN_EVENT_WAKE_PREFIX.len()..].starts_with(&prefix)
        });
        coalesced |= hit;
        !hit
    });
    let busy = core.busy;
    let queue_key = format!(
        "{PLUGIN_EVENT_WAKE_PREFIX}{}@{}@{}",
        wake.plugin,
        wake.source,
        wake.branch_id.as_deref().unwrap_or_default()
    );
    core.steering.push_back(QueuedItem {
        priority: QueuePriority::Background,
        preview: Some(format!("Plugin event: {}", wake.source)),
        message: wake.prompt.clone(),
        // The canonical row is a host-owned custom turn, never a user-role
        // message the human did not write. Projection skips it; the durable
        // plugin_event row carries the untrusted content.
        custom_message: Some(serde_json::json!({
            "role": "custom",
            "customType": pa_core::session_engine::plugin_events::PLUGIN_EVENT_WAKE_CUSTOM_TYPE,
            "content": [{"type": "text", "text": wake.prompt.clone()}],
            "display": false,
            "timestamp": crate::util::now_ms(),
            "details": {
                "plugin": wake.plugin,
                "source": wake.source,
                "eventId": wake.event_id,
                "mode": wake.mode.as_str(),
            },
        })),
        agent_message: None,
        queue_key: Some(queue_key),
        admission_id: None,
        images: Vec::new(),
        media_paths: Vec::new(),
        done: None,
        queue_visible: busy
            && wake.mode == pa_core::session_engine::plugin_events::PluginEventMode::Prompt,
        policy: if busy {
            TurnPolicy::Queued
        } else {
            TurnPolicy::Injected
        },
        forced_batch: false,
    });
    // The queue row alone does not start anything: an idle worker needs the
    // same notify the user-prompt and bash-completion paths use.
    work_notify.notify_one();
    coalesced
}

impl pa_core::session_engine::plugin_events::PluginEventWakeSink for EventWakeSink {
    fn deliver(&self, wake: pa_core::session_engine::plugin_events::PluginEventWake) -> bool {
        let Some(engine) = self.engine.upgrade() else {
            return false;
        };
        let Some(core) = self.core.upgrade() else {
            return false;
        };
        admit_plugin_event_wake(&core, &self.work_notify, &wake, || {
            engine.session_is_closed()
        })
    }

    fn lower(
        &self,
        plugin: &str,
        source: &str,
        mode: pa_core::session_engine::plugin_events::PluginEventMode,
    ) {
        use pa_core::session_engine::plugin_events::{wake_prompt, PluginEventMode};
        let prefix = format!("{plugin}@{source}@");
        let Some(core) = self.core.upgrade() else {
            return;
        };
        let mut core = core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = |item: &QueuedItem| {
            item.queue_key.as_deref().is_some_and(|key| {
                key.starts_with(PLUGIN_EVENT_WAKE_PREFIX)
                    && key[PLUGIN_EVENT_WAKE_PREFIX.len()..].starts_with(&prefix)
            })
        };
        if mode == PluginEventMode::Observe {
            core.steering.retain(|item| !matches(item));
            core.follow_up.retain(|item| !matches(item));
            return;
        }
        let prompt = wake_prompt(mode);
        let busy = core.busy;
        let retarget = |item: &mut QueuedItem| {
            if !matches(item) {
                return;
            }
            item.message = prompt.into();
            item.preview = Some(format!("Plugin event: {source}"));
            item.queue_visible = false;
            item.policy = if busy {
                TurnPolicy::Queued
            } else {
                TurnPolicy::Injected
            };
            if let Some(custom) = item.custom_message.as_mut() {
                custom["content"] = serde_json::json!([{"type": "text", "text": prompt}]);
                custom["details"]["mode"] = serde_json::Value::String(mode.as_str().into());
            }
        };
        for item in &mut core.steering {
            retarget(item);
        }
        for item in &mut core.follow_up {
            retarget(item);
        }
    }
}

#[cfg(test)]
mod plugin_event_wake_tests {
    use super::*;

    fn wake(
        source: &str,
        mode: pa_core::session_engine::plugin_events::PluginEventMode,
    ) -> pa_core::session_engine::plugin_events::PluginEventWake {
        pa_core::session_engine::plugin_events::PluginEventWake {
            plugin: "evt".into(),
            source: source.into(),
            event_id: "id".into(),
            consent_id: "consent".into(),
            branch_id: None,
            mode,
            prompt: "review".into(),
        }
    }

    #[test]
    fn a_burst_replaces_one_pending_wake_per_source() {
        let core = Arc::new(Mutex::new(SessionCore::test_core(None, String::new())));
        let react = wake(
            "mpv",
            pa_core::session_engine::plugin_events::PluginEventMode::React,
        );
        let notify = Notify::new();
        admit_plugin_event_wake(&core, &notify, &react, || false);
        admit_plugin_event_wake(&core, &notify, &react, || false);
        admit_plugin_event_wake(&core, &notify, &react, || false);
        let core = core.lock().unwrap();
        assert_eq!(core.steering.len(), 1);
        assert_eq!(core.follow_up.len(), 0);
        let item = core.steering.front().unwrap();
        assert!(is_plugin_event_wake(item));
        let custom = item.custom_message.as_ref().unwrap();
        assert_eq!(
            custom.get("role").and_then(serde_json::Value::as_str),
            Some("custom")
        );
        assert_eq!(
            custom.get("customType").and_then(serde_json::Value::as_str),
            Some(pa_core::session_engine::plugin_events::PLUGIN_EVENT_WAKE_CUSTOM_TYPE)
        );
    }

    #[test]
    fn lowering_prompt_to_react_rewrites_the_pending_wake() {
        use pa_core::session_engine::plugin_events::{wake_prompt, PluginEventMode};
        let core = Arc::new(Mutex::new(SessionCore::test_core(None, String::new())));
        let notify = Notify::new();
        admit_plugin_event_wake(
            &core,
            &notify,
            &wake("mpv", PluginEventMode::Prompt),
            || false,
        );
        let sink = EventWakeSink {
            core: Arc::downgrade(&core),
            work_notify: Arc::new(Notify::new()),
            engine: std::sync::Weak::new(),
        };
        pa_core::session_engine::plugin_events::PluginEventWakeSink::lower(
            &sink,
            "evt",
            "mpv",
            PluginEventMode::React,
        );
        let core = core.lock().unwrap();
        let item = core.steering.front().expect("one retained reaction");
        assert_eq!(item.message, wake_prompt(PluginEventMode::React));
        assert!(!item.queue_visible);
        let custom = item.custom_message.as_ref().unwrap();
        assert_eq!(
            custom["details"]["mode"].as_str(),
            Some("react"),
            "queued wake metadata follows the lowered ceiling"
        );
        assert_eq!(
            custom["content"][0]["text"].as_str(),
            Some(wake_prompt(PluginEventMode::React))
        );
    }

    #[test]
    fn event_wakes_are_not_journaled() {
        let core = SessionCore::test_core(None, String::new());
        let lanes = queue_lanes(&core);
        assert!(lanes.steering.is_empty() && lanes.follow_up.is_empty());
    }
}
