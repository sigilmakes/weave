//! The `history.*` host bridge: how full the live view is, the exact text of
//! one view region or one recorded row, the rows a record or view search
//! matches, and one write.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::kernel::shared::{host_handler, HostRequestHandlers};
use crate::session::{collapse, record, region, walk_history, HistoryWalk};
use pa_types::session::FileEntry;

use super::turn_boundary::{TurnBoundaryRequests, TurnBoundaryRuntime};

/// Register `history.status`, `history.read`, `history.search`, and
/// `history.edit` against a turn-boundary runtime.
pub fn register_history_handlers(
    requests: &Arc<TurnBoundaryRequests>,
    handlers: &mut HostRequestHandlers,
) {
    let weak = Arc::downgrade(requests);
    handlers.register(
        "history.status",
        host_handler(move |_payload| {
            let weak = weak.clone();
            Box::pin(async move {
                let runtime = bound_runtime(&weak)?;
                let requests = upgrade(&weak)?;
                let state = load(&runtime).await?;
                let used = match requests.assembled_tokens(state.leaf.as_deref(), state.retained) {
                    Some(tokens) => Some(tokens),
                    None => match requests.assemble_live_view().await {
                        Ok(live) => {
                            requests.remember_assembled(
                                state.leaf.as_deref(),
                                state.retained,
                                live.tokens,
                            );
                            Some(live.tokens)
                        }
                        Err(_) => None,
                    },
                };
                Ok(region::status(&state.walk, runtime.context_window, used))
            })
        }),
    );
    let weak = Arc::downgrade(requests);
    handlers.register(
        "history.read",
        host_handler(move |payload| {
            let weak = weak.clone();
            Box::pin(async move {
                let runtime = bound_runtime(&weak)?;
                let state = load(&runtime).await?;
                let selector = selector_of(&payload.data);
                if selector.get("entry").is_some() {
                    return Ok(record::read_entry(&state.entries, &selector)
                        .unwrap_or_else(|refusal| refusal.value("read", &selector)));
                }
                Ok(region::read(&state.walk, &state.entries, &selector)
                    .unwrap_or_else(|refusal| refusal.value("read", &selector)))
            })
        }),
    );
    let weak = Arc::downgrade(requests);
    handlers.register(
        "history.search",
        host_handler(move |payload| {
            let weak = weak.clone();
            Box::pin(async move {
                let runtime = bound_runtime(&weak)?;
                let state = load(&runtime).await?;
                let selector = selector_of(&payload.data);
                Ok(record::search(&state.entries, &state.walk, &selector)
                    .unwrap_or_else(|refusal| refusal.value("search", &selector)))
            })
        }),
    );
    let weak = Arc::downgrade(requests);
    handlers.register(
        "history.edit",
        host_handler(move |payload| {
            let weak = weak.clone();
            Box::pin(async move {
                let runtime = bound_runtime(&weak)?;
                let requests = upgrade(&weak)?;
                let selector = selector_of(&payload.data);
                if payload.data.get("changes").is_some() {
                    return Ok(region::Refusal::new(
                        "bad-selector",
                        "a span edit computes its own changes from the selector; drop the `changes` list".to_string(),
                    )
                    .value("edit", &selector));
                }
                edit(&requests, &runtime, &selector).await
            })
        }),
    );
}

/// The refresh the turn loop calls before its first request and after every
/// tool batch: when `history.edit` marked the view stale, re-assemble it,
/// replace the transcript without dropping a message that arrived while it was
/// being assembled, and hand the loop the transcript it must send.
#[must_use]
pub fn refresh_hook(
    requests: std::sync::Weak<TurnBoundaryRequests>,
    agent: std::sync::Weak<pa_agent::agent::Agent>,
) -> pa_agent::agent_loop::RefreshContextFn {
    Arc::new(move || {
        let requests = requests.clone();
        let agent = agent.clone();
        Box::pin(async move {
            let Some(requests) = requests.upgrade() else {
                return Ok(None);
            };
            if !requests.take_refresh() {
                return Ok(None);
            }
            let Some(agent) = agent.upgrade() else {
                requests.mark_refresh();
                return Ok(None);
            };
            let seen = agent.state().await.messages.len();
            let live = match requests.assemble_live_view().await {
                Ok(live) => live,
                Err(error) => {
                    requests.mark_refresh();
                    return Err(error);
                }
            };
            let view: Vec<pa_agent::types::AgentMessage> = live
                .messages
                .iter()
                .filter_map(super::session_message_to_loop)
                .collect();
            let merged = agent
                .mutate_messages(move |current| {
                    let arrived: Vec<pa_agent::types::AgentMessage> =
                        current.get(seen..).unwrap_or_default().to_vec();
                    *current = view;
                    adopt_arrivals(current, arrived);
                })
                .await;
            Ok(Some(merged))
        })
            as pa_agent::BoxFut<'static, anyhow::Result<Option<Vec<pa_agent::types::AgentMessage>>>>
    })
}

/// Keep the messages that arrived while the view was being assembled.
///
/// An edit that committed the in-flight exchange made those rows part of the
/// view itself, so the transcript's tail and the arrivals' head overlap by
/// reference. Only that overlap is dropped: a message the transcript merely
/// repeats elsewhere is still an arrival and is appended.
fn adopt_arrivals(
    view: &mut Vec<pa_agent::types::AgentMessage>,
    arrived: Vec<pa_agent::types::AgentMessage>,
) {
    let limit = arrived.len().min(view.len());
    let overlap = (0..=limit)
        .rev()
        .find(|shared| {
            view[view.len() - shared..]
                .iter()
                .zip(&arrived)
                .all(|(current, arrival)| current == arrival)
        })
        .unwrap_or(0);
    view.extend(arrived.into_iter().skip(overlap));
}

fn bound_runtime(
    weak: &std::sync::Weak<TurnBoundaryRequests>,
) -> anyhow::Result<Arc<TurnBoundaryRuntime>> {
    let requests = upgrade(weak)?;
    requests
        .bound()
        .ok_or_else(|| anyhow::anyhow!("the session is not assembled yet; history is unavailable"))
}

fn upgrade(
    weak: &std::sync::Weak<TurnBoundaryRequests>,
) -> anyhow::Result<Arc<TurnBoundaryRequests>> {
    weak.upgrade()
        .ok_or_else(|| anyhow::anyhow!("the session ended before the request could be served"))
}

struct HistoryState {
    entries: Vec<FileEntry>,
    walk: HistoryWalk,
    leaf: Option<String>,
    retained: usize,
}

async fn load(runtime: &TurnBoundaryRuntime) -> anyhow::Result<HistoryState> {
    let (snapshot, leaf, retained) = {
        let session = runtime.session.lock().await;
        (
            session.history_snapshot(),
            session.get_leaf_id().map(str::to_owned),
            session.retained_entries().len(),
        )
    };
    let entries: Vec<FileEntry> = snapshot.await?;
    let walk = walk_history(&entries, leaf.as_deref());
    Ok(HistoryState {
        entries,
        walk,
        leaf,
        retained,
    })
}

fn selector_of(data: &Value) -> Value {
    data.get("selector").cloned().unwrap_or(Value::Null)
}

/// One write, planned against the view as it stands and recorded under the ids
/// it names. A message appended between the snapshot and the append makes the
/// plan address a different view, so it is re-planned exactly once; a second
/// change refuses with nothing written.
///
/// The commit is the `context_edit` row. The content it imports is written
/// first, as ordinary message rows beside the branch, so every reader of the
/// log finds it; the commit row then becomes the active leaf, which is the
/// revision the rest of the turn derives from.
async fn edit(
    requests: &Arc<TurnBoundaryRequests>,
    runtime: &TurnBoundaryRuntime,
    selector: &Value,
) -> anyhow::Result<Value> {
    for attempt in 0..2 {
        let (snapshot, head) = {
            let session = runtime.session.lock().await;
            (session.history_snapshot(), record_head(&session))
        };
        let entries: Vec<FileEntry> = snapshot.await?;
        let mut walk = walk_history(&entries, head.leaf.as_deref());
        let plan = match collapse::plan(&walk, &entries, selector) {
            Ok(plan) => plan,
            Err(refusal) => return Ok(refusal.value("edit", selector)),
        };
        let before = region::size(&walk);
        let timestamp = now_millis();
        // A composition commit needs a format that can hold it and a region
        // every member of which has an id. Anything else falls back to the
        // change-list form the log already speaks.
        let commit = plan
            .commit
            .clone()
            .filter(|_| head.version >= crate::session::CURRENT_SESSION_VERSION);
        let mut pending: Vec<FileEntry> = Vec::new();
        let entry = if let Some(commit) = &commit {
            committed_entry(commit, timestamp, head.leaf.as_deref(), &mut pending, &plan)
        } else {
            let mut entry = plan.entry.clone();
            if head.version < 4 {
                if starts_at_the_first_turn(&entry) {
                    return Ok(region::Refusal::new(
                        "needs-v4",
                        format!(
                            "the span starts at the first turn, which needs the v4 start anchor; this log is format v{}",
                            head.version
                        ),
                    )
                    .value("edit", selector));
                }
                entry.effect = None;
            }
            entry
        };
        let required = crate::session::edit_version(&entry);
        if required > head.version {
            return Ok(region::Refusal::new(
                "needs-v4",
                format!(
                    "a context edit row needs format v{required}; this log is format v{}",
                    head.version
                ),
            )
            .value("edit", selector));
        }
        // The plan is proved against the record plus the rows it is about to
        // write, so a commit that cannot compose is refused before anything
        // lands.
        let mut composed_entries = entries.clone();
        composed_entries.extend(pending.iter().cloned());
        if let Err(message) = walk.apply_edit(&entry, &composed_entries, timestamp) {
            return Ok(region::Refusal::refused(message).value("edit", selector));
        }
        let after = region::size(&walk);
        let mut written: Option<(String, Vec<String>)> = None;
        {
            let mut session = runtime.session.lock().await;
            if record_head(&session) == head {
                // A placed row hangs off the pre-edit leaf, not off the anchor the
                // patch composes it after: the derivation path stays the record's
                // own order, so a log that lost the commit between the row and the
                // commit still opens on the whole pre-edit context. Each further
                // row of the same edit continues that chain.
                let mut placed_ids = Vec::new();
                let mut parent = head.leaf.clone();
                for placed in commit.iter().flat_map(|commit| commit.place.iter()) {
                    let message = replacement_message(&placed.text, timestamp);
                    let id = session.append_placed_message(message, parent.as_deref())?;
                    parent = Some(id.clone());
                    placed_ids.push(id);
                }
                let row = match &entry.patch {
                    Some(patch) if !placed_ids.is_empty() => {
                        let mut patch = patch.clone();
                        for (placement, id) in patch.place.iter_mut().zip(&placed_ids) {
                            placement.id.clone_from(id);
                        }
                        pa_types::session::ContextEditEntry {
                            patch: Some(patch),
                            ..entry.clone()
                        }
                    }
                    _ => entry.clone(),
                };
                let id = session.append_context_edit(row)?;
                written = Some((id, placed_ids));
            }
        }
        let Some((commit_id, placed_ids)) = written else {
            if attempt == 0 {
                continue;
            }
            return Ok(region::Refusal::stale().value("edit", selector));
        };
        requests.mark_refresh();
        let used_after = requests
            .assemble_live_view()
            .await
            .ok()
            .map(|live| live.tokens);
        let turns: Vec<Value> = plan
            .turns
            .iter()
            .map(|[first, last]| json!([first, last]))
            .collect();
        return Ok(json!({
            "ok": true,
            "action": plan.action,
            "turns": turns,
            "before": before,
            "after": after,
            "used_after": used_after,
            "kept_notes": plan.kept_notes,
            "widened": plan.widened,
            "commit": commit_id,
            "placed": placed_ids,
        }));
    }
    Ok(region::Refusal::stale().value("edit", selector))
}

/// The commit row, with the ids the composition will name. The rows it imports
/// do not exist yet, so the plan is assembled under local ids and the caller
/// replaces them with the ids the log minted.
fn committed_entry(
    commit: &collapse::PatchPlan,
    timestamp: u64,
    leaf: Option<&str>,
    pending: &mut Vec<FileEntry>,
    plan: &collapse::Plan,
) -> pa_types::session::ContextEditEntry {
    let mut parent = leaf.map(str::to_owned);
    let place: Vec<pa_types::session::ContextPlacement> = commit
        .place
        .iter()
        .enumerate()
        .map(|(slot, placed)| {
            let id = format!("pending-{slot}");
            pending.push(FileEntry::Message {
                message: replacement_message(&placed.text, timestamp),
                base: pa_types::session::EntryBase {
                    id: Some(id.clone()),
                    parent_id: parent.clone(),
                    timestamp: Some(crate::session::manager::format_iso_now()),
                    rest: pa_types::JsonMap::new(),
                },
            });
            parent = Some(id.clone());
            pa_types::session::ContextPlacement {
                id,
                after: placed.after.clone(),
            }
        })
        .collect();
    let effect = plan
        .entry
        .effect
        .clone()
        .map(|effect| pa_types::session::ContextEditNote {
            anchor_kind: pa_types::session::ContextAnchorKind::Ids,
            ..effect
        });
    pa_types::session::ContextEditEntry {
        by: "agent".to_string(),
        changes: Vec::new(),
        patch: Some(pa_types::session::ContextEditPatch {
            hide: commit.hide.clone(),
            place,
            notes: commit.notes.clone(),
        }),
        note: None,
        effect,
    }
}

fn replacement_message(text: &str, timestamp: u64) -> pa_types::session::AgentMessage {
    pa_types::session::AgentMessage::User(pa_types::ai::UserMessage {
        content: pa_types::ai::UserContent::Text(text.to_string()),
        timestamp,
        rest: pa_types::JsonMap::new(),
    })
}

fn starts_at_the_first_turn(entry: &pa_types::session::ContextEditEntry) -> bool {
    entry.changes.iter().any(|change| {
        matches!(
            change,
            pa_types::session::ContextChange::Insert {
                after: pa_types::session::ContextAnchor::Start,
                ..
            }
        )
    })
}

/// What the edit's plan was resolved against: the leaf, the row count, the
/// last row id, and the log's format. Any change makes the plan address a view
/// that no longer exists.
#[derive(Debug, PartialEq, Eq)]
struct RecordHead {
    leaf: Option<String>,
    retained: usize,
    last: Option<String>,
    version: u32,
}

fn record_head(session: &crate::session::manager::SessionManager) -> RecordHead {
    let retained = session.retained_entries();
    RecordHead {
        leaf: session.get_leaf_id().map(str::to_owned),
        retained: retained.len(),
        last: retained
            .last()
            .and_then(|entry| entry.id())
            .map(str::to_owned),
        version: session
            .get_header()
            .and_then(|header| header.version)
            .unwrap_or(1),
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::shared::HostRequestPayload;
    use crate::session::manager::SessionManager;
    use crate::session_engine::compaction::estimate_context_tokens;
    use crate::session_engine::turn_boundary::{
        LiveViewSnapshot, ModelInfo, TurnBoundaryRequests, TurnBoundaryRuntime,
    };
    use pa_agent::agent::{Agent, AgentInitialState, AgentOptions};
    use pa_agent::types::ThinkingLevel;
    use pa_types::ai::{UserContent, UserMessage};
    use pa_types::session::{AgentMessage, FileEntry};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    fn payload(data: Value) -> HostRequestPayload {
        HostRequestPayload { data }
    }

    fn agent_model() -> pa_agent::types::Model {
        pa_agent::types::Model {
            id: "faux-1".to_string(),
            name: "Faux".to_string(),
            api: "test".to_string(),
            provider: "faux".to_string(),
            base_url: "http://localhost".to_string(),
            reasoning: false,
            cost: pa_agent::types::UsageCost::default(),
            context_window: 100_000,
            max_tokens: 1_000,
            input: Vec::new(),
            max_tokens_explicit: false,
        }
    }

    fn session_with_texts(
        texts: &[String],
    ) -> (tempfile::TempDir, SessionManager, std::path::PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let session_dir = dir.path().join("session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let mut session = SessionManager::in_memory(dir.path());
        session.materialize_session_file(Some(session_dir)).unwrap();
        for text in texts {
            session
                .append_message(AgentMessage::User(UserMessage {
                    content: UserContent::Text(text.clone()),
                    timestamp: 0,
                    rest: pa_types::JsonMap::new(),
                }))
                .unwrap();
        }
        let file = session.get_session_file().unwrap().to_owned();
        (dir, session, file)
    }

    fn session_with(turns: usize) -> (tempfile::TempDir, SessionManager, std::path::PathBuf) {
        let texts: Vec<String> = (0..turns).map(|index| format!("m{index}")).collect();
        session_with_texts(&texts)
    }

    /// The same session with real weight in every turn, so a rewrite can gain.
    fn padded_session(turns: usize) -> (tempfile::TempDir, SessionManager, std::path::PathBuf) {
        let texts: Vec<String> = (0..turns)
            .map(|index| format!("m{index}{}", "x".repeat(200)))
            .collect();
        session_with_texts(&texts)
    }

    fn live_view(
        session: &Arc<Mutex<SessionManager>>,
    ) -> crate::session_engine::turn_boundary::LiveView {
        let session = Arc::clone(session);
        Arc::new(move || {
            let session = Arc::clone(&session);
            Box::pin(async move {
                let context = { session.lock().await.active_context() };
                let tokens = crate::session_engine::compaction::context_tokens_with_drift(
                    &context.messages,
                    context.usage_drift,
                );
                Ok(LiveViewSnapshot {
                    messages: context.messages,
                    drift: context.usage_drift,
                    tokens,
                })
            })
        })
    }

    fn registered(
        session: SessionManager,
    ) -> (
        Arc<TurnBoundaryRequests>,
        HostRequestHandlers,
        Arc<Mutex<SessionManager>>,
        tempfile::TempDir,
    ) {
        let requests = Arc::new(TurnBoundaryRequests::new());
        let mut handlers = HostRequestHandlers::default();
        register_history_handlers(&requests, &mut handlers);
        let session = Arc::new(Mutex::new(session));
        requests.set_live_view(live_view(&session));
        requests.bind(TurnBoundaryRuntime {
            agent: Arc::new(Agent::new(AgentOptions {
                initial_state: AgentInitialState {
                    system_prompt: Some("s".to_string()),
                    model: Some(agent_model()),
                    thinking_level: Some(ThinkingLevel::Off),
                    tools: None,
                    messages: None,
                },
                stream_fn: None,
                ..Default::default()
            })),
            session: Arc::clone(&session),
            context_window: Some(200_000),
            model_info: ModelInfo {
                id: "faux-1".to_string(),
                provider: "faux".to_string(),
                api: "test".to_string(),
                input: Vec::new(),
            },
        });
        let dir = tempfile::TempDir::new().unwrap();
        (requests, handlers, session, dir)
    }

    fn handler(handlers: &HostRequestHandlers, name: &str) -> crate::kernel::shared::HostHandlerFn {
        handlers.get(name).unwrap().clone()
    }

    fn edit_rows(session: &SessionManager) -> usize {
        session
            .retained_entries()
            .iter()
            .filter(|entry| matches!(entry, FileEntry::ContextEdit { .. }))
            .count()
    }

    fn sent_texts(session: &SessionManager) -> Vec<String> {
        let entries = session.retained_entries().to_vec();
        crate::session::build_session_context(&entries, None)
            .messages
            .iter()
            .filter_map(|message| match message {
                AgentMessage::User(user) => Some(user.content.text()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn status_used_is_the_figure_the_request_carries() {
        let (_dir, session, _file) = session_with(40);
        let (requests, handlers, _session, _tmp) = registered(session);
        let status = handler(&handlers, "history.status")(payload(json!({})))
            .await
            .unwrap();
        let runtime = requests.bound().unwrap();
        let entries = runtime.session.lock().await.retained_entries().to_vec();
        let request = crate::session::build_session_context(&entries, None).messages;
        assert_eq!(status["ok"], true);
        assert_eq!(status["used"], estimate_context_tokens(&request).tokens);
        assert_eq!(
            status["messages"],
            request.len(),
            "the count is the request the daemon builds"
        );
        assert_eq!(status["window"], 200_000);
        assert!(status["estimate"].as_u64().unwrap() > 0);
        assert!(status["largest"].as_array().unwrap().len() <= 8);
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_failed_assembly_reports_a_null_figure_and_still_answers() {
        let (_dir, session, _file) = session_with(4);
        let (requests, handlers, _session, _tmp) = registered(session);
        requests.set_live_view(Arc::new(|| {
            Box::pin(async { Err(anyhow::anyhow!("assembly failed")) })
        }));
        let status = handler(&handlers, "history.status")(payload(json!({})))
            .await
            .unwrap();
        assert_eq!(status["ok"], true);
        assert_eq!(status["used"], Value::Null);
        assert!(status["estimate"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_repeat_status_reads_the_cached_figure_until_the_record_moves() {
        let (_dir, session, _file) = session_with(6);
        let (requests, handlers, session, _tmp) = registered(session);
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = live_view(&session);
        let counted = Arc::clone(&calls);
        requests.set_live_view(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            inner()
        }));
        let status = handler(&handlers, "history.status");
        let first = status(payload(json!({}))).await.unwrap();
        let second = status(payload(json!({}))).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one assembly, two answers");
        assert_eq!(first["used"], second["used"]);

        session
            .lock()
            .await
            .append_message(AgentMessage::User(UserMessage {
                content: UserContent::Text("later".to_string()),
                timestamp: 0,
                rest: pa_types::JsonMap::new(),
            }))
            .unwrap();
        let third = status(payload(json!({}))).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a new row is a new figure");
        assert!(third["estimate"].as_u64().unwrap() > first["estimate"].as_u64().unwrap());

        requests.mark_refresh();
        status(payload(json!({}))).await.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "a refresh drops the figure it cached"
        );

        let model_info = requests.bound().unwrap().model_info.clone();
        requests.rebind_model_facts(model_info, Some(100_000));
        let switched = status(payload(json!({}))).await.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "a model switch drops the figure it cached"
        );
        assert_eq!(switched["window"], 100_000);
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn read_returns_one_item_per_turn_and_cuts_a_region_that_does_not_fit() {
        let (_dir, session, _file) = session_with(12);
        let (_requests, handlers, _session, _tmp) = registered(session);
        let read = handler(&handlers, "history.read");
        let span = read(payload(json!({"selector": {"turns": [1, 4]}})))
            .await
            .unwrap();
        assert_eq!(span["ok"], true);
        assert_eq!(span["turns"].as_array().unwrap().len(), 4);
        assert_eq!(span["turns"][0]["text"], "m0");
        assert_eq!(span["turns"][3]["text"], "m3");
        assert_eq!(span["truncated"], false);

        let newest = read(payload(json!({"selector": {"turn": 12}})))
            .await
            .unwrap();
        assert_eq!(newest["ok"], false);
        assert_eq!(newest["error"]["kind"], "out-of-range");
        assert_eq!(newest["error"]["method"], "read");
        assert_eq!(newest["error"]["selector"], json!({"turn": 12}));
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn read_cuts_a_region_larger_than_its_budget() {
        let big = "x".repeat(crate::session::region::READ_CHAR_LIMIT + 1_000);
        let (_dir, session, _file) = session_with_texts(&[big, "after".to_string()]);
        let (_requests, handlers, _session, _tmp) = registered(session);
        let read = handler(&handlers, "history.read");
        let cut = read(payload(json!({"selector": {"turn": 1}})))
            .await
            .unwrap();
        assert_eq!(cut["truncated"], true);
        assert_eq!(
            cut["turns"][0]["text"].as_str().unwrap().chars().count(),
            crate::session::region::READ_CHAR_LIMIT
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_refused_edit_is_a_value_and_leaves_the_file_and_the_next_write_intact() {
        let (_dir, session, file) = padded_session(6);
        let before = std::fs::read(&file).unwrap();
        let (requests, handlers, _session, _tmp) = registered(session);
        let edit = handler(&handlers, "history.edit");

        for selector in [
            json!({"turn": 99}),
            json!({"turn": 9, "turns": [1, 2]}),
            json!({"largest": 2}),
            json!({"at_end": true}),
        ] {
            let refused = edit(payload(json!({"selector": selector}))).await.unwrap();
            assert_eq!(refused["ok"], false, "{selector} should refuse");
            assert!(refused["error"]["kind"].is_string());
            assert_eq!(
                std::fs::read(&file).unwrap(),
                before,
                "a refusal writes nothing"
            );
        }
        let runtime = requests.bound().unwrap();
        assert_eq!(edit_rows(&*runtime.session.lock().await), 0);

        let written = edit(payload(json!({"selector": {"turn": 1, "text": "new"}})))
            .await
            .unwrap();
        assert_eq!(written["ok"], true);
        assert_eq!(written["action"], "replaced");
        assert_ne!(std::fs::read(&file).unwrap(), before);
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_changes_list_is_refused_rather_than_ignored() {
        let (_dir, session, file) = padded_session(6);
        let before = std::fs::read(&file).unwrap();
        let (requests, handlers, _session, _tmp) = registered(session);
        let refused = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"turn": 2, "text": "s"},
            "changes": [{"op": "drop", "at": "u1"}],
        })))
        .await
        .unwrap();
        assert_eq!(refused["ok"], false);
        assert_eq!(refused["error"]["kind"], "bad-selector");
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("computes its own changes"),
            "{refused}"
        );
        assert_eq!(
            std::fs::read(&file).unwrap(),
            before,
            "a refusal writes nothing"
        );
        let runtime = requests.bound().unwrap();
        assert_eq!(edit_rows(&*runtime.session.lock().await), 0);
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn an_edit_writes_one_row_and_the_next_request_drops_the_region() {
        let (_dir, session, _file) = padded_session(10);
        let (requests, handlers, _session, _tmp) = registered(session);
        let written = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"turns": [1, 3], "text": "review: 28 frames"},
        })))
        .await
        .unwrap();
        assert_eq!(written["ok"], true);
        assert_eq!(written["action"], "replaced");
        assert_eq!(written["turns"], json!([[1, 3]]));
        assert_eq!(written["kept_notes"], 0);
        assert_eq!(written["widened"], false);
        assert!(
            written["used_after"].as_u64().is_some(),
            "the receipt reports the assembled figure"
        );
        let status = handler(&handlers, "history.status")(payload(json!({})))
            .await
            .unwrap();
        assert_eq!(status["used"], written["used_after"]);
        assert_eq!(written["before"]["entries"], 10);
        assert_eq!(written["after"]["entries"], 8);
        assert!(
            written["after"]["estimate"].as_u64().unwrap()
                < written["before"]["estimate"].as_u64().unwrap()
        );

        let runtime = requests.bound().unwrap();
        {
            let session = runtime.session.lock().await;
            assert_eq!(edit_rows(&session), 1, "one row, whatever the region");
            let texts = sent_texts(&session);
            assert_eq!(texts.len(), 8, "{texts:?}");
            assert_eq!(texts[0], "review: 28 frames");
            assert!(texts[1].starts_with("m3"), "{texts:?}");
            assert!(texts[7].starts_with("m9"), "{texts:?}");
        }

        let read = handler(&handlers, "history.read")(payload(json!({
            "selector": {"turns": [1, 3]},
        })))
        .await
        .unwrap();
        assert_eq!(read["turns"][0]["text"], "review: 28 frames");
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn an_edit_commits_the_replacement_as_a_message_row_and_ids_for_the_rest() {
        let (dir, session, file) = padded_session(8);
        let session_dir = dir.path().join("session");
        let (requests, handlers, session_before, _tmp) = registered(session);
        let leaf_before = session_before
            .lock()
            .await
            .get_leaf_id()
            .map(str::to_string);
        let written = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"turn": 2, "text": "tiny"},
        })))
        .await
        .unwrap();
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(written["placed"].as_array().unwrap().len(), 1, "{written}");

        let runtime = requests.bound().unwrap();
        let session = runtime.session.lock().await;
        let rows = session.retained_entries();
        let FileEntry::ContextEdit { payload, base } = rows.last().expect("the commit row") else {
            panic!("the commit row is last: {rows:?}");
        };
        assert!(
            payload.changes.is_empty(),
            "a commit names rows; it carries no content"
        );
        let patch = payload.patch.as_ref().expect("the composition it records");
        assert_eq!(patch.hide.len(), 1, "turn 2 is one row");
        assert_eq!(patch.place.len(), 1);
        let placed = &patch.place[0];
        for id in &patch.hide {
            assert!(
                rows.iter().any(|entry| entry.id() == Some(id.as_str())),
                "a hidden id names a row: {id}"
            );
        }
        let placed_row = rows
            .iter()
            .find(|entry| entry.id() == Some(placed.id.as_str()))
            .expect("the replacement is a real row");
        let FileEntry::Message {
            message: AgentMessage::User(user),
            base: placed_base,
        } = placed_row
        else {
            panic!("the replacement is an ordinary message row: {placed_row:?}");
        };
        assert_eq!(user.content.text(), "tiny");
        assert_eq!(
            placed_base.parent_id, leaf_before,
            "the row derives from the leaf the edit started from, not from the \
             anchor it lands after: a log that lost the commit still opens on \
             the pre-edit context"
        );
        assert_ne!(
            placed_base.parent_id, placed.after,
            "the anchor is a composition fact, not the row's parent"
        );
        assert_eq!(
            session.get_leaf_id(),
            base.id.as_deref(),
            "the commit row is the active revision"
        );
        let commit_id = base.id.clone();
        assert_eq!(edit_rows(&session), 1, "one commit, whatever the region");
        let composed = sent_texts(&session);
        assert_eq!(
            composed.len(),
            8,
            "one turn left the view, its replacement took the place"
        );
        assert_eq!(composed.get(1).map(String::as_str), Some("tiny"));
        assert!(composed.iter().all(|text| !text.starts_with("m1")));
        drop(session);

        // The file is the record: reopening composes the same view, with no
        // cache, sidecar, or in-memory state behind it.
        let reopened = SessionManager::open(dir.path(), &session_dir, &file).unwrap();
        assert_eq!(sent_texts(&reopened), composed);
        assert_eq!(reopened.get_leaf_id(), commit_id.as_deref());
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_mid_view_collapse_places_its_row_between_the_neighbours() {
        let (_dir, session, _file) = padded_session(8);
        let (requests, handlers, _session, _tmp) = registered(session);
        let written = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"turns": [3, 5], "text": "turns 3-5, condensed"},
        })))
        .await
        .unwrap();
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(written["turns"], json!([[3, 5]]));

        let runtime = requests.bound().unwrap();
        let session = runtime.session.lock().await;
        let texts = sent_texts(&session);
        assert_eq!(texts.len(), 6, "three turns left, one summary arrived");
        assert!(texts[0].starts_with("m0"));
        assert!(texts[1].starts_with("m1"));
        assert_eq!(texts[2], "turns 3-5, condensed");
        assert!(texts[3].starts_with("m5"), "{texts:?}");

        let rows = session.retained_entries();
        let FileEntry::ContextEdit { payload, .. } = rows.last().unwrap() else {
            panic!("the commit is the last row");
        };
        let patch = payload.patch.as_ref().unwrap();
        assert_eq!(patch.place.len(), 1);
        assert_eq!(
            patch.place[0].after.as_deref(),
            Some(session.retained_entries()[2].id().unwrap_or_default()),
            "the summary lands after the row before the region"
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_note_appends_to_the_view_and_never_to_the_request() {
        let (_dir, session, _file) = session_with(4);
        let (requests, handlers, _session, _tmp) = registered(session);
        let written = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"at_end": true, "text": "STATE: reading native.rs:417"},
        })))
        .await
        .unwrap();
        assert_eq!(written["ok"], true);
        assert_eq!(written["action"], "appended");
        assert_eq!(written["turns"], json!([]));

        let runtime = requests.bound().unwrap();
        let session = runtime.session.lock().await;
        assert_eq!(
            sent_texts(&session),
            vec!["m0", "m1", "m2", "m3"],
            "a note is never sent"
        );
        assert_eq!(edit_rows(&session), 1, "the note is a row in the record");
        let note = session
            .retained_entries()
            .iter()
            .find_map(|entry| match entry {
                FileEntry::ContextEdit { payload, .. } => Some(payload.clone()),
                _ => None,
            })
            .unwrap();
        assert!(note.changes.is_empty(), "the note is not a change list");
        assert_eq!(
            note.patch.expect("the note commit").notes,
            vec!["STATE: reading native.rs:417".to_string()]
        );
    }

    fn v3_session() -> (tempfile::TempDir, SessionManager, std::path::PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let path = dir.path().join("v3.jsonl");
        let first = format!("m0{}", "x".repeat(200));
        let second = format!("m1{}", "y".repeat(200));
        let rows = [
            r#"{"type":"session","id":"v3","version":3,"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}"#.to_string(),
            format!(r#"{{"type":"message","id":"u0","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{{"role":"user","content":"{first}","timestamp":0}}}}"#),
            format!(r#"{{"type":"message","id":"u1","parentId":"u0","timestamp":"2026-01-01T00:00:02Z","message":{{"role":"user","content":"{second}","timestamp":0}}}}"#),
            r#"{"type":"message","id":"u2","parentId":"u1","timestamp":"2026-01-01T00:00:03Z","message":{"role":"user","content":"m2","timestamp":0}}"#.to_string(),
        ];
        std::fs::write(&path, rows.join("\n") + "\n").unwrap();
        let session = SessionManager::open(dir.path(), &sessions, &path).unwrap();
        (dir, session, path)
    }

    fn last_row(path: &std::path::Path) -> Vec<FileEntry> {
        let text = std::fs::read_to_string(path).unwrap();
        crate::session::parse_session_entries(&text)
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_v3_log_takes_a_mid_view_collapse_without_the_effect_note() {
        let (_dir, session, file) = v3_session();
        let before = std::fs::read(&file).unwrap();
        let (_requests, handlers, _session, _tmp) = registered(session);
        let written = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"turn": 2, "text": "s"},
        })))
        .await
        .unwrap();
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(written["action"], "replaced");
        assert_ne!(std::fs::read(&file).unwrap(), before, "the row was written");
        let rows = last_row(&file);
        let row = rows.last().expect("the appended edit row");
        assert_eq!(
            crate::session::required_version(row),
            3,
            "a v3 log gets a v3 row"
        );
        let FileEntry::ContextEdit { payload, .. } = row else {
            panic!("expected a context edit row: {row:?}");
        };
        assert_eq!(payload.effect, None, "the v4 effect was stripped");
        assert_eq!(payload.note, None);
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_v3_log_takes_an_appended_note() {
        let (_dir, session, file) = v3_session();
        let (_requests, handlers, _session, _tmp) = registered(session);
        let written = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"at_end": true, "text": "STATE: keep me"},
        })))
        .await
        .unwrap();
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(written["action"], "appended");
        assert_eq!(
            crate::session::required_version(last_row(&file).last().unwrap()),
            3
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_v3_root_span_refuses_needs_v4_and_keeps_the_file() {
        let (_dir, session, file) = v3_session();
        let before = std::fs::read(&file).unwrap();
        let (_requests, handlers, _session, _tmp) = registered(session);
        let refused = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"turn": 1, "text": "s"},
        })))
        .await
        .unwrap();
        assert_eq!(refused["ok"], false);
        assert_eq!(refused["error"]["kind"], "needs-v4");
        assert_eq!(refused["error"]["method"], "edit");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains("start anchor"), "{refused}");
        assert!(message.contains("v3"), "{refused}");
        assert_eq!(
            std::fs::read(&file).unwrap(),
            before,
            "a refused write leaves the log byte-identical"
        );
    }

    #[test]
    fn a_head_that_moved_is_not_the_head_the_plan_saw() {
        let (_dir, mut session, _file) = session_with(4);
        let head = record_head(&session);
        session
            .append_message(AgentMessage::User(UserMessage {
                content: UserContent::Text("later".to_string()),
                timestamp: 0,
                rest: pa_types::JsonMap::new(),
            }))
            .unwrap();
        assert_ne!(record_head(&session), head);
        assert_eq!(record_head(&session).last.as_deref(), session.get_leaf_id());
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn compact_status_and_history_status_report_the_same_figure() {
        let (_dir, session, _file) = session_with(12);
        let (requests, mut handlers, _session, _tmp) = registered(session);
        requests.register_compact_handlers(&mut handlers, 1_000);
        let status = handler(&handlers, "history.status");
        let compact = handler(&handlers, "compact.status");

        let before = status(payload(json!({}))).await.unwrap();
        handler(&handlers, "history.edit")(payload(json!({
            "selector": {"turns": [1, 6]},
        })))
        .await
        .unwrap();
        let after = status(payload(json!({}))).await.unwrap();
        assert!(after["used"].as_u64().unwrap() < before["used"].as_u64().unwrap());

        let compact = compact(payload(json!({}))).await.unwrap();
        assert_eq!(compact["tokens"], after["used"]);
        assert_eq!(compact["context_window"], after["window"]);
    }

    struct EditTool {
        edit: crate::kernel::shared::HostHandlerFn,
        selector: Value,
    }

    static EDIT_SCHEMA: std::sync::LazyLock<Value> =
        std::sync::LazyLock::new(|| json!({"type": "object"}));

    impl pa_agent::types::AgentTool for EditTool {
        fn name(&self) -> &'static str {
            "history_edit"
        }

        fn description(&self) -> &'static str {
            "edit the history view"
        }

        fn parameters(&self) -> &Value {
            &EDIT_SCHEMA
        }

        fn execute(
            self: Arc<Self>,
            _tool_call_id: String,
            _params: Value,
            _signal: pa_agent::abort::AbortSignal,
            _on_update: pa_agent::types::AgentToolUpdateCallback,
        ) -> pa_agent::BoxFut<'static, anyhow::Result<pa_agent::types::AgentToolResult>> {
            let edit = Arc::clone(&self.edit);
            let selector = self.selector.clone();
            Box::pin(async move {
                let response = edit(payload(json!({ "selector": selector }))).await?;
                let receipt = response["action"].as_str().unwrap_or_default().to_string();
                Ok(pa_agent::types::AgentToolResult::text(receipt))
            })
        }
    }

    fn user_texts(messages: &[pa_agent::types::Message]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|message| match message {
                pa_agent::types::Message::User(user) => Some(match &user.content {
                    pa_agent::types::UserContent::Text(text) => text.clone(),
                    pa_agent::types::UserContent::Parts(_) => String::new(),
                }),
                _ => None,
            })
            .collect()
    }

    fn loop_user_texts(messages: &[pa_agent::types::AgentMessage]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|message| match message {
                pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::User(user)) => {
                    Some(match &user.content {
                        pa_agent::types::UserContent::Text(text) => text.clone(),
                        pa_agent::types::UserContent::Parts(_) => String::new(),
                    })
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn an_edit_reaches_the_next_request_of_the_same_run() {
        let (_dir, session, _file) = session_with(6);
        let (requests, handlers, session, _tmp) = registered(session);
        let initial: Vec<pa_agent::types::AgentMessage> = {
            let context = session.lock().await.active_context();
            context
                .messages
                .iter()
                .filter_map(super::super::session_message_to_loop)
                .collect()
        };
        let provider = Arc::new(pa_agent::scripted::ScriptedProvider::new(agent_model()));
        provider.push_tool_call_turn(None, vec![("call-1", "history_edit", json!({}))]);
        provider.push_text_turn("done");
        let agent = Arc::new(Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                system_prompt: Some("s".to_string()),
                model: Some(agent_model()),
                thinking_level: Some(ThinkingLevel::Off),
                tools: Some(vec![Arc::new(EditTool {
                    edit: handler(&handlers, "history.edit"),
                    selector: json!({"turns": [1, 3]}),
                })]),
                messages: Some(initial),
            },
            stream_fn: Some(provider.stream_fn()),
            ..Default::default()
        }));
        let _persistence = agent
            .subscribe({
                let session = Arc::clone(&session);
                move |event, _signal| {
                    let session = Arc::clone(&session);
                    Box::pin(async move {
                        super::super::persist_event(&session, event).await?;
                        Ok(())
                    })
                }
            })
            .await;
        agent.set_refresh_context(Some(refresh_hook(
            Arc::downgrade(&requests),
            Arc::downgrade(&agent),
        )));
        agent.prompt("go").await.unwrap();

        let calls = provider.calls();
        assert_eq!(calls.len(), 2, "one request per turn");
        let first = user_texts(&calls[0].messages);
        assert!(first.contains(&"m0".to_string()), "{first:?}");
        let second = user_texts(&calls[1].messages);
        assert!(!second.contains(&"m0".to_string()), "{second:?}");
        assert!(!second.contains(&"m2".to_string()), "{second:?}");
        assert!(second.contains(&"m3".to_string()), "{second:?}");
        assert!(
            calls[1]
                .messages
                .iter()
                .any(|message| matches!(message, pa_agent::types::Message::ToolResult(_))),
            "the edit's own tool result stays in the request"
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_refresh_sends_a_message_that_arrived_while_the_view_was_assembled() {
        let (_dir, session, _file) = session_with(4);
        let (requests, _handlers, session, _tmp) = registered(session);
        let initial: Vec<pa_agent::types::AgentMessage> = {
            let context = session.lock().await.active_context();
            context
                .messages
                .iter()
                .filter_map(super::super::session_message_to_loop)
                .collect()
        };
        let agent = Arc::new(Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                system_prompt: Some("s".to_string()),
                model: Some(agent_model()),
                thinking_level: Some(ThinkingLevel::Off),
                tools: None,
                messages: Some(initial),
            },
            ..Default::default()
        }));
        let arrival = pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::User(
            pa_agent::types::UserMessage {
                content: pa_agent::types::UserContent::Text("arrival".to_string()),
                timestamp: 0,
                rest: pa_types::JsonMap::new(),
            },
        ));
        requests.set_live_view(Arc::new({
            let session = Arc::clone(&session);
            let agent = Arc::downgrade(&agent);
            let arrival = arrival.clone();
            move || {
                let session = Arc::clone(&session);
                let agent = agent.clone();
                let arrival = arrival.clone();
                Box::pin(async move {
                    if let Some(agent) = agent.upgrade() {
                        let arrival = arrival.clone();
                        agent
                            .mutate_messages(move |messages| {
                                if !messages.contains(&arrival) {
                                    messages.push(arrival);
                                }
                            })
                            .await;
                    }
                    let context = { session.lock().await.active_context() };
                    let tokens = crate::session_engine::compaction::context_tokens_with_drift(
                        &context.messages,
                        context.usage_drift,
                    );
                    Ok(LiveViewSnapshot {
                        messages: context.messages,
                        drift: context.usage_drift,
                        tokens,
                    })
                })
            }
        }));
        let hook = refresh_hook(Arc::downgrade(&requests), Arc::downgrade(&agent));
        assert!(
            (hook)().await.unwrap().is_none(),
            "no edit is pending, so the loop keeps its transcript"
        );

        requests.mark_refresh();
        let sent = (hook)().await.unwrap().unwrap();
        assert_eq!(
            loop_user_texts(&sent),
            vec!["m0", "m1", "m2", "m3", "arrival"],
            "the request carries the rebuilt view and the late message, once"
        );
        assert!(
            (hook)().await.unwrap().is_none(),
            "one assembly serves one edit"
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_failed_assembly_keeps_the_refresh_pending() {
        let (_dir, session, _file) = session_with(2);
        let (requests, _handlers, _session, _tmp) = registered(session);
        let agent = Arc::new(Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                system_prompt: Some("s".to_string()),
                model: Some(agent_model()),
                thinking_level: Some(ThinkingLevel::Off),
                tools: None,
                messages: None,
            },
            ..Default::default()
        }));
        let hook = refresh_hook(Arc::downgrade(&requests), Arc::downgrade(&agent));
        requests.set_live_view(Arc::new(|| {
            Box::pin(async { Err(anyhow::anyhow!("assembly failed")) })
        }));
        requests.mark_refresh();
        assert!((hook)().await.is_err());
        assert!(
            requests.take_refresh(),
            "the next request must still rebuild the view"
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn the_refresh_hook_does_not_keep_its_agent_alive() {
        let (_dir, session, _file) = session_with(1);
        let requests = Arc::new(TurnBoundaryRequests::new());
        let agent = Arc::new(Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                system_prompt: Some("s".to_string()),
                model: Some(agent_model()),
                thinking_level: Some(ThinkingLevel::Off),
                tools: None,
                messages: None,
            },
            ..Default::default()
        }));
        requests.bind(TurnBoundaryRuntime {
            agent: Arc::clone(&agent),
            session: Arc::new(Mutex::new(session)),
            context_window: Some(200_000),
            model_info: ModelInfo {
                id: "faux-1".to_string(),
                provider: "faux".to_string(),
                api: "test".to_string(),
                input: Vec::new(),
            },
        });
        agent.set_refresh_context(Some(refresh_hook(
            Arc::downgrade(&requests),
            Arc::downgrade(&agent),
        )));
        let weak = Arc::downgrade(&agent);
        drop(agent);
        assert!(
            weak.upgrade().is_some(),
            "the bound runtime still holds its agent"
        );
        drop(requests);
        assert!(
            weak.upgrade().is_none(),
            "the hook must not close a cycle back to its agent: a live kernel would outlive the session"
        );
    }
    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_replaced_turn_is_replaced_and_dropped_again_from_the_record() {
        let (_dir, session, _file) = padded_session(6);
        let (requests, handlers, _session, _tmp) = registered(session);
        let edit = handler(&handlers, "history.edit");
        let first = edit(payload(json!({
            "selector": {"turn": 2, "text": "a".repeat(120)},
        })))
        .await
        .unwrap();
        assert_eq!(first["ok"], true, "{first}");

        let again = edit(payload(json!({
            "selector": {"turn": 2, "text": "b".repeat(40)},
        })))
        .await
        .unwrap();
        assert_eq!(again["ok"], true, "{again}");
        assert_eq!(again["action"], "replaced");

        let runtime = requests.bound().unwrap();
        {
            let session = runtime.session.lock().await;
            let texts = sent_texts(&session);
            assert_eq!(texts.len(), 6, "{texts:?}");
            assert_eq!(texts[1], "b".repeat(40));
        }

        let second = edit(payload(json!({
            "selector": {"turn": 2, "text": "c".repeat(20)},
        })))
        .await
        .unwrap();
        assert_eq!(second["ok"], true, "{second}");
        {
            let session = runtime.session.lock().await;
            assert_eq!(sent_texts(&session)[1], "c".repeat(20));
        }
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_replaced_turn_can_be_dropped_with_a_span_after_a_reread() {
        let (_dir, session, _file) = padded_session(6);
        let (requests, handlers, _session, _tmp) = registered(session);
        let edit = handler(&handlers, "history.edit");
        let first = edit(payload(json!({
            "selector": {"turn": 2, "text": "a".repeat(120)},
        })))
        .await
        .unwrap();
        assert_eq!(first["ok"], true, "{first}");

        let span = edit(payload(json!({"selector": {"turns": [2, 3]}})))
            .await
            .unwrap();
        assert_eq!(span["ok"], true, "{span}");
        assert_eq!(span["action"], "dropped");
        let runtime = requests.bound().unwrap();
        let session = runtime.session.lock().await;
        let texts = sent_texts(&session);
        assert_eq!(texts.len(), 4, "{texts:?}");
        assert!(texts[0].starts_with("m0"), "{texts:?}");
        assert!(texts[1].starts_with("m3"), "{texts:?}");
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_search_answers_with_record_matches_and_never_writes() {
        let (_dir, session, file) = session_with_texts(&[
            "first llama-swap run".to_string(),
            "second".to_string(),
            "third LLAMA-SWAP".to_string(),
        ]);
        let before = std::fs::read(&file).unwrap();
        let (requests, handlers, _session, _tmp) = registered(session);
        let search = handler(&handlers, "history.search");
        let found = search(payload(json!({"selector": {"query": "llama-swap"}})))
            .await
            .unwrap();
        assert_eq!(found["ok"], true);
        assert_eq!(found["count"], 2);
        assert_eq!(found["truncated"], false);
        assert!(!found["matches"][0]["entry"].as_str().unwrap().is_empty());
        assert_eq!(found["matches"][0]["place"], "in_view");
        assert_eq!(found["matches"][0]["turn"], 1);
        assert_eq!(found["matches"][1]["turn"], 3);
        assert!(found["matches"][0]["preview"]
            .as_str()
            .unwrap()
            .contains("llama-swap"));
        assert_eq!(
            std::fs::read(&file).unwrap(),
            before,
            "a search writes nothing"
        );

        handler(&handlers, "history.edit")(payload(json!({
            "selector": {"at_end": true, "text": "llama-swap note"},
        })))
        .await
        .unwrap();
        let noted = search(payload(json!({"selector": {"query": "llama-swap"}})))
            .await
            .unwrap();
        assert_eq!(noted["count"], 3, "the note is recorded text");
        assert_eq!(noted["matches"][2]["place"], "not_sent");

        let read = handler(&handlers, "history.read");
        let owner = found["matches"][0]["entry"].as_str().unwrap().to_string();
        let entry = read(payload(json!({"selector": {"entry": owner}})))
            .await
            .unwrap();
        assert_eq!(entry["ok"], true);
        assert_eq!(entry["text"], "first llama-swap run");

        let denied = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"query": "x"},
        })))
        .await
        .unwrap();
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["error"]["kind"], "bad-selector");
        assert_eq!(denied["error"]["method"], "edit");

        let empty = search(payload(json!({"selector": {"query": "  "}})))
            .await
            .unwrap();
        assert_eq!(empty["ok"], false);
        assert_eq!(empty["error"]["kind"], "bad-selector");
        assert_eq!(empty["error"]["method"], "search");
        assert_eq!(empty["error"]["selector"], json!({"query": "  "}));
        assert_eq!(
            empty["error"]["message"],
            "query must be a non-empty string"
        );

        let runtime = requests.bound().unwrap();
        assert_eq!(
            edit_rows(&*runtime.session.lock().await),
            1,
            "only the note is a row; the searches, the read and the refusal wrote nothing"
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_collapsed_row_is_searchable_and_readable_through_the_host() {
        let (_dir, session, _file) = padded_session(6);
        let (requests, handlers, _session, _tmp) = registered(session);
        let written = handler(&handlers, "history.edit")(payload(json!({
            "selector": {"turn": 2, "text": "small"},
        })))
        .await
        .unwrap();
        assert_eq!(written["ok"], true, "{written}");

        let search = handler(&handlers, "history.search");
        let found = search(payload(json!({"selector": {"query": "m1"}})))
            .await
            .unwrap();
        assert_eq!(found["count"], 1);
        assert_eq!(found["matches"][0]["place"], "dropped");
        assert!(found["matches"][0]["turn"].is_null());

        let live = search(payload(
            json!({"selector": {"query": "m1", "scope": "view"}}),
        ))
        .await
        .unwrap();
        assert_eq!(live["count"], 0);

        let entry = handler(&handlers, "history.read");
        let owner = found["matches"][0]["entry"].as_str().unwrap().to_string();
        let read = entry(payload(json!({"selector": {"entry": owner}})))
            .await
            .unwrap();
        assert_eq!(read["ok"], true);
        assert!(read["text"].as_str().unwrap().starts_with("m1"));

        let runtime = requests.bound().unwrap();
        assert_eq!(edit_rows(&*runtime.session.lock().await), 1);
    }

    fn loop_message(text: &str) -> pa_agent::types::AgentMessage {
        pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::User(
            pa_agent::types::UserMessage {
                content: pa_agent::types::UserContent::Text(text.to_string()),
                timestamp: 0,
                rest: pa_types::JsonMap::new(),
            },
        ))
    }

    #[test]
    fn an_adopted_exchange_is_kept_once_and_a_repeat_elsewhere_is_kept() {
        let call = loop_message("call");
        let result = loop_message("result");
        let mut view = vec![loop_message("m0"), call.clone()];
        adopt_arrivals(&mut view, vec![call, result.clone()]);
        assert_eq!(
            view,
            vec![loop_message("m0"), loop_message("call"), result.clone()],
            "the committed exchange arrives once, by reference"
        );

        let mut repeated = vec![loop_message("m0"), loop_message("m1")];
        adopt_arrivals(&mut repeated, vec![loop_message("m0")]);
        assert_eq!(
            repeated,
            vec![loop_message("m0"), loop_message("m1"), loop_message("m0")],
            "a message the view repeats elsewhere is still an arrival"
        );

        let mut empty: Vec<pa_agent::types::AgentMessage> = Vec::new();
        adopt_arrivals(&mut empty, vec![result.clone()]);
        assert_eq!(empty, vec![result]);
    }
}
