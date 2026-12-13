//! The scheduling surface: the worker arms for the cron/heartbeat catalog,
//! the per-session artifact store, and the scheduler that fires due jobs
//! into the session queue. Deviation: TS `promptHeartbeat` steers a running
//! turn mid-stream; this port's lanes deliver at the next turn boundary.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};

use pa_core::cron::scheduler::{AgentCronScheduler, AgentCronSchedulerHooks};
use pa_core::cron::store::{
    AgentCronJobStore, CancelJobsFilter, CreateAgentCronJobInput, HeartbeatManagementAction,
    SessionBinding,
};
use pa_core::cron::trigger::{
    context_trigger_action, idle_trigger_due, ContextTriggerAction, HookTrigger,
    CONTEXT_TRIGGER_COOLDOWN_MS,
};
use pa_core::cron::{
    is_heartbeat_cron_job, normalize_heartbeat_delivery_mode, normalize_heartbeat_schedule,
    parse_iso_millis, should_defer_heartbeat_cron_job, AgentCronJob, DeliveryMode,
    HeartbeatSessionActivity, JobStatus,
};

use crate::engine::SessionEngine;
use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::{QueuedItem, SessionCore, Worker};

/// How long a fire waits for its turn to settle before answering the scheduler with a skip (a stuck
/// turn must not pin the dispatch lane forever).
const FIRE_SETTLE_TIMEOUT_MS: u64 = 15 * 60 * 1000;

/// The session-artifact directory for one session file: the agent's artifacts tree keyed by id.
pub(crate) fn session_artifact_dir(session_file: &Path, session_id: &str) -> Option<PathBuf> {
    pa_core::session::artifacts::session_artifact_dir(session_file.parent()?, session_id)
}

/// The scheduler hooks: how a claimed job reaches this session.
pub(crate) struct QueueHooks {
    core: Arc<Mutex<SessionCore>>,
    work_notify: Arc<Notify>,
    user_bash: Arc<crate::user_bash::UserBash>,
    store: Arc<AgentCronJobStore>,
    /// The worker recovery journal (the fire checkpoint's busy evidence).
    recovery: Arc<Mutex<Option<crate::journal::WorkerRecoveryJournal>>>,
    /// The live session engine, for context-usage samples. Weak: the engine
    /// holds the heartbeat mutation hook, which holds this worker's
    /// [`ScheduledJobs`]; a strong edge would close that cycle.
    engine: Mutex<Option<Weak<dyn SessionEngine>>>,
}

/// One settled compaction attempt, captured from the turn's engine events
/// or from a manual `/compact` run.
#[derive(Debug, Clone)]
pub(crate) struct CompactionObservation {
    pub(crate) outcome: &'static str,
    pub(crate) entry: Value,
    /// The failure text for a failed attempt, when the event carries one.
    pub(crate) error: Option<String>,
}

impl CompactionObservation {
    pub(crate) fn from_event(event: &Value, entry: &Value) -> Self {
        let aborted = event.get("aborted").and_then(Value::as_bool) == Some(true);
        let error = event
            .get("errorMessage")
            .and_then(Value::as_str)
            .map(str::to_string);
        let warning = event.get("errorSeverity").and_then(Value::as_str) == Some("warning");
        let outcome = if event.get("result").is_some() && !aborted {
            "ran"
        } else if aborted {
            "aborted"
        } else if warning {
            "skipped"
        } else if error.is_some() {
            "failed"
        } else {
            "skipped"
        };
        Self {
            outcome,
            entry: entry.clone(),
            error: if outcome == "failed" { error } else { None },
        }
    }

    pub(crate) fn from_outcome(outcome: &crate::engine::CompactionOutcome) -> Self {
        match outcome {
            crate::engine::CompactionOutcome::Compacted { run } => Self {
                outcome: "ran",
                entry: run.entry.clone(),
                error: None,
            },
            crate::engine::CompactionOutcome::Skipped { .. } => Self {
                outcome: "skipped",
                entry: Value::Null,
                error: None,
            },
            crate::engine::CompactionOutcome::Aborted => Self {
                outcome: "aborted",
                entry: Value::Null,
                error: None,
            },
            crate::engine::CompactionOutcome::Failed { error } => Self {
                outcome: "failed",
                entry: Value::Null,
                error: Some(error.clone()),
            },
        }
    }
}

impl QueueHooks {
    /// The session's activity snapshot: busy flags off the core plus the bash slot.
    fn activity(&self) -> HeartbeatSessionActivity {
        let core = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        HeartbeatSessionActivity {
            is_streaming: core.busy,
            is_compacting: core.compacting,
            // The abort flag the retry lane reads: the closest live signal
            // for an in-flight retry.
            is_retrying: core.retry_abort_requested,
            is_bash_running: self.user_bash.is_running(),
            has_pending_session_work: !core.pending_next_turn.is_empty(),
            unfinished_action_count: core.steering.len() + core.follow_up.len(),
        }
    }
}

impl QueueHooks {
    /// A persisted job may only fire at a session that still exists — file
    /// present, still the job's session, still `active`.
    fn persisted_target_gone(job: &AgentCronJob) -> bool {
        if job.session_file.is_empty() {
            return true;
        }
        match crate::session_store::read_session_info(Path::new(&job.session_file)) {
            None => true,
            Some(info) => info.id != job.session_id || info.state.as_deref() != Some("active"),
        }
    }

    /// The failed-runnable cancel: the store cancels the dead session's whole
    /// job set by file, so the artifact never re-fires.
    fn cancel_jobs_for_dead_target(&self, job: &AgentCronJob) -> anyhow::Result<()> {
        self.store.cancel_jobs_for_session(
            &CancelJobsFilter {
                active_session_id: None,
                session_id: None,
                session_file: Some(job.session_file.clone()),
            },
            crate::util::now_ms(),
        )?;
        Ok(())
    }
}

impl QueueHooks {
    /// Attach the live session engine for context-usage samples. The weak
    /// edge keeps the engine's heartbeat mutation hook from closing a
    /// reference cycle through this worker.
    pub(crate) fn set_engine(&self, engine: &Arc<dyn SessionEngine>) {
        *self
            .engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(engine));
    }

    /// The live session's id when a worker has been created and is not
    /// shutting down.
    fn trigger_session_id(&self) -> Option<String> {
        let core = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (core.created && !core.shutdown_requested).then(|| core.active_session_id.clone())
    }

    /// A trigger may deliver while the session is live and not holding
    /// parked input behind a deliberate suspension. A held session defers
    /// crossings; events that cannot be replayed are dropped.
    fn can_deliver_trigger(&self) -> bool {
        let core = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        core.created && !core.shutdown_requested && !core.queued_input_suspended
    }

    async fn context_percent(&self) -> Option<f64> {
        let engine = {
            let guard = self
                .engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.as_ref().and_then(Weak::upgrade)
        }?;
        match engine.live_context_usage().await {
            Ok(Some(usage)) => usage.percent,
            _ => None,
        }
    }

    /// Fire one trigger row durably, then hand the prompt to the session
    /// queue as a best-effort wake.
    fn fire_trigger_job(
        &self,
        job: &AgentCronJob,
        detail: &str,
        now: u64,
        armed: Option<bool>,
    ) -> bool {
        if !self.can_deliver_trigger() {
            return false;
        }
        let updated = match self.store.record_trigger_fired(&job.id, now, armed) {
            Ok(Some(updated)) => updated,
            Ok(None) => return false,
            Err(error) => {
                eprintln!("pa-daemon: hook trigger row persist failed: {error:#}");
                return false;
            }
        };
        self.enqueue_trigger(&updated, detail)
    }

    /// Park one trigger prompt on the heartbeat lane. The row is already
    /// durable; a failed enqueue leaves the attempt recorded.
    fn enqueue_trigger(&self, job: &AgentCronJob, detail: &str) -> bool {
        let trigger = job.trigger.as_deref().unwrap_or("hook");
        let message = format!("[hook: {trigger}]\n\n{detail}\n\n{}", job.prompt);
        let preview = Some(format!("Hook {trigger}"));
        let queue_key = Some(format!("heartbeat:{}", job.id));
        let rides_steering = !matches!(job.delivery_mode, Some(DeliveryMode::FollowUp));
        {
            let mut core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !core.created
                || core.shutdown_requested
                || core.queued_input_suspended
                || job.status != JobStatus::Active
            {
                return false;
            }
            if let Some(key) = &queue_key {
                core.steering
                    .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
                core.follow_up
                    .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
            }
            let lane = if rides_steering {
                &mut core.steering
            } else {
                &mut core.follow_up
            };
            crate::worker::enqueue_priority(
                lane,
                QueuedItem {
                    priority: crate::worker::QueuePriority::Background,
                    message,
                    preview,
                    custom_message: None,
                    agent_message: None,
                    admission_id: None,
                    images: Vec::new(),
                    media_paths: Vec::new(),
                    queue_key,
                    done: None,
                    queue_visible: true,
                    policy: crate::worker::TurnPolicy::Injected,
                    forced_batch: false,
                },
            );
        }
        crate::worker::checkpoint_queue_recovery(
            &self.recovery,
            &self.core,
            crate::worker::QueueCheckpoint::Admitted {
                operation: if rides_steering {
                    "steer_queued"
                } else {
                    "follow_up_queued"
                },
            },
        );
        self.work_notify.notify_one();
        true
    }

    fn last_context_delivery(jobs: &[AgentCronJob]) -> Option<u64> {
        jobs.iter()
            .filter(|job| {
                job.trigger
                    .as_deref()
                    .and_then(|text| HookTrigger::parse(text).ok())
                    .is_some_and(|trigger| trigger.is_context())
            })
            .filter_map(|job| job.last_run_at.as_deref().and_then(parse_iso_millis))
            .max()
    }

    fn cooldown_allows(last: Option<u64>, now: u64) -> bool {
        last.is_none_or(|last| now.saturating_sub(last) >= CONTEXT_TRIGGER_COOLDOWN_MS)
    }

    fn compaction_detail(observation: &CompactionObservation) -> String {
        let entry = observation
            .entry
            .get("firstKeptEntryId")
            .and_then(Value::as_str)
            .or_else(|| observation.entry.get("id").and_then(Value::as_str))
            .unwrap_or("none");
        match observation.error.as_deref() {
            Some(error) => format!(
                "Outcome: {}\nError: {error}\nEntry: {entry}",
                observation.outcome
            ),
            None => format!("Outcome: {}\nEntry: {entry}", observation.outcome),
        }
    }

    /// Observe a worker bind: a brand-new session fires `session:start`,
    /// an opened one `session:resume`. `lastRunAt` makes either fire once
    /// per session, across worker restarts.
    pub(crate) fn observe_session(&self, resumed: bool, now: u64) {
        let Some(active_session_id) = self.trigger_session_id() else {
            return;
        };
        let wanted = if resumed {
            HookTrigger::SessionResume
        } else {
            HookTrigger::SessionStart
        };
        for job in self.store.list_hook_triggers(&active_session_id) {
            let Some(trigger) = job
                .trigger
                .as_deref()
                .and_then(|text| HookTrigger::parse(text).ok())
            else {
                continue;
            };
            if trigger != wanted || job.last_run_at.is_some() {
                continue;
            }
            let detail = if resumed {
                "Session resumed."
            } else {
                "Session started."
            };
            self.fire_trigger_job(&job, detail, now, None);
        }
    }

    /// Observe one manual compaction attempt.
    pub(crate) fn observe_compaction(&self, observation: &CompactionObservation, now: u64) {
        let Some(active_session_id) = self.trigger_session_id() else {
            return;
        };
        let jobs = self.store.list_hook_triggers(&active_session_id);
        let mut last_delivery = Self::last_context_delivery(&jobs);
        if !Self::cooldown_allows(last_delivery, now) {
            return;
        }
        let detail = Self::compaction_detail(observation);
        for job in &jobs {
            if job
                .trigger
                .as_deref()
                .and_then(|text| HookTrigger::parse(text).ok())
                != Some(HookTrigger::CompactionSettled)
            {
                continue;
            }
            if Self::cooldown_allows(last_delivery, now)
                && self.fire_trigger_job(job, &detail, now, None)
            {
                last_delivery = Some(now);
            }
        }
    }

    /// Observe a settled turn: compaction attempts, then context crossings,
    /// then due idle triggers. Context and compaction share one delivery
    /// cooldown; a crossing is still consumed while the cooldown holds.
    pub(crate) async fn observe_settled_turn(
        &self,
        compactions: Vec<CompactionObservation>,
        now: u64,
    ) {
        let Some(active_session_id) = self.trigger_session_id() else {
            return;
        };
        {
            let mut core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core.last_activity_ms = now;
        }
        let jobs = self.store.list_hook_triggers(&active_session_id);
        let mut last_delivery = Self::last_context_delivery(&jobs);

        for observation in compactions {
            if !Self::cooldown_allows(last_delivery, now) {
                break;
            }
            let detail = Self::compaction_detail(&observation);
            for job in &jobs {
                if job
                    .trigger
                    .as_deref()
                    .and_then(|text| HookTrigger::parse(text).ok())
                    != Some(HookTrigger::CompactionSettled)
                {
                    continue;
                }
                if Self::cooldown_allows(last_delivery, now)
                    && self.fire_trigger_job(job, &detail, now, None)
                {
                    last_delivery = Some(now);
                }
            }
        }

        let context_jobs: Vec<(AgentCronJob, HookTrigger)> = jobs
            .iter()
            .filter_map(|job| {
                let trigger = job
                    .trigger
                    .as_deref()
                    .and_then(|text| HookTrigger::parse(text).ok())?;
                matches!(trigger, HookTrigger::Context { .. }).then(|| (job.clone(), trigger))
            })
            .collect();
        if !context_jobs.is_empty() {
            if let Some(percent) = self.context_percent().await {
                for (job, trigger) in context_jobs {
                    let HookTrigger::Context {
                        threshold,
                        hysteresis,
                    } = trigger
                    else {
                        continue;
                    };
                    match context_trigger_action(percent, threshold, hysteresis, job.trigger_armed)
                    {
                        ContextTriggerAction::None => {}
                        ContextTriggerAction::Rearm => {
                            let _ = self.store.set_trigger_armed(&job.id, true, now);
                        }
                        ContextTriggerAction::Fire => {
                            if !self.can_deliver_trigger() {
                                continue;
                            }
                            let detail =
                                format!("Context usage: {percent:.0}% (threshold {threshold}%)");
                            if Self::cooldown_allows(last_delivery, now) {
                                if self.fire_trigger_job(&job, &detail, now, Some(false)) {
                                    last_delivery = Some(now);
                                }
                            } else {
                                // The crossing happened; consume it so a long
                                // turn above the threshold never fires twice.
                                let _ = self.store.set_trigger_armed(&job.id, false, now);
                            }
                        }
                    }
                }
            }
        }

        self.fire_idle_triggers_for(&active_session_id, now);
    }

    /// Fire every idle trigger whose interval elapsed. Idle is a settled
    /// turn with no attached client and no queued or compacting work.
    pub(crate) fn fire_idle_triggers(&self, now: u64) {
        let Some(active_session_id) = self.trigger_session_id() else {
            return;
        };
        self.fire_idle_triggers_for(&active_session_id, now);
    }

    fn fire_idle_triggers_for(&self, active_session_id: &str, now: u64) {
        let (last_activity, ready) = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                core.last_activity_ms,
                core.created
                    && !core.shutdown_requested
                    && !core.queued_input_suspended
                    && !core.compacting
                    && !core.busy
                    && core.attached_client_ids.is_empty()
                    && core.steering.is_empty()
                    && core.follow_up.is_empty()
                    && core.pending_next_turn.is_empty(),
            )
        };
        if !ready {
            return;
        }
        for job in self.store.list_hook_triggers(active_session_id) {
            let Some(HookTrigger::Idle { interval_ms }) = job
                .trigger
                .as_deref()
                .and_then(|text| HookTrigger::parse(text).ok())
            else {
                continue;
            };
            let last_run = job.last_run_at.as_deref().and_then(parse_iso_millis);
            if !idle_trigger_due(now, last_activity, last_run, interval_ms) {
                continue;
            }
            let detail = format!(
                "Idle for {} with no attached client.",
                job.trigger.as_deref().unwrap_or("the interval")
            );
            self.fire_trigger_job(&job, &detail, now, None);
        }
    }

    /// The earliest idle trigger deadline, or `None` while the session is
    /// attached, busy, or has no idle trigger.
    pub(crate) fn next_idle_deadline(&self) -> Option<std::time::Duration> {
        let active_session_id = self.trigger_session_id()?;
        let (ready, last_activity) = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                !core.compacting
                    && !core.busy
                    && core.attached_client_ids.is_empty()
                    && core.steering.is_empty()
                    && core.follow_up.is_empty()
                    && core.pending_next_turn.is_empty()
                    && !core.queued_input_suspended,
                core.last_activity_ms,
            )
        };
        if !ready {
            return None;
        }
        let now = crate::util::now_ms();
        let last_activity = if last_activity == 0 {
            now
        } else {
            last_activity
        };
        self.store
            .list_hook_triggers(&active_session_id)
            .into_iter()
            .filter_map(|job| {
                let HookTrigger::Idle { interval_ms } = job
                    .trigger
                    .as_deref()
                    .and_then(|text| HookTrigger::parse(text).ok())?
                else {
                    return None;
                };
                let last_run = job.last_run_at.as_deref().and_then(parse_iso_millis);
                let due_at = last_activity
                    .max(last_run.unwrap_or(0))
                    .saturating_add(interval_ms);
                Some(std::time::Duration::from_millis(due_at.saturating_sub(now)))
            })
            .min()
    }
}

impl AgentCronSchedulerHooks for QueueHooks {
    async fn run_job(&self, job: &AgentCronJob) -> anyhow::Result<Option<&'static str>> {
        // A persisted job whose target is no longer live (killed — `archived` — or deleted)
        // cancels the session's jobs and skips: a fire can never revive a stopped session.
        if Self::persisted_target_gone(job) {
            self.cancel_jobs_for_dead_target(job)?;
            return Ok(Some("skipped"));
        }
        let activity = self.activity();
        if should_defer_heartbeat_cron_job(job, &activity) {
            return Ok(Some("skipped"));
        }
        let (done_tx, done_rx) = oneshot::channel();
        let heartbeat = is_heartbeat_cron_job(job);
        let queue_key = heartbeat.then(|| format!("heartbeat:{}", job.id));
        // A heartbeat rides its delivery-mode lane; a plain cron job queues on the follow-up lane.
        let rides_steering =
            heartbeat && !matches!(job.delivery_mode, Some(DeliveryMode::FollowUp));
        {
            let mut core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !core.created || core.shutdown_requested || job.status != JobStatus::Active {
                return Ok(Some("skipped"));
            }
            // TS cron fires resume the suspension before admission (`resumeIfIdle: true`): a
            // fire on a post-abort/post-compact session is a resume site.
            core.queued_input_suspended = false;
            // The TS `heartbeat:<id>` queue key: a later fire replaces the queued one instead of
            // stacking.
            if let Some(key) = &queue_key {
                core.steering
                    .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
                core.follow_up
                    .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
            }
            let lane = if rides_steering {
                &mut core.steering
            } else {
                &mut core.follow_up
            };
            // A heartbeat fire delivers through `promptHeartbeat`: the turn IS
            // the injected `heartbeat_prompt` custom row, a plain cron job a regular prompt.
            let (message, preview, custom_message) = if heartbeat {
                let row = pa_core::session_engine::messages::create_heartbeat_prompt_message(
                    job,
                    crate::util::now_ms(),
                );
                let content = row.content.text();
                // The parked row reads `Heartbeat prompt: <content>`, while the
                // active-action label keeps the raw content.
                let preview = format!(
                    "{}: {content}",
                    pa_core::session_engine::messages::HEARTBEAT_PROMPT_PREVIEW_LABEL
                );
                (
                    content,
                    Some(preview),
                    Some(crate::session_commands::custom_message_value(&row)),
                )
            } else {
                (job.prompt.clone(), None, None)
            };
            crate::worker::enqueue_priority(
                lane,
                QueuedItem {
                    priority: crate::worker::QueuePriority::Background,
                    message,
                    preview,
                    custom_message,
                    agent_message: None,
                    admission_id: None,
                    images: Vec::new(),
                    media_paths: Vec::new(),
                    queue_key,
                    done: Some(done_tx),
                    queue_visible: true,
                    policy: crate::worker::TurnPolicy::Injected,
                    forced_batch: false,
                },
            );
        }
        // The fire checkpoint (busy=true): a scheduled prompt runs unattended —
        // a crash mid-fire must revive the worker.
        crate::worker::checkpoint_queue_recovery(
            &self.recovery,
            &self.core,
            crate::worker::QueueCheckpoint::Admitted {
                operation: if rides_steering {
                    "steer_queued"
                } else {
                    "follow_up_queued"
                },
            },
        );
        self.work_notify.notify_one();
        match tokio::time::timeout(
            std::time::Duration::from_millis(FIRE_SETTLE_TIMEOUT_MS),
            done_rx,
        )
        .await
        {
            // The typed settle classifies the fire (never the error text): a
            // settled or failed turn counts as a run (the failure backoff
            // stretches the next fire; deviation: TS re-fires per schedule);
            // an aborted turn is a clean run; a withdrawn fire skips, no backoff.
            Ok(Ok(settle)) => match settle {
                crate::worker::TurnSettle::Completed | crate::worker::TurnSettle::Aborted => {
                    Ok(None)
                }
                crate::worker::TurnSettle::Withdrawn(_) => Ok(Some("skipped")),
                crate::worker::TurnSettle::Failed(error) => Err(anyhow::anyhow!(error)),
            },
            // The queued item was consumed without a settle handshake (its waiter dropped):
            // the fire ran as far as the queue could deliver it.
            Ok(Err(_)) => Ok(None),
            // The settle window expired: the fire did not run.
            Err(_) => Ok(Some("skipped")),
        }
    }
}

/// The worker's schedule catalog: the shared artifact store plus the scheduler (started when the
/// first session binds).
pub(crate) struct ScheduledJobs {
    store: Arc<AgentCronJobStore>,
    hooks: Arc<QueueHooks>,
    scheduler: tokio::sync::Mutex<Option<Arc<AgentCronScheduler<QueueHooks>>>>,
    /// Wakes the idle-trigger loop when activity, attachment, or the catalog
    /// changes the next deadline.
    idle_notify: Arc<Notify>,
    idle_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ScheduledJobs {
    pub(crate) fn new(
        core: Arc<Mutex<SessionCore>>,
        work_notify: Arc<Notify>,
        user_bash: Arc<crate::user_bash::UserBash>,
        events: Arc<crate::worker::EventPump>,
        recovery: Arc<Mutex<Option<crate::journal::WorkerRecoveryJournal>>>,
    ) -> Self {
        let mut store = AgentCronJobStore::for_session_artifacts();
        // `cronStore.onHeartbeatChange` broadcasts `{ type: "heartbeats_changed" }`
        // to the clients; the supervisor re-broadcasts daemon-wide.
        store.on_heartbeat_change(Box::new(move || {
            events.send(crate::worker::OutboundFrame::heartbeats_changed());
        }));
        let store = Arc::new(store);
        ScheduledJobs {
            hooks: Arc::new(QueueHooks {
                core,
                work_notify,
                user_bash,
                store: Arc::clone(&store),
                recovery,
                engine: Mutex::new(None),
            }),
            store,
            scheduler: tokio::sync::Mutex::new(None),
            idle_notify: Arc::new(Notify::new()),
            idle_task: Mutex::new(None),
        }
    }

    pub(crate) fn store(&self) -> &Arc<AgentCronJobStore> {
        &self.store
    }

    /// Attach the live session engine for context-usage samples.
    pub(crate) fn set_engine(&self, engine: &Arc<dyn SessionEngine>) {
        self.hooks.set_engine(engine);
    }

    /// Start the single idle-trigger timer for this worker. The loop wakes
    /// on activity or at the earliest idle deadline; it never polls.
    pub(crate) fn start_idle_loop(self: &Arc<Self>) {
        let mut slot = self
            .idle_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        *slot = Some(tokio::spawn(async move {
            loop {
                let Some(scheduled) = weak.upgrade() else {
                    return;
                };
                let Some(deadline) = scheduled.next_idle_deadline() else {
                    scheduled.idle_notify.notified().await;
                    continue;
                };
                tokio::select! {
                    () = scheduled.idle_notify.notified() => {}
                    () = tokio::time::sleep(deadline) => {
                        scheduled.hooks.fire_idle_triggers(crate::util::now_ms());
                    }
                }
            }
        }));
    }

    /// The earliest idle-trigger deadline for this worker.
    pub(crate) fn next_idle_deadline(&self) -> Option<std::time::Duration> {
        self.hooks.next_idle_deadline()
    }

    /// Wake the idle timer without changing the activity clock.
    pub(crate) fn notify_idle_activity(&self) {
        self.idle_notify.notify_one();
    }

    /// Observe a worker bind (`false` fresh, `true` reopened).
    pub(crate) fn observe_session(&self, resumed: bool) {
        self.hooks.observe_session(resumed, crate::util::now_ms());
        self.idle_notify.notify_one();
    }

    /// Observe a settled turn and its compaction attempts.
    pub(crate) async fn observe_settled_turn(&self, compactions: Vec<CompactionObservation>) {
        self.hooks
            .observe_settled_turn(compactions, crate::util::now_ms())
            .await;
        self.idle_notify.notify_one();
    }

    /// Observe one manual compaction attempt.
    pub(crate) fn observe_compaction(&self, observation: &CompactionObservation) {
        self.hooks
            .observe_compaction(observation, crate::util::now_ms());
        self.idle_notify.notify_one();
    }

    /// Bind the live session (TS `rebindCronJobsToState`): register the session's artifact
    /// partition, move its stored jobs onto the live ids, and start (or wake) the scheduler.
    pub(crate) async fn bind_session(
        &self,
        binding: SessionBinding,
        artifact_dir: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        if let Some(dir) = artifact_dir {
            std::fs::create_dir_all(&dir)?;
            self.store
                .register_session_artifact(&binding.session_id, &dir);
        }
        if !binding.session_file.is_empty() {
            self.store.rebind_session_jobs(&binding)?;
        }
        let mut guard = self.scheduler.lock().await;
        if let Some(scheduler) = guard.as_ref() {
            scheduler.wake().await;
            self.idle_notify.notify_one();
            return Ok(());
        }
        let scheduler = Arc::new(AgentCronScheduler::new(
            Arc::clone(&self.store),
            Arc::clone(&self.hooks),
        ));
        scheduler.start().await;
        *guard = Some(scheduler);
        self.idle_notify.notify_one();
        Ok(())
    }

    /// Re-arm the timer after a catalog mutation (TS `cronScheduler.wake`).
    pub(crate) async fn wake(&self) {
        let guard = self.scheduler.lock().await;
        if let Some(scheduler) = guard.as_ref() {
            scheduler.wake().await;
        }
    }

    /// The kernel rlm heartbeat mutation hook (after every create/update/delete):
    /// without the wake, a heartbeat created after the bind never fires.
    pub(crate) fn mutation_hook(
        self: &std::sync::Arc<Self>,
    ) -> pa_core::session_engine::host_requests::RlmHeartbeatMutationHook {
        let scheduled = std::sync::Arc::clone(self);
        std::sync::Arc::new(move |mutation| {
            let scheduled = std::sync::Arc::clone(&scheduled);
            Box::pin(async move {
                if mutation.drop_queued {
                    scheduled.remove_queued_heartbeat_follow_up(&mutation.job);
                }
                scheduled.wake().await;
                scheduled.notify_idle_activity();
            })
        })
    }

    /// Drop the queued fire of a heartbeat job from the session's queue.
    pub(crate) fn remove_queued_heartbeat_follow_up(&self, job: &AgentCronJob) {
        if !is_heartbeat_cron_job(job) {
            return;
        }
        let key = format!("heartbeat:{}", job.id);
        {
            let mut core = self
                .hooks
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core.steering
                .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
            core.follow_up
                .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
        }
        // Same settle as the other withdrawals: the verdict and snapshot must not keep the
        // withdrawn fire's busy=true (a revive would replay the deleted heartbeat's prompt).
        crate::worker::checkpoint_queue_recovery(
            &self.hooks.recovery,
            &self.hooks.core,
            crate::worker::QueueCheckpoint::Settle {
                operation: "queue_purged",
            },
        );
    }
}

/// The bind inputs of one live session plus the session's artifact partition:
/// `None` for in-memory sessions.
pub(crate) fn live_binding(core: &SessionCore) -> Option<(SessionBinding, Option<PathBuf>)> {
    let store = core.store.as_ref()?;
    if store.path.as_os_str().is_empty() {
        return None;
    }
    Some((
        SessionBinding {
            active_session_id: core.active_session_id.clone(),
            session_id: store.session_id().to_string(),
            session_file: store.path.to_string_lossy().to_string(),
            cwd: core.cwd.clone(),
        },
        session_artifact_dir(&store.path, store.session_id()),
    ))
}

impl Worker {
    /// Register the live session's artifact partition on the store (idempotent) so catalog reads
    /// see this session's jobs.
    fn bind_store_artifact(&self, core: &SessionCore) {
        let Some(store) = core.store.as_ref() else {
            return;
        };
        if store.path.as_os_str().is_empty() {
            return;
        }
        if let Some(dir) = session_artifact_dir(&store.path, store.session_id()) {
            self.scheduled
                .store()
                .register_session_artifact(store.session_id(), &dir);
        }
    }

    /// The killed close's cancel: the session's whole job set cancels by any of
    /// its three identities — durably, so the session's own heartbeats can
    /// never revive it.
    pub(crate) async fn cancel_session_scheduled_jobs(&self) -> anyhow::Result<()> {
        let (active_session_id, session_id, session_file) = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.bind_store_artifact(&core);
            let Some(store) = core.store.as_ref() else {
                return Ok(());
            };
            (
                core.active_session_id.clone(),
                store.session_id().to_string(),
                store.path.to_string_lossy().to_string(),
            )
        };
        let cancelled = self.scheduled.store().cancel_jobs_for_session(
            &pa_core::cron::store::CancelJobsFilter {
                active_session_id: Some(active_session_id),
                session_id: Some(session_id),
                session_file: Some(session_file),
            },
            crate::util::now_ms(),
        )?;
        for job in &cancelled {
            self.scheduled.remove_queued_heartbeat_follow_up(job);
        }
        if !cancelled.is_empty() {
            self.scheduled.wake().await;
        }
        Ok(())
    }

    /// Only a subagent's RLM heartbeat jobs cancel here (the plain cron jobs
    /// survive the replacement); a top-level session cancels nothing.
    pub(crate) async fn cancel_session_rlm_heartbeats(&self) -> anyhow::Result<()> {
        let (is_subagent, active_session_id) = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.bind_store_artifact(&core);
            (
                core.runtime_kind == "subagent",
                core.active_session_id.clone(),
            )
        };
        if !is_subagent {
            return Ok(());
        }
        let cancelled = self
            .scheduled
            .store()
            .cancel_rlm_heartbeats_for_session(&active_session_id, crate::util::now_ms())?;
        for job in &cancelled {
            self.scheduled.remove_queued_heartbeat_follow_up(job);
        }
        if !cancelled.is_empty() {
            self.scheduled.wake().await;
        }
        Ok(())
    }

    /// The saved-session delete's cancel: cancel the deleted file's whole job
    /// set by file (its partition derives from the file's stem); best-effort —
    /// the deletion never fails on a store error.
    pub(crate) fn cancel_deleted_session_jobs(&self, session_file: &std::path::Path) {
        let Some(session_id) = session_file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
        else {
            return;
        };
        let Some(dir) = session_artifact_dir(session_file, session_id) else {
            return;
        };
        if !dir
            .join(pa_core::cron::store::SESSION_SCHEDULED_JOBS_FILENAME)
            .is_file()
        {
            return;
        }
        self.scheduled
            .store()
            .register_session_artifact(session_id, &dir);
        if let Err(error) = self.scheduled.store().cancel_jobs_for_session(
            &pa_core::cron::store::CancelJobsFilter {
                active_session_id: None,
                session_id: None,
                session_file: Some(session_file.to_string_lossy().to_string()),
            },
            crate::util::now_ms(),
        ) {
            eprintln!("failed to cancel deleted session jobs: {error}");
        }
    }
}

// The scheduling protocol arms live in scheduled_jobs::arms as the same
// inherent impl Worker block.
mod arms;

// The inline unit battery lives in scheduled_jobs::tests.
#[cfg(test)]
mod tests;
#[cfg(test)]
mod trigger_tests;
