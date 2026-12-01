# Lua plugin API

This is the developer reference for Weave's native Lua plugin host. It covers
declaration, installation, and debugging. Provider facts — the session-free data
form of a plugin — get their own document: [provider facts](lua-provider-facts.md),
which also carries a minimal keyless local provider fact with its settings entry
and install steps.

The old TypeScript `extensions/*.ts` API is not supported by this Rust harness.
An `extensions` key in `settings.json` is preserved as unknown data and never
executed.

## 1. Architecture

There are two distinct layers, and they do not share VM state.

- **ManifestCatalog** — session-free provider facts. It runs before any session
  exists, reads only the global plugin settings, evaluates each enabled chunk in
  a fresh VM with no host capabilities, and extracts the `providers` table as
  bounded pure data. It has no session id and no `ctx`.
- **PluginHost** — session-local contributions. One host exists per session. It
  owns the live Lua VMs for that session's enabled plugins and exposes exports,
  commands, hooks, context strategies, compactors, and streaming provider
  contributions. No Lua value escapes a callback; everything crosses the seam as
  JSON.

Both layers read the same explicit `path` and the same owned `config`. There is
no ambient discovery: a plugin is never loaded from a directory scan.

## 2. Install and enable

### Scope

Plugins are **global only**. The effective settings are a merge of global and
project scope, but `plugins` is copied from the global scope verbatim and project
entries are dropped:

- global settings: `<agent-dir>/settings.json`
- project settings: `<cwd>/.weave/agent/settings.json`

`<agent-dir>` is the `PRIME_AGENT_CODING_AGENT_DIR` override if set (a leading
`~`/`~/` is expanded), otherwise `<home>/.weave/agent`. A project-scope
`plugins` map never executes Lua.

The daemon `/plugins` help text still says "global or project settings.json".
That wording is stale: only the global document executes.

### Entry shape

`settings.json`:

```json
{
  "plugins": {
    "my_plugin": {
      "enabled": true,
      "path": "plugins/my_plugin.lua",
      "config": { "greeting": "hello" }
    }
  }
}
```

`plugins.<name>` fields:

| Field | Type | Meaning |
|---|---|---|
| `enabled` | boolean | Only `true` activates a file-backed plugin. Unset means disabled for a file plugin (builtins use their own default). |
| `path` | string | Lua source path. |
| `config` | object | Owned JSON, exposed to the chunk as the global `config` table. Must be an object. Default `{}`. |

`enabled`, `path`, and `config` are the only recognized entry fields. Unknown
fields make the whole `plugins` map malformed, and plugin reload fails loudly
instead of silently dropping entries.

### Path resolution

`path` resolves exactly one way (in `crates/pa-core/src/plugins/source.rs`):

- absolute path: used as-is;
- anything else: joined onto `<agent-dir>`.

There is **no tilde expansion** for plugin `path`. `"~/x.lua"` becomes
`<agent-dir>/~/x.lua`. Tilde expansion applies only to the agent directory
itself, through `PRIME_AGENT_CODING_AGENT_DIR`.

The convention is to store plugins under `<agent-dir>/plugins/` and declare a
relative path (`"plugins/name.lua"`). That directory is not scanned; it is just a
convention.

### `config`

`config` is serialized into the chunk's private VM before the declaration runs.
Lua mutations to `config` never change the desired JSON retained for
reconciliation, and never affect another plugin's VM.

### `/plugins` and `/reload`

- `/plugins` and `/plugins list` print the active unary command inventory and,
  when a previous reload failed, the recorded diagnostic. `/plugins reload` is
  normalized to
  `/reload`. Other arguments are rejected with
  `Usage: /plugins [list|reload]. Edit plugins in settings.json, then run /reload.`
- `/reload` re-reads the global plugin settings and reconciles the session host.
  In the daemon path it also re-reads request auth, the MCP manager, and
  image-route state; headless print mode only reconciles the plugin host. It never
  rewrites history or deletes saved data. On success it reports
  `Plugins reloaded (revision N).`; on failure `Plugin reload failed: <error>`
  and the previous activation stays active.

Provider facts are re-read on their own schedule, not by `/reload`: the model
registry evaluates enabled plugin chunks when it loads (`wv model list`, session
startup). `/reload` changes the session host's live contributions; it does not
rebuild the session-free model catalog.

## 3. Manifest shape

A chunk is a Lua file that `return`s a declaration table. The chunk is evaluated
in a fresh VM with the safe standard library, the global `config`, and the global
`null`.

Top-level allowed fields:

```lua
return {
  exports = { ... },
  commands = { ... },
  hooks = { ... },
  context_strategies = { ... },
  compactors = { ... },
  providers = { ... },
}
```

Any other top-level field fails with `unknown declaration field <key>`.

Each of the six fields is a **dense array of 1..=128 entries**. Indices start at
1 and must be consecutive. Zero, gaps, and indices above 128 fail with
`declarations must be dense arrays of at most 128 callbacks` (index 0 or >128) or
`<field> declarations must be dense arrays` (a gap).

Each entry is a table with allowed fields:

| Field | Meaning |
|---|---|
| `name` | String, required. Contribution name (grammar below). |
| `description` | String, optional. Default `""`. |
| `mode` | `"unary"` or `"streaming"`, optional. |
| `context_data` | `"json"` or `"refs_v1"`. Only `context_strategies` and `compactors` may set it. |
| `run` | Function. Required for every contribution the session host invokes, with one exception: a `providers` entry without `run` is a declaration-only provider fact. The session host skips it as a runtime contribution, and the session-free fact pass reads it. |

Any other entry field fails with `unknown declaration field <key>` for a
contribution the host registers. A declaration-only provider fact (no `run`) is
skipped before this check; the fact pass validates its fields instead.

Provider entries have two mutually exclusive forms. Without `run`, the entry is a
pure fact: the model registry reads it, the session host registers nothing, and
the fields are the fact fields (`url`, `protocol`, `auth`, `headers`, `defaults`,
`limits`, `models`, optional `catalog`). With `run`, the entry is a session-local
streaming provider contribution; the fact pass rejects the function, so that
plugin cannot also contribute provider facts. A single `providers` entry cannot
be both, and an entry with `run` may not also declare `catalog` (the session host
fails the unknown declaration field).

Mode defaults:

- `providers` default to `streaming`;
- every other kind defaults to `unary`.

`context_strategies` and `compactors` must be unary; a streaming mode there fails
with `<field> callbacks must be unary`.

`context_data` on a non-context kind fails with
`<field> callbacks cannot declare context_data`.

Duplicate names within one kind fail with `duplicate <field> callback <name>`.

### Name grammar

A contribution name (exports, commands, hooks, context strategies, compactors)
must be non-empty, at most 64 bytes, start with an ASCII lowercase letter, and
contain only ASCII lowercase letters, digits, and `_`. Otherwise:
`invalid name "<name>"`.

Provider names apply the same grammar after replacing `-` with `_`, so provider
names may contain hyphens (`custom-provider` is valid; it is checked as
`custom_provider`).

Export names are additionally rejected if they are Python keywords:
`Python keyword is not an export name: <name>`. Soft keywords (`match`, `case`,
`type`) remain valid. The Rust grammar is stricter than Python's: a name like
`camelCase` fails the lowercase check even though Python would accept it.

### Plugin-name rules

A plugin name (the `plugins.<name>` key) must satisfy the contribution grammar
and must not be a Python keyword. These names are reserved and rejected with
`reserved plugin <name>`:

```
core host plugin rlm mcp python refresh inventory session revision
```

### Composition rules (checked at reconcile)

- Commands may not collide with the builtin slash-command inventory (names and
  aliases): `reserved command <name>`.
- Duplicate command names across active plugins: `duplicate command <name>`.
- Duplicate provider names across active plugins: `duplicate provider <name>`.
- Duplicate plugin names in the desired set: `duplicate plugin <name>`.

Hook names have no global uniqueness check. Multiple active plugins may declare
the same stage hook; each fires (see "Hooks"). A deferred job target hook name
must be unambiguous at enqueue time (see "Deferred jobs").

## 4. Exports

A unary export is callable from the Python kernel as
`await plugin.<plugin>.<export>(**kwargs)`.

Wiring:

1. The kernel bootstrap binds a `plugin` namespace only when the session kernel
   has a plugin host (a non-empty plugin session id and a `plugin.catalog`
   handler).
2. On the first user cell (and every later user cell) the kernel refreshes the
   catalog, then republishes `plugin` atomically.
3. `plugin.refresh()` re-fetches the catalog manually.
4. `plugin.inventory` lists descriptors; `plugin.session` and `plugin.revision`
   identify the snapshot.

The catalog carries only **exports**. Commands, hooks, context strategies, and
providers are not Python exports.

Callback contract:

```lua
exports = {
  { name = "greet", run = function(input, ctx)
      return "Hello, " .. tostring(input.name or "world") .. "!"
  end }
}
```

`input` is the kwargs object as JSON (an empty table `{}` with no arguments).
The returned JSON value is passed back unchanged.

What the kernel adapter supports today:

- **Unary exports work.**
- **Streaming exports do not.** A `mode="streaming"` export appears in
  `plugin.inventory`, but calling it raises
  `NotImplementedError("Python plugin exports do not support streaming yet")`.
  Updates are never faked into a unary result.
- A previously saved callable keeps its session and generation; the host remains
  authoritative for retirement, so a stale callable fails rather than silently
  retargeting a reload.

Names must be Python-visible: the Rust grammar plus the Python-keyword check in
section 3. `plugin.<name>` and `plugin.<name>.<export>` use attribute access, so
underscore-prefixed or non-identifier names never bind.

## 5. Commands

A command is invoked as `/<name> <args>`.

```lua
commands = {
  { name = "hello", run = function(input, ctx)
      return { args = input.args }
  end }
}
```

`input` is `{"args": "<trimmed remainder>"}`. The command result is serialized
with JSON and surfaced as text (the session result row); a table becomes JSON
text, a string becomes a JSON-quoted string.

Command names are reserved against the full builtin slash-command inventory,
including aliases. The reserved set is: `settings`, `model`, `effort`, `thinking`,
`fast`, `tier`, `export`, `import`, `share`, `copy`, `btw`, `side`, `name`,
`rename`, `session`, `system-prompt`, `logs`, `context`, `usage`, `changelog`,
`update`, `nightly`, `hotkeys`, `fork`, `clone`, `tree`, `login`, `logout`,
`mcp`, `plugins`, `new`, `clear`, `compact`, `goal`, `rlm-max-depth`, `heartbeat`,
`heartbeats`, `resume`, `refresh`, `reload`, `speed`, `quit`.

The daemon client supports **unary commands only**. Streaming commands are
excluded from the command inventory and invoking one fails with
`Streaming plugin commands are not supported by this client`. A streaming
command can be declared, but the standard client never runs it.

## 6. Hooks and deferred jobs

### Stage hooks

Stage hooks are declared under `hooks`. Each stage dispatches only its own hook
name, across all active plugins, in alphabetical plugin order. Hook names are
scoped to their plugin; they are not globally unique. A mutating stage may not
hold a turn indefinitely.

| Hook name | Dispatch | Payload | Contract |
|---|---|---|---|
| `tool_call` | before a tool runs | `{session, assistant_message_id, tool_call_id, tool_name, args}` | unary; return `{allow: bool, reason?: string}`. `allow=false` blocks the tool. Missing `allow` is a contract failure, never an allow. |
| `tool_result` | after a tool returns | `{session, assistant_message_id, tool_call_id, tool_name, args, result: {content, details, is_error}}` | unary; return `{content?, details?, is_error?, terminate?}`. Absent/null fields leave the executed result unchanged. |
| `compaction_settled` | after one compaction attempt | tagged `{"outcome":"ran","session","entry","instructions?"}` or `{"outcome":"skipped","session","entry","instructions?"}` | unary observe-only; failures never change the compaction result. |
| `turn_settled` | after a turn settles | `{stage:"turn_settled", session, message, tool_results}` | observe-only; 1 s timeout. |
| `context_contribution` | at each model call | `{stage:"context_contribution", recent_texts:[...]}` | return `{instructions: string}`; appended to the system prompt. |

Timeouts: `tool_call`/`tool_result` 2 s, `compaction_settled` and `turn_settled`
1 s. `tool_result` and `compaction_settled` treat a non-unary hook as an ignored
warning; `tool_call` treats a non-unary hook as an error. A failed hook in
`tool_result`, `compaction_settled`, `turn_settled`, or `context_contribution`
never fails the underlying operation.

These are the only implemented stage names. There is no model, stream, run,
session, subagent, or goal stage.

### Deferred jobs

A plugin can schedule a later invocation of one of its hooks via `ctx.call`:

```lua
return { hooks = { { name = "later", run = function(input)
    return { summary = "done" }
end } } }
```

- `ctx.call("jobs.enqueue", {hook="later", input={...}})` → `{"scheduled":true,"id":"<uuid>"}`.
  The `hook` name must resolve to exactly one active hook across plugins; an
  ambiguous name fails with `job hook name is ambiguous across plugins`.
- `ctx.call("jobs.status", {id=...})` → the job state.
- `ctx.call("jobs.cancel", {id=...})` → the job state after cancelling.

Job lifecycle: a job is created `queued`, waits for the turn to settle (idle and
the turn-activity probe not busy), then runs `running`, then records
`completed` (with `result`) or `failed` (with `error`). Execution captures the
session branch at enqueue; if the branch changes before execution the job fails
with `branch changed before job execution`. Jobs run against the generation that
admitted them, so a reload cannot retarget an in-flight job.

Ordering is not guaranteed across jobs. Cancellation uses a per-job token.

## 7. Context strategies and compactors

```lua
return {
  context_strategies = { { name = "view", context_data = "refs_v1", run = function(input) ... end } },
  compactors = { { name = "compact", context_data = "refs_v1", run = function(input) ... end } }
}
```

- `context_data` is `"json"` (default) or `"refs_v1"`.
  - `json` materializes full bodies into the callback. The control plane is
    bounded to 2 MiB of JSON.
  - `refs_v1` passes bounded, invocation-scoped references instead of bodies. The
    callback can return a message reference or a generated message array. The
    reference control plane is bounded to 512 KiB; spans are limited to 4096.
- Both kinds must be unary.

Built-ins are always active: `default_context/rolling` (the default strategy),
`standard_compaction/standard`, and `server_compaction/server`. The default
strategy reads `config.policy` (`"rolling"` or `"full"`) and
`config.compactors` (a dense array of `plugin/name` routes).

Strategy stages the engine sends:

| Stage | Extra fields | Expected return |
|---|---|---|
| `restore` | `archive` | `{accepted: boolean}` |
| `assemble` | `messages`, `archive`, `model`, `leaf` | `{messages: [...]}` |
| `assemble` + `phase:"model"` | `instructions`, `tools`, `output_tokens` | `{messages: [...]}` |
| `prepare` | `messages`, `entries`, `leaf` | `{policy: "rolling"|"full", compactors: [routes]}` |

Compactor stage:

| Stage | Extra fields | Expected return |
|---|---|---|
| `compact` | `messages`, `entries`, `leaf` | `{status: "decline"|"failure"|"fatal"|"cancelled"|"success"|"native", reason?, operation?, summary?, first_kept_entry_id?}` |

Selection: the effective `contextStrategy` setting (a `"plugin/name"` string in
the global settings `extra`) selects the strategy at reload. A session can pin a
strategy durably through the strategy-selection flow. `/reload` re-reads
`contextStrategy` unless a session pin exists.

## 8. Providers

A plugin can declare providers in two ways.

### Session-free facts (recommended for catalogs)

`providers` entries are also read by the ManifestCatalog as pure data. A fact
describes a provider (`name`, `url`, `protocol`, `auth`, `headers`, `defaults`,
`limits`, optional explicit `models`); the model registry turns it into a
provider and discovers models dynamically. Facts must be pure data — a function,
thread, or userdata in a fact fails with
`<path> must be pure data, found a function` (or the matching type). The one
exception is `catalog = function(ctx)`: the fact pass removes the callback
before the pure-data conversion and hands it to the registry, which owns the
request, cache, and validation around it. See
[provider facts](lua-provider-facts.md) and its catalog contract.

### Session-local streaming contribution (intercepts inference)

In the session host, a `providers` entry is a **streaming** callback whose `name`
matches `model.provider`. When a model call names that provider, the plugin
intercepts inference instead of the native transport.

```lua
providers = {
  { name = "my-provider", run = function(input, ctx)
      -- input: { request = "<lease id>", model = ..., context = ..., options = ... }
      -- ctx.emit(AssistantMessageEvent) ...
      -- return AssistantMessage (must agree with the terminal event)
  end }
}
```

The provider run callback receives `{request, model, context, options}` where
`options` carries `temperature`, `maxTokens`, `reasoning`, `sessionId`, and
`serviceTier`. Credentials and typed native input stay in Rust; the plugin can
delegate the invocation back to the native transport by opening the `request`
lease, or supply an explicit endpoint/credential to `native.inference.open`.

The contribution must be streaming. Emitted updates must be
`AssistantMessageEvent` JSON (`start`, `text_start`, `text_delta`, `text_end`,
`thinking_*`, `toolcall_*`, `done`, `error`). The stream must start before
updates, must not emit after the terminal event, and the final returned
`AssistantMessage` must agree with the terminal event.

Provider names are unique across active plugins.

## 9. Host capabilities

Inside a callback, `ctx.call(operation, input)` is an async JSON call. `ctx.emit`
is streaming-only.

### `session.info`

Returns `{"session": "<id>", "cwd": "<path>", "role": "root" | "child"}`.

### `native.*`

Delegated to the session inference/HTTP adapter.

| Operation | Input | Output | Notes |
|---|---|---|---|
| `native.inference.open` | `{request?, model?, apiKey?, serviceTier?, headers?, context?, options?{temperature,maxTokens,reasoning}}` | `{"handle":"<id>"}` | Lease path uses `request`; explicit path needs `model` and `context`. `request` is single-use. |
| `native.inference.next` | `{"handle":"<id>"}` | `{"event": AssistantMessageEvent}` or `{"event":null}` | Pull one event. |
| `native.inference.result` | `{"handle":"<id>"}` | AssistantMessage | Drains and returns the full result. |
| `native.inference.close` | `{"handle":"<id>"}` | `null` | |
| `native.http.open` | `{"url","method?","headers?","body?","format"}` | `{"handle","status","headers"}` | `format` is `"json"` or `"sse"`; method defaults to `POST`. |
| `native.http.next` | `{"handle":"<id>"}` | `{"event": ...}` | SSE frames are parsed; JSON bodies are parsed to `event`. |
| `native.http.close` | `{"handle":"<id>"}` | `null` | |

Native limits: 32 concurrent stream handles, 32 request leases, 8 MiB input
value, 1 MiB SSE frame, 64 MiB HTTP body. HTTP URLs must be http(s) without
embedded credentials; redirects and proxies are disabled; the client times out
after 120 s. Native inference with explicit target refuses discovery-based
authentication protocols (`bedrock-converse-stream`, `google-vertex`,
`azure-openai-responses`) unless a request lease is used.

### `jobs.*`

See "Deferred jobs": `jobs.enqueue`, `jobs.status`, `jobs.cancel`.

### Other namespaces

`optchat.*` is an internal optional builtin (registered only when the `optchat`
builtin is explicitly enabled) and is not part of the public plugin API. Any
unknown operation fails with `unsupported plugin capability: <operation>`.

### `ctx.emit`

`ctx.emit(value)` is an async function valid only in streaming callbacks. A unary
callback that calls it fails with `unary callbacks cannot emit`. Updates flow
through a 16-slot channel, so a producer that emits faster than the consumer
drains applies backpressure. Exactly one terminal result follows zero or more
updates.

### Cancellation

`ctx.call` is fenced by retirement, cancellation, and invocation closure. The
adapter future is dropped on cancellation or retirement, and the operation
returns a Lua error (`retired`, `cancelled`, or `invocation closed`). The
capability adapter must not block in `call` or retain authority after
cancellation.

## 10. Lifecycle and reload

- Reconcile is atomic for the whole desired set. A failure — invalid name,
  duplicate/reserved registration, chunk error, initialization budget — leaves
  the entire previous activation untouched.
- Unchanged `(name, source, config)` keeps the live generation and its Lua state.
  A changed source or config creates a new generation and retires the old one.
- Disable/remove retires the generation immediately. A disabled plugin's
  registrations vanish from the snapshot, but no saved data is deleted. This
  host never touches canonical history or persisted files.
- Generation identity is a UUID, never reused. Old descriptors never retarget a
  reload; invoking a stale descriptor fails with `Missing`. Results queued before
  retirement are fenced again at delivery (`Retired`).
- `/reload` re-reads global settings and reconciles. Explicit removals commit
  even when a replacement enabled source is invalid; the error then reads
  `disabled/removed plugins applied [...]; enabled replacements rejected: ...`.
- A later invalid enabled source cannot keep a disabled generation active.

Diagnostics: the last reload failure is available via `/plugins`
(`Plugin diagnostic: <error>`) and the prompt breakdown. A failed session-startup
activation logs `plugin activation failed; keeping ordinary session startup` and
keeps ordinary startup working.

## 11. Security and resource limits

Plugins are **trusted local code**. This is resource bounding, not a
hostile-code sandbox. The full safe standard library is present — `io`, `os`,
`load`, `print`, `dofile` — short of the `debug` library.

| Limit | Value |
|---|---|
| VM memory | 16 MiB |
| Source size | 1 MiB |
| Initialization instruction budget | 1,000,000 instructions (checked every 1,000) |
| Callback count per field | 128 dense entries |
| Provider fact bytes | 1 MiB per plugin |
| Provider fact depth | 32 (counting the provider entry as 0) |
| Catalog callback deadline | 60 s per refresh (checked every 10,000 instructions) |
| Streaming update channel | 16 slots |
| Native stream handles / request leases | 32 / 32 |

A runaway declaration (`while true do end`) fails with
`initialization instruction budget exceeded`. After initialization the hook is
replaced with a cooperative yield every 10,000 instructions, so even a pure Lua
busy loop in a callback yields for cancellation.

There are no ambient credentials, no ambient network, and no ambient discovery.
Network and inference are only reachable through the explicit capability
adapters in section 9. Provider facts cannot contain functions, except the
`catalog` callback, which the registry invokes itself with one origin-pinned
fetch adapter; see the
[catalog contract](lua-provider-facts.md).

## 12. Minimal plugin

`<agent-dir>/plugins/hello.lua`:

```lua
return {
    exports = {
        {name = "greet", description = "Return a greeting", run = function(input, ctx)
            return (config.prefix or "Hello") .. ", " .. tostring(input.name or "world") .. "!"
        end}
    },
    commands = {
        {name = "hello", description = "Say hello", run = function(input, ctx)
            return {args = input.args, greeting = "hello from /hello"}
        end}
    }
}
```

`<agent-dir>/settings.json`:

```json
{
  "plugins": {
    "hello": {
      "enabled": true,
      "path": "plugins/hello.lua",
      "config": { "prefix": "Hi" }
    }
  }
}
```

Then run `/reload`.

- Kernel: `await plugin.hello.greet(name="Ada")` returns `"Hi, Ada!"`.
- Command: `/hello one two` returns the text
  `{"args":"one two","greeting":"hello from /hello"}`.

This matches the contract exercised by `crates/pa-core/src/plugins/fixtures/counter.lua`
and the plugin host tests: a unary export takes `(input, ctx)` and returns JSON;
a command takes `(input, ctx)` with `input.args` and returns JSON, surfaced as
text.

## 13. Debugging

- `/plugins` shows the active unary command inventory plus any
  `Plugin diagnostic: <error>` from the last reload.
- `/reload` prints `Plugin reload failed: <error>` on failure and keeps the last
  good inventory.
- `wv model list` prints `Warning: errors loading models.json:` followed by the error; provider fact errors are folded into that message.
- Session startup logs `plugin activation failed; keeping ordinary session startup`
  when activation fails without failing the session.

Common declaration errors:

| Symptom | Cause |
|---|---|
| `unknown declaration field <key>` | Unknown top-level or entry field. |
| `<field> declarations must be dense arrays` | Array index gap (Lua tables start at 1). |
| `declarations must be dense arrays of at most 128 callbacks` | Index 0 or >128. |
| `reserved command <name>` | Command collides with a builtin slash command. |
| `duplicate command <name>` / `duplicate provider <name>` | Same name in two active plugins. |
| `invalid name "<name>"` | Name grammar violation. |
| `reserved plugin <name>` | Reserved plugin name. |
| `Python keyword is not an export name: <name>` | Export named a Python keyword. |
| `plugin <name>: read <path>: ...` | Missing/unreadable source file. |
| `plugin <name> config must be an object` | `config` is not an object. |
| `plugins must be an object of {enabled?, path?, config?} entries` | The global `plugins` map did not match the entry shape. |
| `plugin <name> needs an explicit path` | File plugin enabled without `path`. |
| `plugin <name>: source exceeds 1 MiB` | Source too large. |
| `initialization instruction budget exceeded` | Busy loop during declaration. |

## 14. Related documents

- [Provider facts](lua-provider-facts.md) — the pure-data provider form, the
  model-registry mapping, and a minimal keyless local provider fact.
