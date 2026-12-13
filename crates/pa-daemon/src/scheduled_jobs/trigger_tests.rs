//! Hook-trigger delivery: context crossings, compaction attempts, session
//! binds, idle intervals, and the shared context cooldown.

use super::*;
use crate::engine::PromptRequest;
use crate::worker::SessionCore;
use pa_core::cron::store::CreateAgentCronJobInput;
use pa_core::session_engine::turn_boundary::ContextUsage;

struct UsageEngine {
    percent: Mutex<f64>,
}

impl SessionEngine for UsageEngine {
    fn run_prompt(
        &self,
        _: usize,
        _: PromptRequest,
        _: &dyn Fn() -> bool,
        _: &mut dyn FnMut(crate::engine::EngineEvent) -> crate::engine::EmitResult,
    ) {
    }

    fn run_side_question(
        &self,
        request: crate::engine::SideQuestionRequest,
        signal: &pa_agent::abort::AbortSignal,
        sink: &pa_core::session_engine::side_question::SideQuestionSink,
    ) -> crate::engine::SideQuestionOutcome {
        crate::engine::ScriptedEngine::default().run_side_question(request, signal, sink)
    }

    fn run_compaction(
        &self,
        request: crate::engine::CompactionRequest,
        signal: &pa_agent::abort::AbortSignal,
    ) -> crate::engine::CompactionOutcome {
        crate::engine::ScriptedEngine::default().run_compaction(request, signal)
    }

    fn run_branch_summary(
        &self,
        request: crate::engine::BranchSummaryRequest,
        signal: &pa_agent::abort::AbortSignal,
    ) -> crate::engine::BranchSummaryOutcome {
        crate::engine::ScriptedEngine::default().run_branch_summary(request, signal)
    }

    fn rebuild_session_context(
        &self,
        _: Vec<pa_types::session::FileEntry>,
        _: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn live_context_usage(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<Option<ContextUsage>>> + Send + '_>,
    > {
        let percent = *self.percent.lock().unwrap();
        Box::pin(async move {
            Ok(Some(ContextUsage {
                tokens: Some(percent as u64),
                context_window: 100,
                percent: Some(percent),
            }))
        })
    }
}

fn test_core() -> Arc<Mutex<SessionCore>> {
    let mut core = SessionCore::test_core(None, "/w".to_string());
    core.active_session_id = "live-1".to_string();
    Arc::new(Mutex::new(core))
}

fn test_store(dir: &std::path::Path) -> Arc<AgentCronJobStore> {
    let store = Arc::new(AgentCronJobStore::for_session_artifacts());
    let artifact = dir.join("artifact");
    std::fs::create_dir_all(&artifact).unwrap();
    store.register_session_artifact("session-1", &artifact);
    store
}

fn trigger(store: &AgentCronJobStore, text: &str, now: u64) -> AgentCronJob {
    store
        .create_rlm_heartbeat(&CreateAgentCronJobInput {
            active_session_id: "live-1".to_string(),
            session_id: "session-1".to_string(),
            session_file: "/w/session.jsonl".to_string(),
            cwd: "/w".to_string(),
            prompt: "trim the context".to_string(),
            schedule_text: String::new(),
            trigger: Some(text.to_string()),
            now: Some(now),
            ..Default::default()
        })
        .unwrap()
}

fn make_hooks(
    core: &Arc<Mutex<SessionCore>>,
    store: &Arc<AgentCronJobStore>,
    engine: Option<&Arc<dyn SessionEngine>>,
) -> Arc<QueueHooks> {
    Arc::new(QueueHooks {
        core: Arc::clone(core),
        work_notify: Arc::new(Notify::new()),
        user_bash: Arc::new(crate::user_bash::UserBash::new()),
        store: Arc::clone(store),
        recovery: Arc::new(Mutex::new(None)),
        engine: Mutex::new(engine.map(Arc::downgrade)),
    })
}

fn pop(core: &Arc<Mutex<SessionCore>>) -> Option<QueuedItem> {
    let mut core = core.lock().unwrap();
    core.steering
        .pop_front()
        .or_else(|| core.follow_up.pop_front())
}

fn drain(core: &Arc<Mutex<SessionCore>>) -> Vec<QueuedItem> {
    let mut items = Vec::new();
    while let Some(item) = pop(core) {
        items.push(item);
    }
    items
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn a_context_crossing_fires_once_and_rearms_below_the_band() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = test_store(dir.path());
    let core = test_core();
    let usage = Arc::new(UsageEngine {
        percent: Mutex::new(74.0),
    });
    let engine: Arc<dyn SessionEngine> = usage.clone();
    let hooks = make_hooks(&core, &store, Some(&engine));
    let job = trigger(&store, "context:75", 1_700_000_000_000);

    hooks
        .observe_settled_turn(Vec::new(), 1_700_000_000_000)
        .await;
    assert!(drain(&core).is_empty(), "74% is below the threshold");

    *usage.percent.lock().unwrap() = 75.0;
    hooks
        .observe_settled_turn(Vec::new(), 1_700_000_001_000)
        .await;
    let fired = drain(&core);
    assert_eq!(fired.len(), 1);
    assert!(fired[0].message.starts_with("[hook: context:75]"));
    assert!(fired[0]
        .message
        .contains("Context usage: 75% (threshold 75%)"));
    let row = store
        .list()
        .into_iter()
        .find(|candidate| candidate.id == job.id)
        .unwrap();
    assert_eq!(row.run_count, 1);
    assert!(!row.trigger_armed);

    // A long turn above the threshold does not fire again.
    *usage.percent.lock().unwrap() = 90.0;
    hooks
        .observe_settled_turn(Vec::new(), 1_700_000_002_000)
        .await;
    assert!(drain(&core).is_empty());

    // Falling to 60% re-arms; the next crossing fires a second time.
    *usage.percent.lock().unwrap() = 60.0;
    hooks
        .observe_settled_turn(Vec::new(), 1_700_000_003_000)
        .await;
    assert!(drain(&core).is_empty());
    let row = store
        .list()
        .into_iter()
        .find(|candidate| candidate.id == job.id)
        .unwrap();
    assert!(row.trigger_armed);

    *usage.percent.lock().unwrap() = 75.0;
    hooks
        .observe_settled_turn(Vec::new(), 1_700_000_061_000)
        .await;
    assert_eq!(drain(&core).len(), 1);
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn a_compaction_attempt_fires_with_its_outcome_and_entry() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = test_store(dir.path());
    let core = test_core();
    let engine: Arc<dyn SessionEngine> = Arc::new(UsageEngine {
        percent: Mutex::new(10.0),
    });
    let hooks = make_hooks(&core, &store, Some(&engine));
    let job = trigger(&store, "compaction:settled", 1_700_000_000_000);

    hooks.observe_compaction(
        &CompactionObservation {
            outcome: "ran",
            entry: json!({ "firstKeptEntryId": "entry-1" }),
            error: None,
        },
        1_700_000_000_000,
    );
    let fired = drain(&core);
    assert_eq!(fired.len(), 1);
    assert!(fired[0].message.starts_with("[hook: compaction:settled]"));
    assert!(fired[0].message.contains("Outcome: ran"));
    assert!(fired[0].message.contains("Entry: entry-1"));
    let row = store
        .list()
        .into_iter()
        .find(|candidate| candidate.id == job.id)
        .unwrap();
    assert_eq!(row.run_count, 1);

    // A second attempt inside the shared cooldown is dropped.
    hooks.observe_compaction(
        &CompactionObservation {
            outcome: "skipped",
            entry: Value::Null,
            error: None,
        },
        1_700_000_030_000,
    );
    assert!(drain(&core).is_empty());

    // A later attempt fires once with the skipped outcome.
    hooks.observe_compaction(
        &CompactionObservation {
            outcome: "skipped",
            entry: Value::Null,
            error: None,
        },
        1_700_000_061_000,
    );
    let fired = drain(&core);
    assert_eq!(fired.len(), 1);
    assert!(fired[0].message.contains("Outcome: skipped"));
    assert!(fired[0].message.contains("Entry: none"));

    // A failed attempt reports the failure and its error, not a bare skip.
    hooks.observe_compaction(
        &CompactionObservation::from_outcome(&crate::engine::CompactionOutcome::Failed {
            error: "summarizer route gone".to_string(),
        }),
        1_700_000_122_000,
    );
    let fired = drain(&core);
    assert_eq!(fired.len(), 1);
    assert!(fired[0].message.contains("Outcome: failed"));
    assert!(fired[0].message.contains("Error: summarizer route gone"));
}

#[pa_test_scratch::pa_test]
#[test]
fn compaction_events_keep_skip_failure_and_abort_distinct() {
    let entry = json!({ "firstKeptEntryId": "entry-1" });
    let ran = CompactionObservation::from_event(&json!({ "result": { "ok": true } }), &entry);
    assert_eq!(ran.outcome, "ran");
    assert_eq!(ran.error, None);

    let skipped = CompactionObservation::from_event(
        &json!({ "errorMessage": "nothing to compact", "errorSeverity": "warning" }),
        &Value::Null,
    );
    assert_eq!(skipped.outcome, "skipped");
    assert_eq!(skipped.error, None);

    let failed = CompactionObservation::from_event(
        &json!({ "errorMessage": "summarizer route gone" }),
        &Value::Null,
    );
    assert_eq!(failed.outcome, "failed");
    assert_eq!(failed.error.as_deref(), Some("summarizer route gone"));

    let aborted = CompactionObservation::from_event(&json!({ "aborted": true }), &Value::Null);
    assert_eq!(aborted.outcome, "aborted");
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn session_resume_fires_once_even_across_a_worker_restart() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = test_store(dir.path());
    let core = test_core();
    let engine: Arc<dyn SessionEngine> = Arc::new(UsageEngine {
        percent: Mutex::new(10.0),
    });
    let hooks = make_hooks(&core, &store, Some(&engine));
    let job = trigger(&store, "session:resume", 1_700_000_000_000);

    hooks.observe_session(false, 1_700_000_000_000);
    assert!(drain(&core).is_empty(), "a fresh session is not a resume");

    hooks.observe_session(true, 1_700_000_001_000);
    let fired = drain(&core);
    assert_eq!(fired.len(), 1);
    assert!(fired[0].message.contains("Session resumed."));
    let row = store
        .list()
        .into_iter()
        .find(|candidate| candidate.id == job.id)
        .unwrap();
    assert_eq!(row.run_count, 1);

    // A replacement/restart rebinds the same row: no second resume.
    let restarted_core = test_core();
    let restarted_hooks = make_hooks(&restarted_core, &store, Some(&engine));
    restarted_hooks.observe_session(true, 1_700_000_002_000);
    assert!(drain(&restarted_core).is_empty());
    let row = store
        .list()
        .into_iter()
        .find(|candidate| candidate.id == job.id)
        .unwrap();
    assert_eq!(row.run_count, 1);
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn session_start_fires_once_and_not_on_a_restart() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = test_store(dir.path());
    let core = test_core();
    let engine: Arc<dyn SessionEngine> = Arc::new(UsageEngine {
        percent: Mutex::new(10.0),
    });
    let hooks = make_hooks(&core, &store, Some(&engine));
    let job = trigger(&store, "session:start", 1_700_000_000_000);

    hooks.observe_session(false, 1_700_000_000_000);
    let fired = drain(&core);
    assert_eq!(fired.len(), 1);
    assert!(fired[0].message.contains("Session started."));
    let row = store
        .list()
        .into_iter()
        .find(|candidate| candidate.id == job.id)
        .unwrap();
    assert_eq!(row.run_count, 1);

    // A replacement worker on the same session is a resume, not a new start.
    let restarted_core = test_core();
    let restarted_hooks = make_hooks(&restarted_core, &store, Some(&engine));
    restarted_hooks.observe_session(true, 1_700_000_002_000);
    assert!(drain(&restarted_core).is_empty());
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn idle_fires_once_per_interval_and_is_silent_while_attached() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = test_store(dir.path());
    let core = test_core();
    let engine: Arc<dyn SessionEngine> = Arc::new(UsageEngine {
        percent: Mutex::new(10.0),
    });
    let hooks = make_hooks(&core, &store, Some(&engine));
    let base = 1_700_000_000_000;
    let job = trigger(&store, "idle:5m", base);
    core.lock().unwrap().last_activity_ms = base;

    hooks.fire_idle_triggers(base + 240_000);
    assert!(drain(&core).is_empty(), "four minutes is too early");

    // A detached session running a turn is not idle, even with empty lanes.
    core.lock().unwrap().busy = true;
    assert!(hooks.next_idle_deadline().is_none());
    hooks.fire_idle_triggers(base + 300_000);
    assert!(drain(&core).is_empty(), "a busy turn is not idle");
    core.lock().unwrap().busy = false;

    hooks.fire_idle_triggers(base + 300_000);
    let fired = drain(&core);
    assert_eq!(fired.len(), 1);
    assert!(fired[0].message.contains("Idle for idle:5m"));
    let row = store
        .list()
        .into_iter()
        .find(|candidate| candidate.id == job.id)
        .unwrap();
    assert_eq!(row.run_count, 1);

    // A second interval has not elapsed yet.
    hooks.fire_idle_triggers(base + 540_000);
    assert!(drain(&core).is_empty());

    // An attached client keeps the trigger silent.
    core.lock()
        .unwrap()
        .attached_client_ids
        .push("client-1".to_string());
    hooks.fire_idle_triggers(base + 1_200_000);
    assert!(drain(&core).is_empty());

    // Detach starts a full interval from the activity, then it fires again.
    core.lock().unwrap().attached_client_ids.clear();
    core.lock().unwrap().last_activity_ms = base + 1_200_000;
    hooks.fire_idle_triggers(base + 1_440_000);
    assert!(drain(&core).is_empty());
    hooks.fire_idle_triggers(base + 1_500_000);
    assert_eq!(drain(&core).len(), 1);
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn context_and_compaction_share_one_prompt_per_minute() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = test_store(dir.path());
    let core = test_core();
    let engine: Arc<dyn SessionEngine> = Arc::new(UsageEngine {
        percent: Mutex::new(90.0),
    });
    let hooks = make_hooks(&core, &store, Some(&engine));
    let context = trigger(&store, "context:75", 1_700_000_000_000);
    let compaction = trigger(&store, "compaction:settled", 1_700_000_000_001);

    hooks
        .observe_settled_turn(
            vec![CompactionObservation {
                outcome: "ran",
                entry: json!({ "firstKeptEntryId": "entry-9" }),
                error: None,
            }],
            1_700_000_001_000,
        )
        .await;
    let fired = drain(&core);
    assert_eq!(fired.len(), 1, "one prompt across both triggers");
    assert!(fired[0].message.starts_with("[hook: compaction:settled]"));

    let rows = store.list();
    let compaction_row = rows
        .iter()
        .find(|candidate| candidate.id == compaction.id)
        .unwrap();
    let context_row = rows
        .iter()
        .find(|candidate| candidate.id == context.id)
        .unwrap();
    assert_eq!(compaction_row.run_count, 1);
    assert_eq!(context_row.run_count, 0);
    assert!(
        !context_row.trigger_armed,
        "the suppressed crossing is consumed"
    );
}
