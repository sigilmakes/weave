//! The turn-boundary unit battery: the model-info reports, the compact
//! family round trips and the context usage.
use super::*;
use crate::kernel::shared::{HostRequestHandlers, HostRequestPayload};
use crate::session::manager::SessionManager;
use crate::session_engine::compaction::estimate_tokens;
use crate::session_engine::tool_bridge::bridge_tool;
use crate::tools::tool_definition::ToolDefinition;
use pa_agent::agent::{Agent, AgentInitialState, AgentOptions};
use pa_agent::scripted::ScriptedProvider;
use pa_agent::types::ThinkingLevel;
use pa_types::ai::{
    AssistantContentBlock, AssistantMessage, StopReason, TextContent, Usage, UserContent,
};
use pa_types::session::AgentMessage as SessionMessage;

fn payload(data: Value) -> HostRequestPayload {
    HostRequestPayload { data }
}

fn model_info() -> ModelInfo {
    ModelInfo {
        id: "faux-1".to_string(),
        provider: "faux".to_string(),
        api: "test".to_string(),
        input: vec![pa_types::ai::ModelInput::Text],
    }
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

fn user_entry(text: &str) -> SessionMessage {
    SessionMessage::User(pa_types::ai::UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp: 1,
        rest: serde_json::Map::default(),
    })
}

fn assistant_entry(text: &str) -> SessionMessage {
    SessionMessage::Assistant(AssistantMessage {
        content: vec![AssistantContentBlock::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })],
        api: "test".to_string(),
        provider: "faux".to_string(),
        model: "faux-1".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: Usage {
            rest: pa_types::JsonMap::new(),
            input: 40,
            output: 10,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 50,
            cost: pa_types::ai::UsageCost::default(),
        },
        stop_reason: StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 1,
        rest: serde_json::Map::default(),
    })
}

/// A persisted session manager with a small conversation to summarize
/// (`end_with_compaction` flips it into the `already compacted` shape).
fn session_with_history(end_with_compaction: bool) -> (tempfile::TempDir, SessionManager) {
    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let mut session = SessionManager::in_memory(dir.path());
    session.materialize_session_file(Some(session_dir)).unwrap();
    for text in ["alpha task", "beta task", "gamma task"] {
        session.append_message(user_entry(text)).unwrap();
        session
            .append_message(assistant_entry(&format!("{text} done")))
            .unwrap();
    }
    if end_with_compaction {
        let first_kept = session.get_all_entries()[1]
            .id()
            .unwrap_or_default()
            .to_string();
        session
            .append_compaction(pa_types::session::CompactionEntry {
                summary: "summary".to_string(),
                first_kept_entry_id: Some(first_kept),
                tokens_before: 10,
                ..Default::default()
            })
            .unwrap();
    }
    (dir, session)
}

fn session_without_history() -> (tempfile::TempDir, SessionManager) {
    let dir = tempfile::TempDir::new().unwrap();
    let mut session = SessionManager::in_memory(dir.path());
    session
        .materialize_session_file(Some(dir.path().join("session")))
        .unwrap();
    (dir, session)
}

fn registered(requests: &Arc<TurnBoundaryRequests>) -> HostRequestHandlers {
    let mut handlers = HostRequestHandlers::default();
    requests.register_model_info_handler(&mut handlers, model_info());
    // A tiny keep-recent budget: a short conversation has history to
    // summarize above it.
    requests.register_compact_handlers(&mut handlers, 1);
    handlers
}

fn handler(
    handlers: &HostRequestHandlers,
    request_type: &str,
) -> crate::kernel::shared::HostHandlerFn {
    handlers.get(request_type).expect("registered").clone()
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn model_info_reports_the_bound_model() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    let handlers = registered(&requests);
    // Before the runtime binds, the registration-time facts answer.
    let response = handler(&handlers, "model.info")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(response["id"], "faux-1");
    assert_eq!(response["provider"], "faux");
    assert_eq!(response["input"], json!(["text"]));
    // A bound runtime stays authoritative.
    let session = Arc::new(Mutex::new(SessionManager::in_memory(std::path::Path::new(
        "/tmp",
    ))));
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            system_prompt: Some("s".to_string()),
            model: Some(agent_model()),
            thinking_level: Some(ThinkingLevel::Off),
            tools: None,
            messages: None,
        },
        stream_fn: None,
        ..Default::default()
    }));
    requests.bind(TurnBoundaryRuntime {
        agent,
        session,
        context_window: Some(100_000),
        model_info: ModelInfo {
            id: "other-1".to_string(),
            provider: "other".to_string(),
            api: "test".to_string(),
            input: Vec::new(),
        },
    });
    let response = handler(&handlers, "model.info")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(response["id"], "other-1");
    assert_eq!(response["provider"], "other");
    assert_eq!(response["input"], json!([]));
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn model_info_reports_audio_and_transport_tool_output_capability() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    let mut handlers = HostRequestHandlers::default();
    requests.register_model_info_handler(
        &mut handlers,
        ModelInfo {
            id: "gpt-6.3-astra".to_string(),
            provider: "openai-codex".to_string(),
            api: "openai-codex-responses".to_string(),
            input: vec![
                pa_types::ai::ModelInput::Text,
                pa_types::ai::ModelInput::Image,
                pa_types::ai::ModelInput::Audio,
            ],
        },
    );
    let response = handler(&handlers, "model.info")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(response["input"], json!(["text", "image", "audio"]));
    assert_eq!(
        response["toolOutputMedia"],
        json!(["text", "image", "audio"]),
        "codex carries audio in a tool result"
    );

    // The same modalities over the public Responses API cannot put audio in a
    // tool result: the reader must see that limitation from model.info alone.
    let mut handlers = HostRequestHandlers::default();
    let requests = Arc::new(TurnBoundaryRequests::new());
    requests.register_model_info_handler(
        &mut handlers,
        ModelInfo {
            id: "gpt-6.3-astra".to_string(),
            provider: "openai".to_string(),
            api: "openai-responses".to_string(),
            input: vec![
                pa_types::ai::ModelInput::Text,
                pa_types::ai::ModelInput::Image,
                pa_types::ai::ModelInput::Audio,
            ],
        },
    );
    let response = handler(&handlers, "model.info")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(response["toolOutputMedia"], json!(["text", "image"]));
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn rebind_after_a_model_switch_reports_the_audio_transport_live() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    let mut handlers = HostRequestHandlers::default();
    requests.register_model_info_handler(&mut handlers, model_info());
    let session = Arc::new(Mutex::new(SessionManager::in_memory(std::path::Path::new(
        "/tmp",
    ))));
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            system_prompt: Some("s".to_string()),
            model: Some(agent_model()),
            thinking_level: Some(ThinkingLevel::Off),
            tools: None,
            messages: None,
        },
        stream_fn: None,
        ..Default::default()
    }));
    requests.bind(TurnBoundaryRuntime {
        agent,
        session,
        context_window: Some(100_000),
        model_info: model_info(),
    });
    let response = handler(&handlers, "model.info")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(response["input"], json!(["text"]));
    assert_eq!(response["toolOutputMedia"], json!(["text"]));

    // `/model` and failover call `update_model_facts`, which rebinds these
    // facts without reassembling the session.
    requests.rebind_model_facts(
        ModelInfo {
            id: "gpt-6-astra".to_string(),
            provider: "openai-codex".to_string(),
            api: "openai-codex-responses".to_string(),
            input: vec![
                pa_types::ai::ModelInput::Text,
                pa_types::ai::ModelInput::Image,
                pa_types::ai::ModelInput::Audio,
            ],
        },
        Some(500_000),
    );
    let response = handler(&handlers, "model.info")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(response["id"], "gpt-6-astra");
    assert_eq!(response["provider"], "openai-codex");
    assert_eq!(response["input"], json!(["text", "image", "audio"]));
    assert_eq!(
        response["toolOutputMedia"],
        json!(["text", "image", "audio"]),
        "the codex transport carries audio in a tool result"
    );
    assert_eq!(requests.bound().unwrap().context_window, Some(500_000));
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn compact_run_validates_and_reports_no_active_turn() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    let handlers = registered(&requests);
    // Non-string instructions error with the exact TS message.
    let error = handler(&handlers, "compact.run")(payload(json!({
        "instructions": 5
    })))
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "compact.run instructions must be a string when provided"
    );
    // Without a bound runtime there is no turn to schedule against.
    let response = handler(&handlers, "compact.run")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(response["scheduled"], false);
    assert_eq!(
        response["reason"],
        "no active turn; compaction can only be requested while a turn is running"
    );
    // An idle agent answers the same way, and status stays clear.
    let (_session_dir, session) = session_with_history(false);
    let session = Arc::new(Mutex::new(session));
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            system_prompt: Some("s".to_string()),
            model: Some(agent_model()),
            thinking_level: Some(ThinkingLevel::Off),
            tools: None,
            messages: None,
        },
        stream_fn: None,
        ..Default::default()
    }));
    requests.bind(TurnBoundaryRuntime {
        agent,
        session,
        context_window: Some(100_000),
        model_info: model_info(),
    });
    let response = handler(&handlers, "compact.run")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(response["scheduled"], false);
    let status = handler(&handlers, "compact.status")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(status["scheduled"], false);
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn compact_run_prepare_skips_report_the_ts_reasons() {
    for ((_session_dir, case), expected) in [
        // A branch ending in a compaction has nothing new to summarize.
        (session_with_history(true), "already compacted"),
        // A fresh session has no summarizable history.
        (session_without_history(), "session is too short to compact"),
    ] {
        // A fresh request cell per case: the runtime binds once.
        let requests = Arc::new(TurnBoundaryRequests::new());
        registered(&requests);
        let session = Arc::new(Mutex::new(case));
        let provider = Arc::new(ScriptedProvider::new(agent_model()));
        provider.push_tool_call_turn(None, vec![("call-1", "probe", json!({}))]);
        provider.push_text_turn("done");
        let probe = probe_tool(&requests, "probe", "compact.run", json!({}));
        let agent = Arc::new(Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                system_prompt: Some("s".to_string()),
                model: Some(agent_model()),
                thinking_level: Some(ThinkingLevel::Off),
                tools: Some(vec![probe.tool.clone()]),
                messages: None,
            },
            stream_fn: Some(provider.stream_fn()),
            ..Default::default()
        }));
        requests.bind(TurnBoundaryRuntime {
            agent,
            session,
            context_window: Some(100_000),
            model_info: model_info(),
        });
        // The empty-history case: strip the conversation entries (the
        // handler sees them through the bound session).
        let agent = requests.bound().expect("bound").agent.clone();
        agent.prompt("run the probe tool").await.unwrap();
        agent.wait_for_idle().await;
        let response = probe.result().await;
        assert_eq!(response["scheduled"], false, "case={expected}");
        assert_eq!(response["reason"], expected);
        assert!(requests.take_compaction().await.is_none());
    }
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn compact_run_schedules_inside_a_tool_call_and_status_sees_it() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    let handlers = registered(&requests);
    let (_session_dir, session) = session_with_history(false);
    let session = Arc::new(Mutex::new(session));
    let provider = Arc::new(ScriptedProvider::new(agent_model()));
    provider.push_tool_call_turn(None, vec![("call-1", "probe", json!({}))]);
    provider.push_text_turn("done");
    let probe = probe_tool(
        &requests,
        "probe",
        "compact.run",
        json!({ "instructions": "keep the failing test names" }),
    );
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            system_prompt: Some("s".to_string()),
            model: Some(agent_model()),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![probe.tool.clone()]),
            messages: None,
        },
        stream_fn: Some(provider.stream_fn()),
        ..Default::default()
    }));
    requests.bind(TurnBoundaryRuntime {
        agent,
        session,
        context_window: Some(100_000),
        model_info: model_info(),
    });
    let agent = requests.bound().expect("bound").agent.clone();
    agent.prompt("run the probe tool").await.unwrap();
    agent.wait_for_idle().await;

    // The handler ran inside the tool call (mid-turn) and scheduled.
    let response = probe.result().await;
    assert_eq!(response["scheduled"], true);
    assert_eq!(
        response["note"],
        "Compaction runs when the current turn ends; you resume automatically afterwards. Continue working normally."
    );
    // compact.status reports the estimate over the session entries and
    // the scheduled flag (the estimate is the chars/4 sum: no usage).
    let status = handler(&handlers, "compact.status")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(status["scheduled"], true);
    assert_eq!(status["context_window"], 100_000);
    assert!(status["tokens"].as_u64().unwrap() > 0, "{status}");
    assert!(status["percent"].as_f64().unwrap() > 0.0, "{status}");
    assert_eq!(
        requests.take_compaction().await,
        Some(PendingCompaction {
            instructions: Some("keep the failing test names".to_string())
        })
    );
    assert!(requests.take_compaction().await.is_none());
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn clear_pending_drops_scheduled_requests() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    registered(&requests);
    let (_session_dir, session) = session_with_history(false);
    let session = Arc::new(Mutex::new(session));
    let provider = Arc::new(ScriptedProvider::new(agent_model()));
    provider.push_tool_call_turn(None, vec![("call-1", "probe", json!({}))]);
    provider.push_text_turn("done");
    let probe = probe_tool(
        &requests,
        "probe",
        "compact.run",
        json!({ "instructions": "x" }),
    );
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            system_prompt: Some("s".to_string()),
            model: Some(agent_model()),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![probe.tool.clone()]),
            messages: None,
        },
        stream_fn: Some(provider.stream_fn()),
        ..Default::default()
    }));
    requests.bind(TurnBoundaryRuntime {
        agent,
        session,
        context_window: Some(100_000),
        model_info: model_info(),
    });
    let agent = requests.bound().expect("bound").agent.clone();
    agent.prompt("run the probe tool").await.unwrap();
    agent.wait_for_idle().await;
    assert_eq!(probe.result().await["scheduled"], true);
    assert!(requests.compaction_scheduled().await);
    requests.clear_pending().await;
    assert!(requests.take_compaction().await.is_none());
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn compact_run_merges_instructions_into_a_pending_request() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    registered(&requests);
    let (_session_dir, session) = session_with_history(false);
    let session = Arc::new(Mutex::new(session));
    let provider = Arc::new(ScriptedProvider::new(agent_model()));
    provider.push_tool_call_turn(None, vec![("call-1", "probe-a", json!({}))]);
    provider.push_tool_call_turn(None, vec![("call-2", "probe-b", json!({}))]);
    provider.push_text_turn("done");
    let probe = probe_tool(
        &requests,
        "probe-a",
        "compact.run",
        json!({ "instructions": "first" }),
    );
    let probe_again = probe_tool(&requests, "probe-b", "compact.run", json!({}));
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            system_prompt: Some("s".to_string()),
            model: Some(agent_model()),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![probe.tool.clone(), probe_again.tool.clone()]),
            messages: None,
        },
        stream_fn: Some(provider.stream_fn()),
        ..Default::default()
    }));
    requests.bind(TurnBoundaryRuntime {
        agent,
        session,
        context_window: Some(100_000),
        model_info: model_info(),
    });
    let agent = requests.bound().expect("bound").agent.clone();
    agent.prompt("run both probes").await.unwrap();
    agent.wait_for_idle().await;
    assert_eq!(probe.result().await["scheduled"], true);
    assert_eq!(probe_again.result().await["scheduled"], true);
    assert_eq!(
        requests.take_compaction().await,
        Some(PendingCompaction {
            instructions: Some("first".to_string())
        })
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn context_usage_anchors_on_the_last_valid_assistant_usage() {
    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let mut session = SessionManager::in_memory(dir.path());
    session.materialize_session_file(Some(session_dir)).unwrap();
    let mut assistant = assistant_entry("done");
    let SessionMessage::Assistant(ref mut message) = assistant else {
        unreachable!();
    };
    message.usage = Usage {
        rest: pa_types::JsonMap::new(),
        input: 100,
        output: 20,
        cache_read: 0,
        cache_write: 0,
        total_tokens: 130,
        cost: pa_types::ai::UsageCost::default(),
    };
    session.append_message(assistant).unwrap();
    session
        .append_message(user_entry("a somewhat long trailing message"))
        .unwrap();
    let context = session.active_context();
    assert!(context_usage(&context.messages, context.usage_drift, None).is_none());
    let usage = context_usage(&context.messages, context.usage_drift, Some(100_000)).unwrap();
    // The usage anchor plus the trailing estimate (chars/4).
    let trailing = "a somewhat long trailing message".chars().count() as u64 / 4;
    assert_eq!(usage.tokens, Some(130 + trailing));
    assert_eq!(usage.context_window, 100_000);
    let percent = usage.percent.unwrap();
    assert!((percent - (usage.tokens.unwrap() as f64 / 100_000.0 * 100.0)).abs() < 1e-9);
}

#[pa_test_scratch::pa_test]
#[test]
fn context_usage_after_a_compaction_falls_back_to_the_view_estimate() {
    let (_session_dir, mut session) = session_with_history(false);
    let first_kept = session.get_all_entries()[1]
        .id()
        .unwrap_or_default()
        .to_string();
    session
        .append_compaction(pa_types::session::CompactionEntry {
            summary: "summary".to_string(),
            first_kept_entry_id: Some(first_kept),
            tokens_before: 10,
            ..Default::default()
        })
        .unwrap();
    let context = session.active_context();
    let usage = context_usage(&context.messages, context.usage_drift, Some(100_000)).unwrap();
    let chars: u64 = context.messages.iter().map(estimate_tokens).sum();
    assert_eq!(usage.tokens, Some(chars), "no observation covers the view");
    assert_eq!(usage.percent, Some(chars as f64 / 100_000.0 * 100.0));
    assert_eq!(usage.context_window, 100_000);
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn no_live_view_falls_back_to_the_edit_aware_walk() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    let handlers = registered(&requests);
    let dir = tempfile::TempDir::new().unwrap();
    let mut session = SessionManager::in_memory(dir.path());
    session
        .materialize_session_file(Some(dir.path().join("session")))
        .unwrap();
    session
        .append_message(user_entry(&"x".repeat(40_000)))
        .unwrap();
    session.append_message(user_entry("kept")).unwrap();
    let mut assistant = assistant_entry("ok");
    if let SessionMessage::Assistant(message) = &mut assistant {
        message.usage.total_tokens = 70_000;
    }
    session.append_message(assistant).unwrap();
    session
        .append_context_edit(pa_types::session::ContextEditEntry {
            by: "agent".to_string(),
            changes: vec![pa_types::session::ContextChange::Drop {
                at: pa_types::session::ContextTarget::Point(
                    pa_types::session::ContextSelector::Position(0),
                ),
            }],
            patch: None,
            note: None,
            effect: None,
        })
        .unwrap();
    let session = Arc::new(tokio::sync::Mutex::new(session));
    requests.bind(TurnBoundaryRuntime {
        agent: Arc::new(Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                system_prompt: Some("s".to_string()),
                model: Some(agent_model()),
                thinking_level: Some(ThinkingLevel::Off),
                tools: None,
                messages: None,
            },
            ..Default::default()
        })),
        session: Arc::clone(&session),
        context_window: Some(100_000),
        model_info: model_info(),
    });
    let status = handler(&handlers, "compact.status")(payload(json!({})))
        .await
        .unwrap();
    assert_eq!(
        status["tokens"], 60_000,
        "the anchor's 70_000 minus the 10_000-token row the edit dropped"
    );
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn a_failing_installed_live_view_propagates_the_assembly_error() {
    let requests = Arc::new(TurnBoundaryRequests::new());
    let handlers = registered(&requests);
    let (_session_dir, session) = session_with_history(false);
    requests.set_live_view(Arc::new(|| {
        Box::pin(async { Err(anyhow::anyhow!("assembly failed")) })
    }));
    requests.bind(TurnBoundaryRuntime {
        agent: Arc::new(Agent::new(AgentOptions::default())),
        session: Arc::new(Mutex::new(session)),
        context_window: Some(100_000),
        model_info: model_info(),
    });
    let error = handler(&handlers, "compact.status")(payload(json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "assembly failed");
}

/// One scripted probe: a tool whose execution calls a registered host handler with `data` (the
/// kernel-cell shape — host requests fire inside a tool call while the turn streams) and records
/// the response.
struct Probe {
    tool: Arc<dyn pa_agent::types::AgentTool>,
    slot: Arc<std::sync::Mutex<Option<Value>>>,
}

impl Probe {
    async fn result(&self) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(response) = self.slot.lock().unwrap().take() {
                return response;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "probe handler result never appeared"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

fn probe_tool(
    requests: &Arc<TurnBoundaryRequests>,
    name: &str,
    request_type: &str,
    data: Value,
) -> Probe {
    let handler = {
        let mut handlers = HostRequestHandlers::default();
        requests.register_model_info_handler(&mut handlers, model_info());
        requests.register_compact_handlers(&mut handlers, 1);
        handlers.get(request_type).expect("registered").clone()
    };
    let slot: Arc<std::sync::Mutex<Option<Value>>> = Arc::new(std::sync::Mutex::new(None));
    let slot_in_tool = Arc::clone(&slot);
    let definition = ToolDefinition {
        name: name.to_string(),
        label: "Probe".to_string(),
        description: "Calls a host handler".to_string(),
        prompt_snippet: String::new(),
        parameters: json!({ "type": "object", "properties": {} }),
        execution_mode: None,
        prepare_arguments: None,
        execute: Arc::new(move |_id, _params, _signal, _on_update| {
            let handler = handler.clone();
            let slot = slot_in_tool.clone();
            let data = data.clone();
            Box::pin(async move {
                let response = match handler(payload(data)).await {
                    Ok(response) => response,
                    Err(error) => json!({ "__handler_error__": format!("{error:#}") }),
                };
                *slot.lock().unwrap() = Some(response);
                Ok(crate::tools::tool_definition::ToolExecutionResult::text(
                    "probed",
                ))
            })
        }),
    };
    Probe {
        tool: bridge_tool(definition),
        slot,
    }
}
