//! Plugin provider catalogs: a plugin maps provider data; the host owns the
//! request, cache, freshness, last-good, validation, and persistence.

use std::{
    collections::HashMap,
    fmt::Write as _,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use mlua::{HookTriggers, LuaSerdeExt, Table, Value as LuaValue, VmState};
use pa_models::{
    cache::{CatalogCache, CatalogFetchPayload, CatalogRefreshReport, RefreshOptions},
    fetch::{CatalogFetcher, FetchError, FetchOutcome},
    offline::is_catalog_offline,
    RefreshPolicy,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::models::custom::ModelDefinition;

use super::{
    manifest::ProviderFact,
    runtime::{self, EvaluatedChunk},
    PluginError, PluginSource,
};

/// One HTTP request the registry authorizes for a plugin catalog callback. The
/// host resolves the base URL, credentials, and headers before the plugin runs,
/// so a callback cannot widen the provider's origin or invent its own secrets.
#[derive(Clone, Debug)]
pub(crate) struct CatalogRequest {
    pub base_url: String,
    pub headers: Vec<(String, String)>,
}

/// The cache-scope half of a catalog request: the base URL and the declared
/// header material with credentials left as references. The host builds it
/// without running a `!command` credential, so a local-only load and a network
/// refresh compute the same digest.
#[derive(Clone, Debug)]
pub(crate) struct CatalogScope {
    pub base_url: String,
    pub headers: Vec<(String, String)>,
}

/// A callback runs inside a refresh. Every fetch is capped at five seconds and a
/// mapping needs only a few of them, so the deadline is a backstop for a mapping
/// that stops yielding rather than a work budget. Fifteen seconds bounds one
/// plugin to three request budgets and keeps it from holding the refresh gate,
/// and the five-second session-restore readiness wait, for a minute.
const CATALOG_CALLBACK_TIMEOUT: Duration = Duration::from_secs(15);

type ModelCache = Arc<CatalogCache<Vec<ModelDefinition>>>;

fn hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Both names may contain hyphens, so the file name digests the pair instead of
/// joining it with an ambiguous separator.
fn cache_file(plugin: &str, provider: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(plugin.as_bytes());
    digest.update([0]);
    digest.update(provider.as_bytes());
    format!("plugin-provider-{}.v1.json", hex(&digest.finalize()))
}

/// One last-good cache per declaring plugin and provider.
pub(crate) struct PluginCatalog {
    dir: Option<PathBuf>,
    caches: Mutex<HashMap<(String, String), ModelCache>>,
}

impl PluginCatalog {
    #[must_use]
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            caches: Mutex::new(HashMap::new()),
        }
    }

    /// The validated last-good catalog for one provider fact, if any.
    pub(crate) fn models(
        &self,
        fact: &ProviderFact,
        scope: &CatalogScope,
    ) -> Option<Vec<ModelDefinition>> {
        self.cache(fact)?.get(&cache_scope(fact, scope))
    }

    /// Refresh one provider fact through the host cache. A failed attempt keeps
    /// the last good catalog; it never removes models the host already served.
    pub(crate) async fn refresh(
        &self,
        fact: &ProviderFact,
        policy: RefreshPolicy,
        request: &CatalogRequest,
        scope: &CatalogScope,
    ) -> Option<CatalogRefreshReport<Vec<ModelDefinition>>> {
        let cache = self.cache(fact)?;
        let fetch_fact = fact.clone();
        let fetch_request = request.clone();
        let fetch: CatalogFetchPayload = Arc::new(move || {
            let fact = fetch_fact.clone();
            let request = fetch_request.clone();
            Box::pin(async move {
                run_catalog(&fact, &request)
                    .await
                    .map_err(|message| FetchError::Transport { message })
            })
        });
        Some(
            cache
                .refresh_report(
                    &cache_scope(fact, scope),
                    RefreshOptions {
                        force: policy == RefreshPolicy::Force,
                        fetch_payload: Some(fetch),
                        ..Default::default()
                    },
                )
                .await,
        )
    }

    fn cache(&self, fact: &ProviderFact) -> Option<ModelCache> {
        let callback = fact.catalog.as_ref()?;
        let mut caches = self.caches.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (callback.plugin.clone(), fact.name.clone());
        let (plugin, provider) = (&callback.plugin, &fact.name);
        Some(Arc::clone(caches.entry(key).or_insert_with(|| {
            Arc::new(CatalogCache::new(
                &format!("plugin:{plugin}:{provider}"),
                self.dir
                    .as_ref()
                    .map(|dir| dir.join(cache_file(plugin, provider))),
                Arc::new(CatalogFetcher::new()),
                Arc::new(parse_models),
            ))
        })))
    }
}

/// A snapshot belongs to one declaration, one plugin config, and one request
/// scope. The callback source and every declared field participate, so editing
/// any of them starts fresh.
fn cache_scope(fact: &ProviderFact, scope: &CatalogScope) -> String {
    let mut digest = Sha256::new();
    if let Some(callback) = &fact.catalog {
        digest.update(callback.source.as_bytes());
        digest.update(serde_json::to_vec(&callback.config).unwrap_or_default());
    }
    let identity = (
        &fact.plugin,
        &fact.name,
        &fact.url,
        &fact.protocol,
        &fact.auth,
        &fact.headers,
        &fact.defaults,
        &fact.limits,
    );
    digest.update(serde_json::to_vec(&identity).unwrap_or_default());
    digest.update(serde_json::to_vec(&(&scope.base_url, &scope.headers)).unwrap_or_default());
    hex(&digest.finalize())
}

/// Lua has one table type: an empty table serializes as `{}`. Both list members
/// treat that as "none", which is the only meaning an empty table can carry.
fn list(value: &Value) -> Option<Vec<Value>> {
    match value {
        Value::Array(items) => Some(items.clone()),
        Value::Object(fields) if fields.is_empty() => Some(Vec::new()),
        _ => None,
    }
}

/// `{ models = {...}, mcpServers? }`. The host consumes the models; an
/// `mcpServers` list is preserved in the validated payload for a later consumer.
/// A provider that currently serves no models answers with an empty list, which
/// is a successful refresh, not a failure.
fn parse_models(payload: &Value, _scope: &str) -> Result<Vec<ModelDefinition>, String> {
    let Value::Object(fields) = payload else {
        return Err("Plugin catalog must return a table".into());
    };
    if fields
        .get("mcpServers")
        .is_some_and(|servers| list(servers).is_none())
    {
        return Err("Plugin catalog mcpServers must be a list".into());
    }
    let models = fields
        .get("models")
        .and_then(list)
        .ok_or("Plugin catalog must return a models list")?;
    let definitions: Vec<ModelDefinition> = serde_json::from_value(Value::Array(models))
        .map_err(|error| format!("Invalid plugin model definition: {error}"))?;
    if definitions.iter().any(|model| !valid_id(&model.id)) {
        return Err("Plugin catalog returned an invalid model identity".into());
    }
    Ok(definitions)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.encode_utf16().count() <= 1024 && !id.chars().any(char::is_control)
}

async fn run_catalog(fact: &ProviderFact, request: &CatalogRequest) -> Result<Value, String> {
    let callback = fact.catalog.as_ref().ok_or("not a catalog provider")?;
    let source = PluginSource {
        name: callback.plugin.clone(),
        source: callback.source.to_string(),
        config: callback.config.clone(),
    };
    let EvaluatedChunk { lua, declaration } =
        runtime::evaluate(&source).map_err(|error: PluginError| error.to_string())?;
    let providers = declaration
        .get::<Table>("providers")
        .map_err(|error| error.to_string())?;
    let mut function = None;
    for entry in runtime::dense_array(&providers, "providers").map_err(|error| error.to_string())? {
        let name: String = entry.get("name").map_err(|error| error.to_string())?;
        if name == callback.provider {
            function = entry
                .get::<Option<mlua::Function>>("catalog")
                .map_err(|error| error.to_string())?;
            break;
        }
    }
    let function = function.ok_or("the provider catalog callback is not callable")?;
    // The initialization hook bounds the declaration pass; the callback is not
    // declarative, so it gets the cooperative yield hook and its own deadline.
    lua.remove_hook();
    let deadline = Instant::now() + CATALOG_CALLBACK_TIMEOUT;
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_, _| {
            if Instant::now() >= deadline {
                return Err(mlua::Error::RuntimeError(
                    "plugin catalog callback timed out".into(),
                ));
            }
            Ok(VmState::Yield)
        },
    )
    .map_err(|error| error.to_string())?;

    let ctx = lua.create_table().map_err(|error| error.to_string())?;
    ctx.set("base_url", request.base_url.clone())
        .map_err(|error| error.to_string())?;
    ctx.set("allow_network", !is_catalog_offline())
        .map_err(|error| error.to_string())?;
    let signal = lua.create_table().map_err(|error| error.to_string())?;
    signal
        .set("cancelled", false)
        .map_err(|error| error.to_string())?;
    ctx.set("signal", signal)
        .map_err(|error| error.to_string())?;

    let fetch_base = request.base_url.clone();
    let fetch_headers = request.headers.clone();
    let fetch_json = lua
        .create_async_function(move |lua, (path, options): (String, Option<Table>)| {
            let base = fetch_base.clone();
            let headers = fetch_headers.clone();
            async move {
                if is_catalog_offline() {
                    return Err(mlua::Error::RuntimeError(
                        "network access is disabled".into(),
                    ));
                }
                request_method(options)?;
                let url = endpoint(&base, &path).map_err(mlua::Error::RuntimeError)?;
                let value = match CatalogFetcher::new()
                    .fetch_with(&url, None, &headers)
                    .await
                    .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?
                {
                    FetchOutcome::Fresh { body, .. } => serde_json::from_slice::<Value>(&body)
                        .map_err(|_| mlua::Error::RuntimeError("Invalid JSON response".into()))?,
                    FetchOutcome::NotModified => {
                        return Err(mlua::Error::RuntimeError(
                            "Unexpected empty catalog response".into(),
                        ))
                    }
                };
                lua.to_value(&value)
            }
        })
        .map_err(|error| error.to_string())?;
    ctx.set("fetch_json", fetch_json)
        .map_err(|error| error.to_string())?;

    let output: LuaValue = function
        .call_async(ctx)
        .await
        .map_err(|error| error.to_string())?;
    lua.from_value(output).map_err(|error| error.to_string())
}

/// `fetch_json` options exist so a mapping can say GET explicitly; no other
/// member, method, or body is part of the contract.
fn request_method(options: Option<Table>) -> Result<(), mlua::Error> {
    let Some(options) = options else {
        return Ok(());
    };
    for pair in options.pairs::<String, LuaValue>() {
        let (key, value) = pair.map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
        match key.as_str() {
            "method" => {
                let method = value
                    .as_string()
                    .and_then(|method| method.to_str().ok())
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError("fetch_json method must be a string".into())
                    })?;
                if !method.eq_ignore_ascii_case("GET") {
                    return Err(mlua::Error::RuntimeError(
                        "fetch_json supports GET only".into(),
                    ));
                }
            }
            other => {
                return Err(mlua::Error::RuntimeError(format!(
                    "fetch_json has no option {other}"
                )))
            }
        }
    }
    Ok(())
}

/// Resolve a callback path against the provider base and refuse anything that
/// leaves its origin. A relative path appends to the base path (`/v1` plus
/// `models` is `/v1/models`); a leading `/` resets to the origin root.
fn endpoint(base: &str, path: &str) -> Result<String, String> {
    let base = reqwest::Url::parse(base).map_err(|_| "Invalid provider base URL".to_string())?;
    if !matches!(base.scheme(), "http" | "https")
        || !base.username().is_empty()
        || base.password().is_some()
        || base.fragment().is_some()
    {
        return Err("Provider base URL is not an authorized http(s) origin".into());
    }
    let url = if path.starts_with("http://") || path.starts_with("https://") {
        reqwest::Url::parse(path).map_err(|_| "Invalid catalog endpoint".to_string())?
    } else if path.starts_with('/') {
        base.join(path)
            .map_err(|_| "Invalid catalog endpoint".to_string())?
    } else {
        let mut directory = base.clone();
        directory.set_path(&format!("{}/", base.path().trim_end_matches('/')));
        directory
            .join(path)
            .map_err(|_| "Invalid catalog endpoint".to_string())?
    };
    if url.origin() != base.origin() {
        return Err("Plugin catalog fetch must stay on the provider origin".into());
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err("Plugin catalog fetch cannot carry credentials or a fragment".into());
    }
    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use pa_models::cache::CatalogRefreshOutcome;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::plugins::ManifestCatalog;
    use crate::settings::PluginEntry;

    const MODELS: &str = r#"{"data":[{"id":"fixture-large","display_name":"Fixture Large","limits":{"context":262144,"output":32768},"capabilities":{"reasoning":true},"modalities":["text","image"],"cost":{"input":0.5,"output":1.5}}]}"#;

    /// A provider chunk whose mapping reads one nested payload shape. The host
    /// gives it a base URL and a fetch, never a model-list contract.
    const SOURCE: &str = r#"
return {providers = {
  {
    name = "local-gateway",
    url = "BASE/v1",
    protocol = "PROTOCOL",
    auth = AUTH,
    headers = HEADERS,
    catalog = function(ctx)
      assert(ctx.base_url == "BASE/v1", "base_url")
      assert(ctx.signal.cancelled == false, "signal")
      local payload = ctx.fetch_json("/v1/models", {method = "GET"})
      local models = {}
      for _, row in ipairs(payload.data) do
        models[#models + 1] = {
          id = row.id,
          name = row.display_name,
          contextWindow = row.limits.context,
          maxTokens = row.limits.output,
          reasoning = row.capabilities.reasoning,
          input = row.modalities,
          cost = row.cost,
        }
      end
      return {models = models, mcpServers = {"fixture"}}
    end,
  },
}}
"#;

    struct Server {
        base: String,
        requests: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Server {
        async fn start(replies: Vec<(u16, &'static str)>) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&requests);
            let task = tokio::spawn(async move {
                for (status, body) in replies {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    let mut bytes = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                        let Ok(read) = socket.read(&mut buffer).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..read]);
                    }
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&bytes).to_string());
                    let response = format!(
                        "HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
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

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn source(server: &Server, protocol: &str, auth: &str, headers: &str) -> String {
        source_text(&server.base, protocol, auth, headers)
    }

    fn source_text(base: &str, protocol: &str, auth: &str, headers: &str) -> String {
        SOURCE
            .replace("BASE", base)
            .replace("PROTOCOL", protocol)
            .replace("AUTH", auth)
            .replace("HEADERS", headers)
    }

    fn load(agent: &Path, source: &str) -> ProviderFact {
        load_with_config(agent, source, json!({}))
    }

    fn load_with_config(agent: &Path, source: &str, config: serde_json::Value) -> ProviderFact {
        std::fs::create_dir_all(agent.join("plugins")).unwrap();
        std::fs::write(agent.join("plugins/local.lua"), source).unwrap();
        let plugins = BTreeMap::from([(
            "local".to_owned(),
            PluginEntry {
                enabled: Some(true),
                path: Some(PathBuf::from("plugins/local.lua")),
                config,
            },
        )]);
        let manifest = ManifestCatalog::load(agent, Some(&plugins)).unwrap();
        manifest.providers[0].clone()
    }

    fn request_scope(fact: &ProviderFact) -> CatalogScope {
        CatalogScope {
            base_url: fact.url.clone().unwrap_or_default(),
            headers: Vec::new(),
        }
    }

    fn request(fact: &ProviderFact, headers: Vec<(&str, String)>) -> CatalogRequest {
        CatalogRequest {
            base_url: fact.url.clone().unwrap(),
            headers: headers
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        }
    }

    fn agent(dir: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        let agent = dir.path().join("agent");
        let models = agent.join("models");
        (agent, models)
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_catalog_callback_maps_provider_data_into_host_owned_models() {
        let dir = tempfile::tempdir().unwrap();
        let (agent_dir, models_dir) = agent(&dir);
        let server = Server::start(vec![(200, MODELS)]).await;
        let fact = load(
            &agent_dir,
            &source(
                &server,
                "openai",
                "\"fixture-token\"",
                r#"{["x-local"] = "1"}"#,
            ),
        );
        let catalog = PluginCatalog::new(Some(models_dir));
        let request = request(
            &fact,
            vec![
                ("x-local", "1".to_owned()),
                ("authorization", "Bearer fixture-token".to_owned()),
            ],
        );
        let report = catalog
            .refresh(&fact, RefreshPolicy::Force, &request, &request_scope(&fact))
            .await
            .expect("plugin catalog refresh");
        assert_eq!(report.outcome, CatalogRefreshOutcome::Updated);

        let models = catalog
            .models(&fact, &request_scope(&fact))
            .expect("cached catalog");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "fixture-large");
        assert_eq!(models[0].name.as_deref(), Some("Fixture Large"));
        assert_eq!(models[0].context_window, Some(262_144));
        assert_eq!(models[0].max_tokens, Some(32_768));
        assert_eq!(models[0].reasoning, Some(true));
        assert_eq!(
            models[0].input,
            Some(vec!["text".to_owned(), "image".to_owned()])
        );
        assert_eq!(
            models[0].cost.as_ref().and_then(|cost| cost.input),
            Some(0.5)
        );

        let head = server.request();
        assert!(head.starts_with("GET /v1/models HTTP/1.1"), "{head}");
        let head = head.to_ascii_lowercase();
        assert!(head.contains("x-local: 1"), "{head}");
        assert!(
            head.contains("authorization: bearer fixture-token"),
            "{head}"
        );

        // A later process reads the same validated snapshot without a request.
        let reopened = PluginCatalog::new(Some(agent_dir.join("models")));
        assert_eq!(
            reopened
                .models(&fact, &request_scope(&fact))
                .map(|models| models.len()),
            Some(1)
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_failed_refresh_keeps_the_last_good_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let (agent_dir, models_dir) = agent(&dir);
        let server = Server::start(vec![
            (200, MODELS),
            (503, r#"{"error":"unavailable"}"#),
            (
                200,
                r#"{"data":[{"id":"bad\u0007id","display_name":"Bad","limits":{"context":1,"output":1},"capabilities":{"reasoning":false},"modalities":["text"],"cost":{}}]}"#,
            ),
        ])
        .await;
        let fact = load(&agent_dir, &source(&server, "openai", "nil", "nil"));
        let catalog = PluginCatalog::new(Some(models_dir));
        let request = request(&fact, vec![]);

        let first = catalog
            .refresh(&fact, RefreshPolicy::Force, &request, &request_scope(&fact))
            .await
            .expect("first refresh");
        assert_eq!(first.outcome, CatalogRefreshOutcome::Updated);

        let rejected = catalog
            .refresh(&fact, RefreshPolicy::Force, &request, &request_scope(&fact))
            .await
            .expect("rejected refresh");
        assert!(matches!(
            rejected.outcome,
            CatalogRefreshOutcome::Error { .. }
        ));
        assert_eq!(rejected.models.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            catalog
                .models(&fact, &request_scope(&fact))
                .map(|models| models.len()),
            Some(1)
        );

        let invalid = catalog
            .refresh(&fact, RefreshPolicy::Force, &request, &request_scope(&fact))
            .await
            .expect("invalid refresh");
        assert!(
            matches!(
                invalid.outcome,
                CatalogRefreshOutcome::Error {
                    error: pa_models::cache::CatalogRefreshError::InvalidPayload
                }
            ),
            "{:?}",
            invalid.outcome
        );
        assert_eq!(
            catalog
                .models(&fact, &request_scope(&fact))
                .map(|models| models.len()),
            Some(1)
        );
    }

    #[test]
    fn a_catalog_snapshot_scope_covers_the_config_and_request() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        let fact = load_with_config(
            &agent_dir,
            &source_text("http://127.0.0.1:1", "openai", "nil", "nil"),
            json!({}),
        );
        let material = CatalogScope {
            base_url: fact.url.clone().unwrap(),
            headers: vec![("authorization".into(), "Bearer one".into())],
        };
        let before = cache_scope(&fact, &material);

        let mut configured = fact.clone();
        configured.catalog.as_mut().unwrap().config = json!({"variant": 2});
        assert_ne!(before, cache_scope(&configured, &material), "plugin config");

        let rotated = CatalogScope {
            base_url: material.base_url.clone(),
            headers: vec![("authorization".into(), "Bearer two".into())],
        };
        assert_ne!(before, cache_scope(&fact, &rotated), "request credential");
        assert_eq!(before, cache_scope(&fact, &material), "stable inputs");
    }

    #[test]
    fn a_catalog_cache_file_never_joins_ambiguous_names() {
        assert_ne!(cache_file("a-b", "c"), cache_file("a", "b-c"));
        assert_eq!(
            cache_file("local", "local-gateway"),
            cache_file("local", "local-gateway")
        );
        assert!(cache_file("local", "local-gateway").starts_with("plugin-provider-"));
    }

    #[test]
    fn a_catalog_payload_is_a_validated_model_list() {
        assert!(parse_models(&json!({"models": [{"id": "m"}]}), "scope").is_ok());
        assert!(parse_models(&json!({"models": []}), "scope").is_ok());
        // An empty Lua table is the only spelling of an empty list in Lua.
        assert!(parse_models(&json!({"models": {}}), "scope").is_ok());
        assert!(parse_models(&json!({"models": {"m": {}}}), "scope").is_err());
        assert!(parse_models(&json!({"models": [{"id": ""}]}), "scope").is_err());
        assert!(parse_models(&json!({"models": [{"id": "a\u{0007}b"}]}), "scope").is_err());
        assert!(parse_models(&json!({"models": [{"id": "m"}], "mcpServers": {}}), "scope").is_ok());
        assert!(parse_models(
            &json!({"models": [{"id": "m"}], "mcpServers": ["fixture"]}),
            "scope"
        )
        .is_ok());
        assert!(parse_models(&json!([]), "scope").is_err());
    }

    #[test]
    fn a_catalog_fetch_stays_on_the_provider_origin() {
        assert_eq!(
            endpoint("http://127.0.0.1:8080/v1", "/v1/models").unwrap(),
            "http://127.0.0.1:8080/v1/models"
        );
        // A relative path appends to the provider base path.
        assert_eq!(
            endpoint("http://127.0.0.1:8080/v1", "models").unwrap(),
            "http://127.0.0.1:8080/v1/models"
        );
        assert_eq!(
            endpoint("http://127.0.0.1:8080/v1/", "models").unwrap(),
            "http://127.0.0.1:8080/v1/models"
        );
        assert_eq!(
            endpoint("http://127.0.0.1:8080", "models").unwrap(),
            "http://127.0.0.1:8080/models"
        );
        for (base, path) in [
            ("http://127.0.0.1:8080/v1", "http://127.0.0.1:9090/models"),
            ("http://127.0.0.1:8080/v1", "https://example.com/models"),
            ("http://user:secret@127.0.0.1:8080/v1", "/models"),
            ("http://127.0.0.1:8080/v1", "/models#fragment"),
            ("file:///etc/passwd", "/models"),
        ] {
            assert!(endpoint(base, path).is_err(), "{base} {path}");
        }
    }

    #[test]
    fn catalog_fetch_options_are_get_only() {
        let lua = mlua::Lua::new();
        let table = |code: &str| lua.load(code).eval::<Table>().unwrap();
        assert!(request_method(None).is_ok());
        assert!(request_method(Some(table("return {method = 'get'}"))).is_ok());
        assert!(request_method(Some(table("return {method = 'POST'}"))).is_err());
        assert!(request_method(Some(table("return {body = 'x'}"))).is_err());
        assert!(request_method(Some(table("return {method = 1}"))).is_err());
    }
}
