use super::select_model;
use crate::mode::RuntimeConfig;
use pa_core::auth::{AuthStorage, AuthStorageData, NoOAuth};
use pa_core::models::ModelRegistry;
use pa_core::session::SessionContext;
use pa_types::ai::{UserContent, UserMessage};
use pa_types::session::AgentMessage;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, Notify};

fn fixture(settings: &serde_json::Value) -> (tempfile::TempDir, RuntimeConfig, ModelRegistry) {
    let dir = tempfile::tempdir().unwrap();
    let config = RuntimeConfig {
        cwd: dir.path().join("project"),
        agent_dir: dir.path().join("agent"),
        ..Default::default()
    };
    std::fs::create_dir_all(&config.cwd).unwrap();
    std::fs::create_dir_all(&config.agent_dir).unwrap();
    std::fs::write(config.agent_dir.join("settings.json"), settings.to_string()).unwrap();
    let path = config.agent_dir.join("models.json");
    std::fs::write(&path, json!({"providers": {
        "my-gateway": {"baseUrl": "http://127.0.0.1:9/v1", "apiKey": "synthetic-only",
            "api": "openai-completions", "compat": {"thinkingFormat":"zai", "zaiToolStream":true}, "models": [{"id": "my-group/my-model"}, {"id": "other"}]},
        "other-gateway": {"baseUrl": "http://127.0.0.1:9/v1", "apiKey": "synthetic-only",
            "api": "openai-completions", "models": [{"id": "other"}]}
    }}).to_string()).unwrap();
    let auth = AuthStorage::in_memory_without_env(&AuthStorageData::default(), Arc::new(NoOAuth));
    let registry = ModelRegistry::create(auth, path);
    (dir, config, registry)
}

#[tokio::test]
async fn print_model_uses_saved_gateway_and_full_model_metadata() {
    for id in ["my-group/my-model", "my-gateway/my-group/my-model"] {
        let (_dir, config, mut registry) = fixture(&json!({
            "defaultProvider":"my-gateway", "defaultModel":id
        }));
        let expected = registry
            .get_all()
            .iter()
            .find(|m| m.provider == "my-gateway" && m.id == "my-group/my-model")
            .unwrap()
            .clone();
        assert_eq!(
            select_model(&mut registry, &config, None).await.unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn print_model_explicit_and_partial_flags_override_defaults() {
    for (provider, model, expected) in [
        (
            Some("other-gateway"),
            Some("other"),
            ("other-gateway", "other"),
        ),
        (
            None,
            Some("other-gateway/other"),
            ("other-gateway", "other"),
        ),
        (
            Some("my-gateway"),
            None,
            ("my-gateway", "my-group/my-model"),
        ),
        (Some("other-gateway"), None, ("other-gateway", "other")),
    ] {
        let (_dir, mut config, mut registry) =
            fixture(&json!({"defaultProvider":"my-gateway", "defaultModel":"my-group/my-model"}));
        config.provider = provider.map(str::to_string);
        config.model = model.map(str::to_string);
        let selected = select_model(&mut registry, &config, None).await.unwrap();
        assert_eq!((selected.provider.as_str(), selected.id.as_str()), expected);
    }
}

#[tokio::test]
async fn print_model_invalid_saved_or_explicit_selection_fails_locally() {
    for settings in [
        json!({"defaultProvider":"missing", "defaultModel":"missing"}),
        json!({"defaultProvider":"my-gateway", "defaultModel":"missing"}),
    ] {
        let (_dir, config, mut registry) = fixture(&settings);
        assert!(select_model(&mut registry, &config, None).await.is_err());
    }
    let (_dir, mut config, mut registry) = fixture(&json!({}));
    config.provider = Some("missing".into());
    assert!(select_model(&mut registry, &config, None).await.is_err());
}

#[tokio::test]
async fn print_model_without_configured_auth_does_not_select_a_bundled_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let auth = AuthStorage::in_memory_without_env(&AuthStorageData::default(), Arc::new(NoOAuth));
    let mut registry = ModelRegistry::create(auth, dir.path().join("models.json"));
    let config = RuntimeConfig {
        cwd: dir.path().into(),
        agent_dir: dir.path().into(),
        ..Default::default()
    };
    assert!(select_model(&mut registry, &config, None).await.is_err());
}

#[tokio::test]
async fn print_model_only_flag_preserves_catalog_resolution_without_saved_provider() {
    let (_dir, mut config, mut registry) =
        fixture(&json!({"defaultProvider":"my-gateway", "defaultModel":"my-group/my-model"}));
    config.model = Some("other".into());
    let available = registry
        .get_available()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let expected = pa_core::models::resolve_cli_model(None, "other", &available)
        .model
        .unwrap();
    assert_eq!(
        select_model(&mut registry, &config, None).await.unwrap(),
        expected
    );
}

#[tokio::test]
async fn print_model_saved_private_id_cannot_reuse_another_private_route() {
    let (_dir, config, _) = fixture(&json!({
        "defaultProvider":"prime-inference", "defaultModel":"internal/not-authorized"
    }));
    let models_path = config.agent_dir.join("models.json");
    std::fs::write(&models_path, json!({"providers": {"prime-inference": {
        "baseUrl":"http://127.0.0.1:9/v1", "api":"openai-completions", "apiKey":"synthetic-only",
        "models":[{"id":"internal/authorized-fixture"}]
    }}}).to_string()).unwrap();
    let auth = AuthStorage::in_memory_without_env(&AuthStorageData::default(), Arc::new(NoOAuth));
    let mut registry = ModelRegistry::create(auth, models_path);
    assert!(registry
        .get_available()
        .iter()
        .any(|m| m.id == "internal/authorized-fixture"));
    assert!(select_model(&mut registry, &config, None).await.is_err());
}

#[tokio::test]
async fn print_model_unauthenticated_default_does_not_switch_to_another_gateway() {
    let (_dir, config, mut registry) = fixture(&json!({}));
    let unauthenticated_model = registry
        .get_all()
        .iter()
        .find(|model| model.provider == "anthropic")
        .unwrap()
        .clone();
    std::fs::write(
        config.agent_dir.join("settings.json"),
        json!({
            "defaultProvider": unauthenticated_model.provider,
            "defaultModel": unauthenticated_model.id,
        })
        .to_string(),
    )
    .unwrap();
    assert!(registry
        .get_available()
        .iter()
        .any(|m| m.provider == "other-gateway"));
    assert!(select_model(&mut registry, &config, None).await.is_err());
}

struct ExplicitCatalogServer {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    observed: mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<()>,
}

impl ExplicitCatalogServer {
    async fn start(payload: serde_json::Value, gate: Option<Arc<Notify>>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let (events, observed) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut workers = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut socket, _) = accepted.unwrap();
                        let seen = Arc::clone(&seen);
                        let events = events.clone();
                        let payload = payload.clone();
                        let gate = gate.clone();
                        workers.spawn(async move {
                            let mut bytes = Vec::new();
                            let mut buffer = [0u8; 1024];
                            loop {
                                let read = socket.read(&mut buffer).await.unwrap();
                                if read == 0 { return; }
                                bytes.extend_from_slice(&buffer[..read]);
                                if bytes.windows(4).any(|part| part == b"\r\n\r\n") { break; }
                            }
                            let request = String::from_utf8(bytes).unwrap();
                            let path = request.split_whitespace().nth(1).unwrap().to_string();
                            seen.lock().unwrap().push(path.clone());
                            events.send(path.clone()).unwrap();
                            let codex = path == "/codex/models?client_version=99.999.0";
                            if codex {
                                if let Some(gate) = gate { gate.notified().await; }
                            }
                            let (status, body) = if codex {
                                (200, payload.to_string())
                            } else {
                                (500, json!({"unexpected":path}).to_string())
                            };
                            let response = format!("HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                            let _ = socket.write_all(response.as_bytes()).await;
                            let _ = socket.shutdown().await;
                        });
                    }
                    _ = workers.join_next(), if !workers.is_empty() => {}
                }
            }
        });
        Self {
            base,
            requests,
            observed,
            task,
        }
    }

    fn codex_requests(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.starts_with("/codex/models?"))
            .count()
    }
}

impl Drop for ExplicitCatalogServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn explicit_codex_fixture(
    gate: Option<Arc<Notify>>,
) -> (
    tempfile::TempDir,
    RuntimeConfig,
    ModelRegistry,
    ExplicitCatalogServer,
) {
    let payload = json!({"models":[{
        "slug":"gpt-6.2-sol",
        "display_name":"GPT-6.2-Sol",
        "context_window":500_000,
        "input_modalities":["text","image"],
        "supported_reasoning_levels":[{"effort":"low"},{"effort":"max"}],
        "visibility":"list"
    }]});
    let server = ExplicitCatalogServer::start(payload, gate).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("models.json");
    let urls: HashMap<_, _> = ["openrouter", "openai", "anthropic", "google", "default"]
        .into_iter()
        .map(|source| (source.to_string(), format!("{}/{}", server.base, source)))
        .collect();
    let catalog = pa_models::ModelCatalog::with_discovery_urls(
        Some(dir.path().join("models")),
        Some(dir.path().join("no-bundled-assets")),
        &format!("{}/curated", server.base),
        &format!("{}/prime/api/v1", server.base),
        &urls,
        &server.base,
    );
    pa_core::models::install_catalog(&path, Arc::new(catalog));
    std::fs::write(
        &path,
        json!({"providers":{"openai-codex":{"baseUrl":server.base}}}).to_string(),
    )
    .unwrap();
    let auth = AuthStorage::in_memory_without_env(
        &AuthStorageData(
            json!({"openai-codex":{"type":"api_key","key":"fixture-codex-key"}})
                .as_object()
                .unwrap()
                .clone(),
        ),
        Arc::new(NoOAuth),
    );
    let registry = ModelRegistry::create(auth, &path);
    let config = RuntimeConfig {
        cwd: dir.path().join("project"),
        agent_dir: dir.path().into(),
        ..Default::default()
    };
    (dir, config, registry, server)
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn print_model_bare_miss_refreshes_once_and_uses_discovered_metadata() {
    let (_dir, mut config, mut registry, server) = explicit_codex_fixture(None).await;
    config.model = Some("gpt-6.2-sol".into());
    let selected = select_model(&mut registry, &config, None).await.unwrap();
    assert_eq!(selected.provider, "openai-codex");
    assert_eq!(selected.context_window, 500_000);
    assert!((selected.cost.input.as_f64() - 1.25).abs() < 1e-9);
    assert!((selected.cost.output.as_f64() - 10.0).abs() < 1e-9);
    assert_eq!(server.codex_requests(), 1);
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn print_model_explicit_hit_does_not_refresh() {
    let (_dir, mut config, mut registry, server) = explicit_codex_fixture(None).await;
    registry
        .refresh_catalog_sources(Some(&["openai-codex".into()]))
        .await;
    assert_eq!(server.codex_requests(), 1);
    config.model = Some("gpt-6.2-sol".into());
    assert_eq!(
        select_model(&mut registry, &config, None).await.unwrap().id,
        "gpt-6.2-sol"
    );
    assert_eq!(server.codex_requests(), 1);
}

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn print_model_unknown_id_after_one_refresh_keeps_the_resolver_error() {
    let (_dir, mut config, mut registry, server) = explicit_codex_fixture(None).await;
    config.model = Some("gpt-9-bogus".into());
    let error = select_model(&mut registry, &config, None)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Model \"gpt-9-bogus\" not found. Use \"wv model list\" to see available models."
    );
    assert_eq!(server.codex_requests(), 1);
}

#[tokio::test(start_paused = true)]
#[pa_test_scratch::pa_test]
async fn print_model_miss_readiness_wait_is_bounded() {
    let gate = Arc::new(Notify::new());
    let (_dir, mut config, mut registry, mut server) =
        explicit_codex_fixture(Some(Arc::clone(&gate))).await;
    config.model = Some("gpt-9-bogus".into());
    let mut selection = Box::pin(select_model(&mut registry, &config, None));
    loop {
        tokio::select! {
            result = &mut selection => panic!("selection returned before discovery started: {result:?}"),
            path = server.observed.recv() => {
                if path.as_deref() == Some("/codex/models?client_version=99.999.0") {
                    break;
                }
                assert!(path.is_some(), "fixture listener stopped");
            }
        }
    }
    tokio::time::advance(Duration::from_millis(
        pa_core::models::SESSION_MODEL_RESTORE_READINESS_TIMEOUT_MS,
    ))
    .await;
    let error = tokio::time::timeout(Duration::from_secs(1), &mut selection)
        .await
        .expect("the caller deadline expires while discovery is held")
        .unwrap_err();
    assert_eq!(
        error,
        "Model \"gpt-9-bogus\" not found. Use \"wv model list\" to see available models."
    );
    drop(selection);
    gate.notify_one();
}

/// One open session's active context: a message plus, when given, the
/// session's saved model.
fn session_context(model: Option<(&str, &str)>) -> SessionContext {
    SessionContext {
        messages: vec![AgentMessage::User(UserMessage {
            content: UserContent::Text("resume me".into()),
            timestamp: 0,
            rest: pa_types::JsonMap::new(),
        })],
        thinking_level: "off".into(),
        service_tier: None,
        archive: None,
        model: model.map(|(provider, id)| (provider.to_string(), id.to_string())),
        usage_drift: pa_core::session::UsageDrift::default(),
    }
}

#[tokio::test]
async fn print_model_resumes_the_session_model_over_a_stale_saved_default() {
    let (_dir, config, mut registry) = fixture(&json!({
        "defaultProvider": "my-gateway", "defaultModel": "missing"
    }));
    let context = session_context(Some(("my-gateway", "my-group/my-model")));
    let expected = registry
        .get_all()
        .iter()
        .find(|model| model.provider == "my-gateway" && model.id == "my-group/my-model")
        .cloned()
        .unwrap();
    assert_eq!(
        select_model(&mut registry, &config, Some(&context))
            .await
            .unwrap(),
        expected
    );
}

#[tokio::test]
async fn print_model_explicit_flag_wins_over_the_session_model() {
    let (_dir, mut config, mut registry) = fixture(&json!({
        "defaultProvider": "my-gateway", "defaultModel": "my-group/my-model"
    }));
    config.model = Some("other-gateway/other".into());
    let context = session_context(Some(("my-gateway", "other")));
    let selected = select_model(&mut registry, &config, Some(&context))
        .await
        .unwrap();
    assert_eq!(
        (selected.provider.as_str(), selected.id.as_str()),
        ("other-gateway", "other")
    );
}

#[tokio::test]
async fn print_model_provider_only_settings_default_does_not_scope() {
    let (_dir, config, mut registry) = fixture(&json!({"defaultProvider": "other-gateway"}));
    let selected = select_model(&mut registry, &config, None).await.unwrap();
    assert_eq!(
        (selected.provider.as_str(), selected.id.as_str()),
        ("my-gateway", "my-group/my-model")
    );
}
