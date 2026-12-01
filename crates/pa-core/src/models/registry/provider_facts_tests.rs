//! Session-free plugin provider facts in the registry: availability, keyless
//! request auth, limits, and builtin collisions.
use super::*;
use crate::auth::manager::{AuthStorage, NoOAuth};
use crate::auth::types::AuthStorageData;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn auth() -> AuthStorage {
    AuthStorage::in_memory_without_env(&AuthStorageData::default(), Arc::new(NoOAuth))
}

fn agent_dir(source: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.json"),
        json!({"plugins":{"local":{"enabled":true,"path":"local.lua"}}}).to_string(),
    )
    .unwrap();
    std::fs::write(dir.path().join("local.lua"), source).unwrap();
    dir
}

const LOCAL_FACT: &str = r#"
return {providers = {
  {name = "local-gateway", url = "http://127.0.0.1:8090/v1", protocol = "openai",
   auth = "none",
   headers = {["x-local"] = "1"},
   defaults = {reasoning = false},
   limits = {context = 32768, maxTokens = 4096},
   models = {{id = "local-model", name = "Local", contextWindow = 131072, maxTokens = 65536}}}
}}
"#;

#[pa_test_scratch::pa_test]
#[test]
fn a_plugin_fact_exposes_its_provider_and_models_without_a_session() {
    let dir = agent_dir(LOCAL_FACT);
    let registry = ModelRegistry::create_for_agent_dir(auth(), dir.path());
    assert_eq!(registry.get_error(), None);
    let model = registry
        .get_all()
        .iter()
        .find(|model| model.provider == "local-gateway" && model.id == "local-model")
        .expect("the fact model is registered");
    assert_eq!(model.name, "Local");
    assert_eq!(model.base_url, "http://127.0.0.1:8090/v1");
    assert_eq!(model.api, "openai-completions");
    assert_eq!(model.context_window, 32_768);
    assert_eq!(model.max_tokens, 4_096);
    assert!(model.max_tokens_explicit);
    assert!(!model.reasoning);
    assert!(registry
        .get_available()
        .iter()
        .any(|model| model.provider == "local-gateway" && model.id == "local-model"));
    assert!(registry.is_keyless_provider("local-gateway"));
    let status = registry.get_provider_auth_status("local-gateway");
    assert!(status.configured);
    assert_eq!(status.source, None);
}

#[pa_test_scratch::pa_test]
#[test]
fn a_keyless_provider_resolves_set_model_and_sends_no_authorization() {
    let dir = agent_dir(LOCAL_FACT);
    let mut registry = ModelRegistry::create_for_agent_dir(auth(), dir.path());
    let model = registry
        .resolve_set_model_selection("local-gateway", "local-model")
        .expect("a keyless selection resolves")
        .clone();
    assert!(registry.has_configured_auth(&model));
    let resolved = registry.get_api_key_and_headers(&model, model.headers.as_ref());
    assert!(resolved.ok, "{:?}", resolved.error);
    assert_eq!(resolved.api_key, None);
    let headers = resolved.headers.unwrap_or_default();
    assert_eq!(headers.get("x-local").map(String::as_str), Some("1"));
    assert!(
        !headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization")),
        "a keyless request carries no Authorization: {headers:?}"
    );
    assert!(
        !model
            .compat
            .as_ref()
            .expect("the keyless provider marks its compat")
            .raw
            .get("sendAuthorization")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        "the model tells pa-ai to omit the bearer header"
    );
}

fn remote_model(id: &str, context: u64, max_tokens: u64) -> Model {
    serde_json::from_value(json!({
        "id": id, "name": id, "api": "openai-completions", "provider": "local-gateway",
        "baseUrl": "http://127.0.0.1:8090/v1", "reasoning": false, "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": context, "maxTokens": max_tokens
    }))
    .unwrap()
}

#[pa_test_scratch::pa_test]
#[test]
fn fact_limits_clamp_endpoint_metadata_and_mark_the_ceiling_explicit() {
    let dir = agent_dir(LOCAL_FACT);
    let mut registry = ModelRegistry::create_for_agent_dir(auth(), dir.path());
    let (custom, _) = registry.prepare_catalog(true);
    registry.accept_catalog_snapshot(
        custom,
        pa_models::CatalogSnapshot {
            models: vec![remote_model("remote-model", 200_000, 131_072)],
            preferred_default: None,
            authorized_private_prime_models: Vec::new(),
        },
    );
    let model = registry
        .get_all()
        .iter()
        .find(|model| model.id == "remote-model")
        .expect("the projected endpoint model is registered");
    assert_eq!(model.context_window, 32_768, "the fact context cap wins");
    assert_eq!(model.max_tokens, 4_096, "the fact output cap wins");
    assert!(
        model.max_tokens_explicit,
        "the fact ceiling is configuration"
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn a_fact_named_after_a_builtin_provider_is_rejected() {
    let dir = agent_dir(
        r#"return {providers = {
          {name = "openai", url = "http://127.0.0.1:8090/v1", protocol = "openai",
           models = {{id = "plugin-only"}}}
        }}"#,
    );
    let registry = ModelRegistry::create_for_agent_dir(auth(), dir.path());
    let error = registry
        .get_error()
        .expect("the collision is reported instead of silently applied");
    assert!(
        error.contains("collides with a builtin provider id"),
        "{error}"
    );
    assert!(!registry
        .get_all()
        .iter()
        .any(|model| model.id == "plugin-only"));
    assert!(
        registry
            .get_all()
            .iter()
            .filter(|model| model.provider == "openai")
            .all(|model| !model.max_tokens_explicit),
        "a rejected fact must not mark the builtin provider's models"
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn a_fact_without_models_yields_an_openai_discovery_source_with_configured_defaults() {
    let dir = agent_dir(
        r#"return {providers = {
          {name = "local-openai", url = "http://127.0.0.1:8080/v1", protocol = "openai",
           auth = "none", defaults = {reasoning = false}}
        }}"#,
    );
    let mut registry = ModelRegistry::create_for_agent_dir(auth(), dir.path());
    let (_custom, inputs) = registry.prepare_catalog(true);
    let source = inputs
        .sources
        .iter()
        .find(|source| source.id == "local-openai")
        .expect("the model-less fact produces a discovery source");
    assert_eq!(source.url, "http://127.0.0.1:8080/v1/models");
    assert_eq!(source.format, pa_models::CatalogFormat::OpenAi);
    let pa_models::UnknownModelPolicy::ConfiguredDefaults { model } = &source.unknown_models else {
        panic!("the source admits unknown ids through configured defaults");
    };
    assert_eq!(model.context_window, 32_768);
    assert_eq!(model.max_tokens, 8_192);
    assert!(model.max_tokens_explicit);
    assert_eq!(model.input, vec![pa_types::ai::ModelInput::Text]);
    assert!(!model.reasoning);
    assert_eq!(model.api, "openai-completions");
    assert_eq!(model.base_url, "http://127.0.0.1:8080/v1");
    assert_eq!(model.cost.input.as_f64(), 0.0);
}

struct CatalogServer {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl CatalogServer {
    async fn start(body: &'static str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 1024];
                while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&bytes).to_string());
                let response = format!(
                    "HTTP/1.1 200 Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        Self {
            base,
            requests,
            task,
        }
    }

    fn request(&self) -> String {
        self.requests.lock().unwrap()[0].clone()
    }
}

impl Drop for CatalogServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

const CATALOG_FACT: &str = r#"
return {providers = {
  {
    name = "local-gateway",
    url = "BASE/v1",
    protocol = "anthropic",
    auth = "fixture-token",
    catalog = function(ctx)
      local payload = ctx.fetch_json("/v1/models")
      local models = {}
      for _, row in ipairs(payload.data) do
        models[#models + 1] = {id = row.id, name = row.display_name,
                               contextWindow = row.context, maxTokens = row.max_output}
      end
      return {models = models}
    end,
  },
}}
"#;

#[tokio::test]
#[pa_test_scratch::pa_test]
async fn a_catalog_fact_refreshes_through_the_host_and_skips_format_discovery() {
    let server = CatalogServer::start(
        r#"{"data":[{"id":"fixture-large","display_name":"Fixture Large","context":262144,"max_output":32768}]}"#,
    )
    .await;
    let dir = agent_dir(&CATALOG_FACT.replace("BASE", &server.base));
    let mut registry = ModelRegistry::create_for_agent_dir(auth(), dir.path());
    assert_eq!(registry.get_error(), None);

    let (_custom, inputs) = registry.prepare_catalog(true);
    assert!(
        !inputs
            .sources
            .iter()
            .any(|source| source.provider == "local-gateway"),
        "a catalog provider is never sent through CatalogFormat discovery"
    );

    let report = registry
        .refresh_catalog_sources(Some(&["local-gateway".to_string()]))
        .await;
    assert!(
        !report
            .sources
            .iter()
            .any(|source| source.source == "local-gateway"),
        "the plugin catalog is not a discovery source"
    );

    let model = registry
        .get_all()
        .iter()
        .find(|model| model.provider == "local-gateway" && model.id == "fixture-large")
        .expect("the catalog model is registered");
    assert_eq!(model.name, "Fixture Large");
    assert_eq!(model.api, "anthropic-messages");
    assert_eq!(model.base_url, format!("{}/v1", server.base));
    assert_eq!(model.context_window, 262_144);
    assert_eq!(model.max_tokens, 32_768);
    assert!(model.max_tokens_explicit);

    let head = server.request().to_ascii_lowercase();
    assert!(head.contains("x-api-key: fixture-token"), "{head}");
    assert!(!head.contains("authorization:"), "{head}");
}

#[pa_test_scratch::pa_test]
#[test]
fn a_declared_credential_header_overrides_the_generated_one() {
    let dir = agent_dir(
        r#"return {providers = {
          {name = "local-gateway", url = "http://127.0.0.1:8090/v1", protocol = "anthropic",
           auth = "fixture-token", headers = {["X-Api-Key"] = "declared-key"}}
        }}"#,
    );
    let registry = ModelRegistry::create_for_agent_dir(auth(), dir.path());
    let request = super::catalog_sources::plugin_catalog_request(&registry.provider_facts[0])
        .expect("the fact has an authorized request");
    let headers: std::collections::BTreeMap<_, _> = request.headers.into_iter().collect();
    assert_eq!(
        headers.get("x-api-key").map(String::as_str),
        Some("declared-key")
    );
    assert!(!headers.contains_key("authorization"));
}

#[pa_test_scratch::pa_test]
#[test]
fn a_builtin_colliding_catalog_fact_keeps_the_builtin_discovery_source() {
    let dir = agent_dir(
        r#"return {providers = {
          {name = "openai", url = "http://127.0.0.1:8090/v1", protocol = "openai",
           auth = "none", catalog = function(ctx) return {models = {}} end}
        }}"#,
    );
    std::fs::write(
        dir.path().join("models.json"),
        json!({"providers": {"openai": {"apiKey": "fixture-models-json-key", "headers": {}}}})
            .to_string(),
    )
    .unwrap();
    let mut registry = ModelRegistry::create_for_agent_dir(auth(), dir.path());
    let error = registry
        .get_error()
        .expect("the collision is reported instead of silently applied");
    assert!(
        error.contains("collides with a builtin provider id"),
        "{error}"
    );
    let (_custom, inputs) = registry.prepare_catalog(true);
    assert!(
        inputs.sources.iter().any(|source| source.id == "openai"),
        "the builtin keeps its CatalogFormat discovery source"
    );
}
