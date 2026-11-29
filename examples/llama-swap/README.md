# llama-swap end-to-end proof

This directory contains a deterministic fake `llama-swap` server and a harness
that proves a real built `wv` can load the Lua provider plugin, discover models
dynamically, and complete a chat request through it.

## Files

- `fake_server.py` — Python 3 stdlib fake OpenAI-compatible server. Serves
  `GET /v1/models` and `POST /v1/chat/completions` (non-streaming and SSE
  streaming). Model IDs are supplied at startup; defaults are `dynamic-alpha`
  and `dynamic-beta`.
- `e2e.sh` — builds `wv` unless `--binary` is given, starts the fake server in a fresh temporary agent dir,
  runs `wv model list`, then `wv --print --model llama-swap/dynamic-alpha hello`,
  and asserts that both dynamic model IDs appear and that the assistant echo is
  returned.
- `README.md` — this file.

## Usage

```bash
./examples/llama-swap/e2e.sh
```

With an already-built binary and a custom plugin path:

```bash
./examples/llama-swap/e2e.sh --binary /tmp/weave-target/debug/wv --plugin docs/plugins/llama-swap.lua
```

Use `--keep` to leave the temporary agent directory, the fake server process,
and its log behind for inspection. Evidence is copied to
`${TMPDIR:-/tmp}/weave-llama-swap-evidence` before cleanup.

## What the proof covers

1. The `llama-swap` Lua plugin is loaded from the agent directory.
2. The plugin declares a keyless OpenAI provider pointing at the fake server.
3. `wv model list` fetches `/v1/models` from the fake server and shows
   `llama-swap/dynamic-alpha` and `llama-swap/dynamic-beta`.
4. The plugin file itself does not contain the model IDs (they exist only on
   the fake server).
5. `wv --print --model llama-swap/dynamic-alpha hello` sends a chat completion
   request to the fake server and prints the deterministic assistant echo.
6. The fake server log records the discovery GET and the completion POST, and
   shows that neither request carries an `Authorization` header.
