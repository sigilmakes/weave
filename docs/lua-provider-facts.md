# Lua provider facts

Provider facts are the session-free half of the Lua plugin host: a plugin chunk
returns a `providers` table that is evaluated once, converted to bounded pure
JSON, and folded into the model registry as `models.json`-shaped providers.
Facts describe a *transport* and optionally a fixed model list; when the model
list is omitted the registry discovers models from the provider's endpoint. A
fact may instead declare a `catalog` callback that maps provider data; the host
owns the request, cache, and validation around it (section 11).

This document is the authoritative reference for the fact-to-discovery mapping.
Line numbers refer to `origin/main` at `bbcdb6ad7`; the keyless transport fix
described in section 6 shifts `openai_completions/mod.rs` by a few lines.

## 1. ProviderFact fields

`ProviderFact` is declared in
`crates/pa-core/src/plugins/manifest.rs:36`:

```rust
pub struct ProviderFact {
    pub plugin: String,
    pub name: String,
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
    pub url: Option<String>,
    pub protocol: Option<String>,
    pub auth: Option<serde_json::Value>,
    pub headers: Option<serde_json::Value>,
    pub defaults: Option<serde_json::Value>,
    pub limits: Option<serde_json::Value>,
    #[serde(skip)]
    pub(crate) catalog: Option<CatalogCallback>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
```

- `plugin` is the settings key (the plugin declaration name), filled by the
  host, not by Lua.
- `source_path` is the resolved chunk path for publication guards; it is
  `#[serde(skip)]`, so it never participates in the revision digest.
- `name`, `url`, `protocol` are interpreted by the fact layer; `auth`,
  `headers`, `defaults`, `limits` are carried as owned JSON and parsed later by
  the provider adapter in `catalog_sources.rs`.
- `catalog` is the declaration's callback, held host-side as `CatalogCallback`
  (plugin name, provider name, chunk source, and the entry's `config`). It is
  `#[serde(skip)]`: it never enters the pure fact JSON, the revision digest, or
  `extra`, and only a file-backed entry can carry it. See section 11.
- `extra` (the `#[serde(flatten)]` catch-all) holds every remaining key. The
  only key the adapter reads from it is `models`; any other extra key
  (including `discovery`) is silently ignored. See "Boundaries and non-goals".

The Lua side extracts fields in `ProviderFact::from_fields`
(`manifest.rs:415`): `name` is required and must be a string; `url` and
`protocol` are optional strings; `auth`, `headers`, `defaults`, `limits` are
removed verbatim; everything else lands in `extra`. Only these typed fields are
taken out of the entry; the rest are pure data, bounded by the fact budget.

### 1.1 name grammar

`name` is validated with
`validate_contribution_name(ContributionKind::Provider, &name)`
(`crates/pa-core/src/plugins/names.rs:58`). For providers this is
`validate_name(&name.replace('-', "_"))` — hyphens are replaced with
underscores *before* validation, so `local-openai` is legal and becomes
`local_openai` only for the purposes of the check; the stored fact name keeps the
original hyphenated string.

The post-replacement name must:

- be non-empty and at most 64 bytes,
- start with an ASCII lowercase letter,
- contain only ASCII lowercase letters, ASCII digits, or `_`.

Invalid names fail with `plugin <plugin>: providers[i].name is invalid: invalid
name "..."`.

The plugin *declaration* name in settings (the `plugins` map key) is stricter:
`validate_plugin_name` (`names.rs`) does **not** replace hyphens, so the
settings key must already be `[a-z0-9_]+` and must not be a reserved name or a
Python keyword. Use `local_openai` as the settings key even though the fact
`name` may be `local-openai`.

### 1.2 url

`url` is the transport base URL. Validation lives in
`provider_config_from_fact` (`catalog_sources.rs:167`):

- required and non-empty, else
  `Provider fact "<name>" from plugin "<plugin>": url is required`;
- must parse as a URL, else `... : invalid url: <parse error>`;
- scheme must be exactly `http` or `https`,
- no username, no password, no fragment; else
  `... : url must be an http(s) base without credentials or a fragment`.

A path such as `/v1` is allowed and preserved; a trailing slash is trimmed
later only when the discovery endpoint is derived.

### 1.3 protocol

`protocol` is required and is matched case-insensitively by `protocol_route`
(`catalog_sources.rs:35`). The table:

| protocol (case-insensitive) | api (wire) | DiscoveryFormat |
| --- | --- | --- |
| `openai` | `openai-completions` | `Openai` |
| `openai-completions` | `openai-completions` | `Openai` |
| `openrouter` | `openai-completions` | `Openrouter` |
| `anthropic` | `anthropic-messages` | `Anthropic` |
| `anthropic-messages` | `anthropic-messages` | `Anthropic` |
| `google` | `google-generative-ai` | `Google` |
| `google-generative-ai` | `google-generative-ai` | `Google` |
| `ollama` | `openai-completions` | `Ollama` |
| `openai-responses` | `openai-responses` | `Openai` |

An unrecognized protocol fails with
`Provider fact "<name>" from plugin "<plugin>": unsupported protocol "<protocol>"`.

Note `ollama` maps to the `openai-completions` wire API with `Ollama`
discovery format, and `openai-responses` maps to the Responses wire API with
OpenAI discovery format (`/models`).

### 1.4 auth

`auth` is matched in `provider_config_from_fact` (`catalog_sources.rs:194`):

| value | result |
| --- | --- |
| absent (`None`) | not keyless; `api_key = None` |
| JSON `null` | keyless; `api_key = None` |
| string `"none"` (any case) | keyless; `api_key = None` |
| non-empty string | not keyless; `api_key = Some(<string>)` |
| empty string | error `... : auth must not be empty` |
| any other JSON type | error `... : auth must be a string or null` |

A non-empty string is a *config value*, resolved by the same
`resolve_config_value` used for `models.json` keys
(`crates/pa-core/src/auth/resolve_config_value.rs:13`):

- `!command` runs the command through `bash -c` (stdin null, stderr dropped) and
  caches successful results for the process lifetime; a failed command is not
  cached and is retried on every lookup.
- otherwise, an environment variable whose name equals the string wins; a
  set-but-empty env var is treated as missing; an unset env var falls back to
  the literal string.

Local-only behavior: the discovery-input builder guards command execution with
`resolve_value` (`catalog_sources.rs:252`), which returns `None` for `!command`
when `local_only` is true. `local_only` is true for the synchronous
`load_models()` snapshot path and for `PI_OFFLINE=1/true/yes`
(`crates/pa-core/src/models/private_auth.rs:13`); the network refresh path
(`update_catalog`) passes `is_offline_mode_enabled()`. So a `!command` key is
never executed while building a local-only snapshot. (The request-auth path is
separate: `get_api_key_and_headers` in `registry.rs:711` resolves the raw
`api_key` string with `resolve_config_value` at request time.)

### 1.5 headers

`headers` must deserialize as a string-to-string map
(`fact_headers`, `catalog_sources.rs:71`), else
`Provider fact "<name>" from plugin "<plugin>": invalid headers: <serde error>`.
These become the provider's request headers (see section 2).

### 1.6 limits

`limits` must deserialize as `ProviderLimits`
(`crates/pa-core/src/models/custom.rs:138`), else
`Provider fact "<name>" from plugin "<plugin>": invalid limits: <serde error>`.

```rust
#[serde(rename_all = "camelCase", default)]
pub struct ProviderLimits {
    #[serde(alias = "contextWindow")]
    pub context: Option<u64>,
    #[serde(alias = "max_tokens")]
    pub max_tokens: Option<u64>,
}
```

The camelCase wire names are `context` and `maxTokens`; the accepted aliases are
`contextWindow` and `max_tokens`. Both are optional; they cap projected catalog
metadata (see section 3).

### 1.7 defaults

`defaults` must deserialize as `ModelDefinition`
(`crates/pa-core/src/models/custom.rs:106`), else
`Provider fact "<name>" from plugin "<plugin>": invalid defaults: <serde error>`.

`ModelDefinition` fields (camelCase wire names):
`id`, `name`, `api`, `baseUrl`, `reasoning`, `thinkingLevelMap`, `input`,
`cost` (`input`/`output`/`cacheRead`/`cacheWrite` per-million rates),
`contextWindow`, `maxTokens`, `headers`, `compat`.

`fact_default_definition` (`catalog_sources.rs:88`) fills a default model shape
used for discovered (and explicit) models:

- `id` is forced to `""` (the id comes from discovery or the explicit model),
- `contextWindow` = the fact's `defaults.contextWindow`, else
  `limits.context`, else `32768`,
- `maxTokens` = the fact's `defaults.maxTokens`, else `limits.maxTokens`,
  else `8192`,
- `input` defaults to `["text"]`,
- `reasoning` defaults to `false`,
- `cost` defaults to the all-zero `ModelCostConfig` (per-million rates `0`),
- `api`, `baseUrl`, `headers` are forced to `None` in the default shape; the
  defaults describe model limits, not a transport. An explicit model entry may
  set its own `api`/`baseUrl`/`headers`, and those win over the provider config
  for that model.

Because `maxTokens` is always filled (`Some(...)`), the projected default model
is always `max_tokens_explicit = true` — the fact-provided default is treated
as configuration, not a catalog guess.

### 1.8 models (in extra)

`models` is read from `extra` by `fact_models` (`catalog_sources.rs:129`). It
must deserialize as `Vec<ModelDefinition>` (else the same "invalid models"
error shape), and must not be empty (an empty list is treated as absent).
Every entry must have a non-empty `id`, else
`Provider fact "<name>" from plugin "<plugin>": a model needs an id`.

Each explicit model inherits the fact defaults where it leaves a field unset:
`contextWindow`, `maxTokens`, `reasoning`, `input`, `cost` fall back to the
fact default shape. A model entry may set its own `api`, `baseUrl`, and
`headers`; those override the provider-level `url`, `protocol`, and `headers`
for that model (see `model_from_definition` in `crates/pa-core/src/models/custom.rs`).

## 2. Fact -> ProviderConfig mapping

`provider_config_from_fact` (`catalog_sources.rs:167`) produces a
`ProviderConfig` (`crates/pa-core/src/models/custom.rs:147`):

| ProviderConfig field | from the fact |
| --- | --- |
| `name` | `Some(fact.name)` |
| `base_url` | `Some(url)` (validated) |
| `api_key` | the resolved auth string, or `None` |
| `api` | `Some(<wire api>)` from `protocol_route` |
| `headers` | parsed `headers` map |
| `compat` | `{"sendAuthorization": false}` when keyless, else `None` |
| `auth_header` | `None` |
| `models` | parsed explicit models (filled), or `None` when omitted |
| `model_overrides` | `None` |
| `discovery` | `Some(DiscoveryConfig { format, url: None, api_key: None, headers: None, defaults: Some(<default model shape>) })` |
| `keyless` | `true`/`false` from `auth` |
| `limits` | parsed `limits` |

`merge_provider_facts` (`catalog_sources.rs:283`) then folds each fact into the
`CustomModelsResult` that already holds `models.json`:

- A fact named after a builtin provider id is a hard error
  (`Provider fact "<name>" from plugin "<plugin>" collides with a builtin
  provider id`) and that fact is skipped. The builtin ids are the seven in
  `crates/pa-core/src/models/mod.rs:5`:
  `openai`, `openrouter`, `anthropic`, `google`, `openai-codex`,
  `ollama-cloud`, `prime-inference`.
- Otherwise `result.providers.insert(fact.name, config)` **overwrites** any
  `models.json` provider with the same name: a fact is authoritative for its
  provider id, and its config replaces the models.json config wholesale.
- Each explicit fact model is projected with `model_from_definition` and
  **replaces** any `models.json` model with the same `(provider, id)`, or is
  appended if new. Precedence: fact models > models.json models; fact provider
  config > models.json provider config; builtins are never touched.
- Two plugins declaring the same fact `name` are not rejected here: the fact
  pass (`ManifestCatalog::load`) appends facts in plugin-name order, and the
  later plugin's `providers.insert` wins for the provider config while both
  plugins' explicit models are merged (later model of the same id wins). There
  is no cross-plugin duplicate-provider error at the fact layer.

`install_provider_request_configs` (`catalog_sources.rs:323`) then installs a
`ProviderRequestConfig` per provider (`api_key`, `headers`, `auth_header`,
`keyless`) plus per-model request headers for explicit models.

## 3. Dynamic discovery (models omitted)

When `models` is omitted (or empty), the fact still produces a
`ProviderConfig.discovery = Some(...)` and therefore a `ResolvedSource` in
`catalog_inputs` (`catalog_sources.rs:351`). The discovery endpoint is derived
from the transport base URL by `CatalogFormat::discovery_url`
(`crates/pa-models/src/discovery.rs:33`):

- the base path is trimmed of trailing `/`,
- `OpenAi`, `OpenRouter`, `Google`, `PrimeInference`,
  `PrimeInferencePrivate` append `/models`;
- `Anthropic` produces `<base>/v1/models` (it appends `/v1/models` when the
  base does not already end in `/v1`, and `/models` when it does);
- `Codex` strips a trailing `/responses`, then appends `/codex/models` unless
  the base already ends in `/codex` (in which case `/models`), and always
  appends `?client_version=0.159.0`;
- `Ollama` strips a trailing `/v1` and uses the remainder (no `/models`
  suffix);
- `Google` additionally appends `?pageSize=1000`.

For a canonical keyless local OpenAI fact
(`url = "http://127.0.0.1:8080/v1"`, `protocol = "openai"`, `auth = "none"`)
this yields exactly `http://127.0.0.1:8080/v1/models`, format `OpenAi`.

The source carries `UnknownModelPolicy::ConfiguredDefaults { model }`
(`catalog_sources.rs` builds it from `discovery.defaults`), where `model` is
the fact default shape projected by `model_from_definition`:

- `api` = `openai-completions`, `base_url` = the fact url,
- `context_window` = 32768, `max_tokens` = 8192 (unless the fact's
  `defaults`/`limits` override them),
- `input` = `["text"]`, `reasoning` = false, cost all zero,
- `max_tokens_explicit` = true (the default is configured).

Unknown ids admitted by discovery are projected onto this template
(`crates/pa-models/src/discovery.rs:836` `project`). For an OpenAI `/v1/models`
payload `normalize_rows` (`discovery.rs:599`) keeps only the `id` per row (the
`OpenAi` arm of `normalize_rows` adds nothing), so every discovered id inherits
the full configured default shape.

If the fact declares a `catalog` callback, the derived `CatalogFormat`
discovery source is not built at all: `catalog_inputs` skips the provider, so
`protocol` stays transport-only. See section 11.

### When discovery fetches

- `wv model list [search]` -> `crates/pa-cli/src/list_models.rs`
  `registry.refresh_available_models_with_report()`.
- `refresh_available_models` (`registry.rs:663`) uses
  `RefreshPolicy::IfStale` -> `update_catalog` ->
  `pa_models::ModelCatalog::refresh` -> `ProviderCatalog::refresh`
  (`discovery.rs`).
- Session startup fires a forced `RefreshPolicy::Force` refresh
  (`crates/pa-core/src/models/catalog_chain.rs:78` `startup_refresh`), and the
  daemon schedules an hourly refresh (`spawn_hourly_refresh`,
  `catalog_chain.rs:100`). Picker-open keeps the stale gate.

`update_catalog` (`crates/pa-core/src/models/registry/catalog_refresh.rs:13`)
calls `prepare_catalog(is_offline_mode_enabled())`; the synchronous
`load_models()` path calls `prepare_catalog(true)` and only reads last-good
caches/bundled/compiled data — never the network.

### Cache location and staleness

The catalog owner is created per models dir by `catalog_for`
(`crates/pa-core/src/models/catalog_chain.rs`); `models_dir` is
`<models.json parent>/models` (i.e. `<agent-dir>/models` beside
`models.json`). Each discovery source gets a per-source file
`models/discovery-<sha256(id,provider,format,url)>.v1.json` (identity digest in
`crates/pa-models/src/discovery.rs` `ResolvedSource::identity`), plus a `.lock`
sidecar.

Staleness is one hour (`CATALOG_REFRESH_INTERVAL_MS = 60 * 60_000` in
`crates/pa-models/src/lib.rs:34`). `RefreshPolicy::IfStale` skips a source whose
`checkedAt` is within the hour (`catalog_sources` -> `CatalogCache::refresh_report`,
`crates/pa-models/src/cache.rs:505`); `Force` (startup, auth change) bypasses
the gate.

### Limits after projection, and max_tokens_explicit

After the snapshot is accepted, `apply_provider_limits`
(`crates/pa-core/src/models/registry.rs:524`) walks every model whose provider
was materialized by a fact and clamps `context_window = min(context, limit)`
and `max_tokens = min(max_tokens, limit)`, then sets
`max_tokens_explicit = true`. The flag matters because
`default_request_max_tokens` (`crates/pa-ai/src/providers/simple_options.rs:22`)
passes an explicitly-configured ceiling through uncapped, while a catalog value
is capped at `REQUEST_MAX_TOKENS_CAP` (32000). The fact's limits/defaults are
configuration, so the flag is set to avoid silently re-capping them.

### Fetch failure

Discovery fetch failures are credential-free `CatalogRefreshError` categories
(`crates/pa-models/src/cache.rs`): invalid JSON/payload, HTTP status, request
failure, persistence failure. The cache keeps the last-good snapshot
(`keep_last_good`), so a failed refresh still serves the previous validated
metadata; if there was never a good snapshot, the source contributes no models
(the fact's explicit `models`, if any, remain, and the fact default is used only
for admitted discovered ids). There is no bundled/compiled fallback specific to
a fact provider; the failure surfaces as a `ModelRefreshSourceResult` with a
non-`Updated` status in the `ModelRefreshReport` returned by `update_catalog`.
`wv model list` prints a stderr warning for each source whose status is
`Failed`, naming the source and reason, so an empty catalog is not mistaken for
missing sign-in; a provider whose source has no snapshot simply has no
discovered models.

## 4. Scope and trust

- Plugin entries are **global-only**. `merge_scopes`
  (`crates/pa-core/src/settings/merge.rs:12`) copies the *global* `plugins`
  map over the merged document (`merged.plugins.clone_from(&global.plugins)`),
  and removes any project-scope `plugins` (typed or malformed) so a cloned
  repo's `.weave/agent/settings.json` cannot execute Lua. Project `plugins`
  entries are dropped at merge.
- A `catalog` callback is invoked by the model registry, not by the fact pass,
  in a fresh VM of its own with exactly one capability: the origin-pinned
  `ctx.fetch_json` described in section 11. It cannot reach the session host's
  `ctx.call`/`ctx.emit`, the network directly, or another plugin's `config`.
- The fact pass evaluates each enabled, file-backed, global plugin in a fresh
  VM with **no host capabilities**: `runtime::evaluate`
  (`crates/pa-core/src/plugins/runtime.rs:63`) sets only `null` and the owned
  `config` global, and `ManifestCatalog::extract` (`manifest.rs:198`) never
  constructs a `CallScope` (the object that exposes `ctx.call`/`emit`). There is
  no network adapter. There is no host filesystem adapter either, but this is a
  trust boundary, not a sandbox: the full *safe* Lua standard library is
  present (`io`, `os`, `load`, `package`, ...) minus `debug` and `ffi`
  (`vendor/mlua` `StdLib::ALL_SAFE`), so a fact chunk can itself open files or
  spawn processes (`os.execute`) within the resource limits. Facts are trusted
  local plugin code.
- Resource bounds: 16 MiB Lua memory (`runtime.rs:74`), 1 MiB source
  (`runtime.rs`), 1 000 000-instruction init budget (`runtime.rs`), 1 MiB
  total fact data budget and depth 32
  (`manifest.rs:28-30`, `MAX_PROVIDER_FACT_BYTES` / `MAX_PROVIDER_FACT_DEPTH`).
- The fact cache is keyed by source bytes and config bytes (SHA-256 digests) in
  `manifest.rs` `FACT_CACHE`; equal content is never re-evaluated. Disabling or
  removing a plugin entry removes its facts from the catalog.
- The session host reads the same `providers` array. A provider entry without
  `run` is skipped there as a declaration-only fact, so a fact plugin activates
  without registering an inference hook. A provider entry with `run` is a
  session-local streaming contribution; the fact pass rejects its function
  (`provider ... must be pure data, found a function`), so one entry cannot be
  both a fact and a runtime provider. Keep provider facts in entries without
  `run`; a plugin that also needs a runtime provider contribution must be a
  separate plugin, because a function anywhere in the array fails the whole fact
  extraction.

## 5. Boundaries and non-goals

Provider facts cannot:

- run Lua HTTP during fact evaluation (no network adapter; see section 4). A
  `catalog` callback is the one host-mediated exception, and it runs during a
  refresh, never during fact evaluation,
- mutate the runtime registry (facts are read-only data folded once at
  `prepare_catalog`; the catalog callback only supplies provider models to the
  same fold),
- add arbitrary protocol adapters (the protocol table is fixed in
  `protocol_route`),
- override the discovery URL from the fact. `provider_config_from_fact` always
  builds `DiscoveryConfig.url = None`; `extra.discovery` is **not** honored —
  the only extra key read is `models`. Discovery is always derived from the
  transport base via `CatalogFormat::discovery_url`, or, for builtins only, the
  compiled `catalog.discovery_url_override`. There is no fact-level override.
- rewrite `models.json` (facts merge into the in-memory result; the file is not
  written).

If a fact must pin discovery to a non-derived URL, that is not currently
expressible as a fact; it would require a new field read in
`provider_config_from_fact`.

## 6. Is this enough for a keyless local provider?

The fact/discovery half is sufficient. A keyless openai fact with
`url = "http://127.0.0.1:8080/v1"` and no `models`:

- discovers from `http://127.0.0.1:8080/v1/models` (`CatalogFormat::OpenAi`),
- projects every discovered id with the configured default shape,
- routes requests through the native `openai-completions` transport, which
  posts to `<base>/chat/completions`
  (`crates/pa-ai/src/providers/openai_completions/stream.rs:632`), and
- omits the `Authorization` header because the fact sets
  `compat.sendAuthorization = false`, honored in `build_headers`
  (`crates/pa-ai/src/providers/openai_completions/params.rs:355`).

There is **no Lua API gap**. The live inference path needed one small Rust
transport fix, which is included in this change. The daemon adapter and
compaction executor call
`pa_ai::stream_simple` (`crates/pa-core/src/session_engine/provider_adapter.rs:276`,
`compaction_exec.rs:238`), which for `openai-completions` reaches
`stream_simple_openai_completions`
(`crates/pa-ai/src/providers/openai_completions/mod.rs`). That entry point
rejected when `api_key` is `None` before the fix:

```rust
let api_key = options
    .and_then(|options| options.base.api_key.clone())
    .or_else(|| get_env_api_key(&model.provider));
let Some(api_key) = api_key else {
    // ... error_message: Some(format!("No API key for provider: {}", model.provider))
    // mod.rs:340-364
};
```

A keyless fact produces `ResolvedRequestAuth.api_key = None`
(`registry.rs:711`), and `get_env_api_key("local-openai")` is `None` (no env
mapping for unknown providers, `crates/pa-ai/src/env_api_keys.rs:65`), so the
guard fires with `No API key for provider: local-openai` before the
`sendAuthorization`-aware `run_stream` path is reached. `run_stream` itself
already defaults the key to an empty string
(`stream.rs:590-594`) and `build_headers` already drops the bearer header when
`compat.send_authorization` is false, so the fix is confined to the simple
entry point.

Applied fix: `stream_simple_openai_completions` resolves its key through
`simple_api_key`, which allows an empty key only when the model's compat
suppresses authorization. This is narrower than `run_stream`, which defaults an
absent key to an empty string unconditionally:

```rust
fn simple_api_key(model: &Model, options: Option<&SimpleStreamOptions>) -> Option<String> {
    options
        .and_then(|options| options.base.api_key.clone())
        .or_else(|| get_env_api_key(&model.provider))
        .or_else(|| (!get_compat(model).send_authorization).then(String::new))
}
```

`get_compat` is already in the same module and `build_headers` still omits the
bearer header for such models. With the fix, the keyless openai fact routes
`/v1/chat/completions` natively with no bearer header.

## 7. Minimal fact + settings + install

`~/.weave/agent/plugins/local-openai.lua`:

```lua
return {
  providers = {
    {
      name = "local-openai",
      url = config.base_url or "http://127.0.0.1:8080/v1",
      protocol = "openai",
      auth = "none",
      defaults = {
        reasoning = false,
        input = { "text" },
        contextWindow = 32768,
        maxTokens = 8192,
      },
      limits = {
        context = 32768,
        maxTokens = 8192,
      },
    },
  },
}
```

`~/.weave/agent/settings.json` (add or merge the `plugins` key; plugin
declaration names may not contain hyphens):

```json
{
  "plugins": {
    "local_openai": {
      "enabled": true,
      "path": "plugins/local-openai.lua",
      "config": { "base_url": "http://127.0.0.1:8080/v1" }
    }
  }
}
```

The chunk reads `config.base_url` (default `http://127.0.0.1:8080/v1`). The
`config` object is arbitrary data, so a fuller chunk can also read `api_key` (a
non-empty value replaces the keyless `auth = "none"`), `contextWindow` and
`maxTokens` for the discovered-model defaults, and `limits.contextWindow` /
`limits.maxTokens` to cap projected metadata (see sections 1.6 and 1.7).

Install:

1. Write the Lua chunk to `~/.weave/agent/plugins/local-openai.lua`.
2. Add the `plugins` entry above to `~/.weave/agent/settings.json`.
3. Run `wv model list` (it builds a fresh registry and reads the facts), or
   restart the daemon so its startup refresh reloads the catalog. `/reload`
   reloads the session host; it does not rebuild the session-free fact catalog.

Relative paths resolve against the agent directory
(`crates/pa-core/src/plugins/source.rs` `read`), so `plugins/local-openai.lua`
resolves to `~/.weave/agent/plugins/local-openai.lua`. `config.base_url` is the
plugin entry's `config` object (default `{}`), so the fact degrades to the
`127.0.0.1:8080` default when the key is absent.

## 8. Field reference table

| fact field | JSON type | required | interpreted by | notes |
| --- | --- | --- | --- | --- |
| `name` | string | yes | `ProviderFact::from_fields` | provider id; hyphens allowed via replacement |
| `url` | string | yes (adapter) | `provider_config_from_fact` | http(s), no creds/fragment |
| `protocol` | string | yes (adapter) | `protocol_route` | fixed table in section 1.3 |
| `auth` | string or null | no | `provider_config_from_fact` | `"none"`/null = keyless; empty string rejected |
| `headers` | string->string object | no | `fact_headers` | provider request headers |
| `defaults` | ModelDefinition object | no | `fact_default_definition` | default model shape |
| `limits` | `{context, maxTokens}` | no | `fact_limits` | caps projected metadata |
| `models` (extra) | ModelDefinition[] | no | `fact_models` | explicit model list; omit to discover |

## 9. Protocol table

See section 1.3; it is the single source of truth for `protocol_route`.

## 10. Deterministic test

`crates/pa-core/src/models/registry/provider_facts_tests.rs` adds
`a_fact_without_models_yields_an_openai_discovery_source_with_configured_defaults`,
which builds an agent dir with a model-less keyless openai fact, runs
`ModelRegistry::create_for_agent_dir` with the in-memory auth helper, calls the
private `prepare_catalog(true)` path, and asserts the `local-openai`
`ResolvedSource` has url `http://127.0.0.1:8080/v1/models`, format `OpenAi`, and
`UnknownModelPolicy::ConfiguredDefaults` carrying the 32768/8192 text-only
non-reasoning default. No network.

## 11. Catalog callbacks

A provider fact may declare `catalog = function(ctx) ... end`. The callback maps
provider data into model definitions; the host owns everything around it: the
HTTP request, credential and header injection, origin pinning, the cache,
freshness gating, last-good fallback, validation, and persistence. No provider
name, vendor field, or discovery format is known to Weave for this path.

```lua
return {
  providers = {
    {
      name = "local-gateway",
      url = "http://127.0.0.1:8080/v1",
      protocol = "openai",
      auth = "none",
      catalog = function(ctx)
        local payload = ctx.fetch_json("/v1/models")
        local models = {}
        for _, row in ipairs(payload.data) do
          models[#models + 1] = {
            id = row.id,
            name = row.display_name,
            contextWindow = row.context,
            maxTokens = row.max_output,
            reasoning = row.capabilities.reasoning,
            input = { "text" },
          }
        end
        return { models = models }
      end,
    },
  },
}
```

The entry keeps every fact field. A `catalog` value that is not a function
fails fact extraction with a `providers[i]` path. The fact pass removes the
callback before the pure-data conversion, so it is neither `extra` data nor part
of the fact revision digest; the catalog cache scope does include the callback
source, so editing the mapping starts a fresh snapshot. A provider entry with
`run` cannot also declare `catalog`: the session host rejects the unknown field,
and the fact pass rejects the `run` function.

### 11.1 `ctx`

| Member | Contract |
| --- | --- |
| `base_url` | String. The validated fact `url`. The same value pins every fetch's origin. |
| `fetch_json(path, options?)` | Async JSON GET. See below. |
| `allow_network` | Boolean. `false` when `PI_OFFLINE` is set; `fetch_json` then fails without a request. |
| `signal` | Table with `cancelled = false`. The host enforces the call deadline itself; the field is the reserved cancellation slot. |

`fetch_json(path, options?)`:

- `options` is optional; `{method = "GET"}` is the only accepted member and
  value. Any other key, a non-string method, or a non-GET method fails.
- A relative `path` appends to the base path: base `/v1` plus `models` is
  `/v1/models`. A path starting with `/` resolves from the origin root. An
  absolute `http(s)` URL must share the base origin.
- The request carries `accept: application/json` and `cache-control: no-cache`,
  refuses redirects, has a five-second timeout and an 8 MiB response cap, and
  returns the decoded JSON value. A non-success status, a redirect, invalid
  JSON, or a timeout raises a Lua error the callback may `pcall`.

Request headers are host-owned:

- the fact `headers` map, with each value resolved exactly like a `models.json`
  config value (a `!command`, an environment variable, or a literal; a failed
  command fails the request); header names are lowercased,
- plus one generated credential header unless the fact is keyless (`auth =
  null` or `"none"`): `x-api-key` when `protocol` maps to the
  `anthropic-messages` wire API, `x-goog-api-key` for
  `google-generative-ai`, and `authorization: Bearer <key>` otherwise. Stored
  provider auth is not consulted; the fact `auth` is the only credential
  source.

### 11.2 Return shape

```lua
{ models = { { id, name, contextWindow, maxTokens, reasoning, input, cost? }, ... },
  mcpServers = optional }
```

- `models` must be a list. Each entry is a camelCase `ModelDefinition` (`id`,
  `name`, `api`, `baseUrl`, `reasoning`, `thinkingLevelMap`, `input`, `cost`,
  `contextWindow`, `maxTokens`, `headers`, `compat`). `id` is required, must be
  non-empty, at most 1024 UTF-16 units, and free of control characters; the id
  set is otherwise the provider's business.
- An empty list is a valid answer: the provider currently serves no models, and
  that successful refresh replaces the snapshot. Lua has one table type and
  serializes an empty table as `{}`, so `models = {}` is accepted as the empty
  list. A non-empty object is not a list and fails validation.
- `mcpServers`, when present, must be a list (again, `{}` means none). It is
  validated and retained in the cached payload; there is no host MCP consumer
  for it yet, so it does not reach the registry.
- A missing `contextWindow`, `maxTokens`, `reasoning`, `input`, or `cost` falls
  back to the fact default shape (section 1.7: `defaults`, else `limits`, else
  32768 / 8192 / `false` / `["text"]` / zero rates). Fact `limits` still clamp
  the projected metadata, and `max_tokens_explicit` stays true for the fact's
  configured ceiling.
- An explicit fact `models` entry for the same id is applied after the cached
  catalog, so authored configuration keeps the final word.

### 11.3 Cache, freshness, and failure

- One cache per (plugin, provider):
  `<agent-dir>/models/plugin-provider-<digest>.v1.json`, beside the discovery
  caches, with the standard `.lock` sidecar. `<digest>` is the SHA-256 of the
  plugin and provider names, because both may contain hyphens and a joined name
  would be ambiguous. The scope is a SHA-256 digest of the callback source, the
  plugin entry's `config`, every declared fact field, and the resolved request
  scope (base URL and headers). The request scope resolves env and literal
  credential references and keeps a `!command` reference unexpanded, so a
  local-only load and a network refresh compute the same digest without running
  a command; rotating an env or literal credential, or editing the plugin
  config, invalidates the snapshot. Only the digest is persisted, never a
  credential.
- `RefreshPolicy::IfStale` keeps the one-hour gate (picker open). The startup
  and auth-change triggers are forced, and so is an explicit
  `refresh_catalogs`/`refresh_catalog_sources`. `load_models` never fetches; it
  only reads the validated snapshot.
- Any failure — transport, HTTP status (including 401/403), timeout, or invalid
  payload — keeps the last good catalog and logs a credential-free warning. A
  plugin catalog never revokes or deletes its snapshot, so a rejected
  credential cannot silently empty the provider's model list. If there was
  never a good snapshot, the provider simply has no models from this callback.
  A failed refresh never fails a session, and it is not a reported catalog
  source: the provider has no `CatalogFormat` discovery source to report.
- The callback runs inside the refresh, before `prepare_catalog`, and has a
  15-second deadline checked every 10,000 Lua instructions. Exceeding it fails
  that refresh and keeps the last good catalog. The deadline is a backstop for a
  mapping that stops yielding, not a work budget: each request is already capped
  at five seconds and a mapping needs only a few. Fifteen seconds bounds one
  plugin to three request budgets, so it cannot hold the refresh gate — or the
  five-second session-restore readiness wait — for a minute.
- Offline mode skips the callback entirely (no request, no credential
  resolution), and the last good snapshot still merges.

### 11.4 Mapping contract

The host sees only what the callback returns, so three consequences are
deliberate:

- A callback that catches a `fetch_json` error and returns `{ models = {} }` is
  telling the host the provider serves no models. That is a successful refresh
  with an empty catalog, and it replaces the last good snapshot. To keep the
  previous models, let the error propagate — return no value or call `error()` —
  and the host keeps them. There is no payload inspection to guess whether a
  mapping "really" succeeded, and no separate error channel.
- A 401 or 403 keeps the last good snapshot, like any other failure. A plugin
  catalog cannot revoke its provider's models; a successful empty list is the
  only way to clear them.
- The callback is trusted local code, with the same trust as the provider facts
  and the rest of the plugin chunk. The host does not interpret provider fields:
  it constrains the request it makes (origin pinning, GET only, the declared
  credential), validates the returned shape, and stores the result. Everything
  inside `models` and `mcpServers` remains the provider's claim.

### 11.5 Tests

- `plugins::manifest::tests::a_catalog_callback_is_captured_without_becoming_fact_data`
  and `a_catalog_field_that_is_not_a_function_is_rejected` cover extraction.
- `plugins::catalog::tests::a_catalog_callback_maps_provider_data_into_host_owned_models`
  covers the mapping, the wire request, and disk reuse across processes.
- `plugins::catalog::tests::a_failed_refresh_keeps_the_last_good_catalog` covers
  last-good on an HTTP failure and on an invalid payload.
- `plugins::catalog::tests::a_catalog_fetch_stays_on_the_provider_origin` and
  `catalog_fetch_options_are_get_only` cover origin pinning and option
  validation.
- `models::registry::provider_facts_tests::a_catalog_fact_refreshes_through_the_host_and_skips_format_discovery`
  covers the generated credential header, the merged model, and the absence of
  a `CatalogFormat` discovery source.
