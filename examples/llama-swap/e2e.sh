#!/usr/bin/env bash
set -euo pipefail

# Build/real end-to-end harness for the llama-swap Lua plugin extension.
# Proves that a real built `wv` loads the plugin, discovers models from the
# fake server, and completes a chat request through it.

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
EXAMPLES_DIR="${REPO}/examples/llama-swap"
PLUGIN_DEFAULT="${REPO}/docs/plugins/llama-swap.lua"

PLUGIN="${PLUGIN_DEFAULT}"
BINARY=""
KEEP=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --plugin)
      PLUGIN="$2"; shift 2 ;;
    --binary)
      BINARY="$2"; shift 2 ;;
    --keep)
      KEEP=1; shift ;;
    *)
      echo "Unknown option: $1" >&2
      echo "Usage: $0 [--plugin <path>] [--binary <path>] [--keep]" >&2
      exit 1 ;;
  esac
done

if [[ ! -f "${PLUGIN}" ]]; then
  echo "Plugin not found: ${PLUGIN}" >&2
  exit 1
fi

# Verify the plugin does not hardcode the dynamic model IDs.
for id in dynamic-alpha dynamic-beta; do
  if grep -q "${id}" "${PLUGIN}"; then
    echo "FAIL: plugin hardcodes model id ${id}" >&2
    exit 1
  fi
done

# Build wv if no explicit binary was supplied.
if [[ -z "${BINARY}" ]]; then
  echo "==> Building wv (CARGO_TARGET_DIR=/tmp/weave-target CARGO_BUILD_JOBS=8 cargo build -p pa-cli --bin wv)"
  (cd "${REPO}" && CARGO_TARGET_DIR=/tmp/weave-target CARGO_BUILD_JOBS=8 cargo build -p pa-cli --bin wv)
  BINARY="/tmp/weave-target/debug/wv"
fi

if [[ ! -x "${BINARY}" ]]; then
  echo "Binary not executable: ${BINARY}" >&2
  exit 1
fi

echo "==> Binary: ${BINARY}"
echo "==> Plugin: ${PLUGIN}"

# Create a fresh temporary agent directory.
AGENT_DIR="$(mktemp -d -t weave-lua-e2e-agent-XXXXXX)"
mkdir -p "${AGENT_DIR}/plugins"

cleanup() {
  if [[ "${KEEP}" -eq 0 ]]; then
    if [[ -n "${SERVER_PID:-}" ]]; then
      kill "${SERVER_PID}" 2>/dev/null || true
      wait "${SERVER_PID}" 2>/dev/null || true
    fi
    [[ -n "${SERVER_OUT:-}" ]] && rm -f "${SERVER_OUT}"
    rm -rf "${AGENT_DIR}"
  fi
}
trap cleanup EXIT

# Copy the plugin into the agent dir (global plugins resolve against agent dir).
cp "${PLUGIN}" "${AGENT_DIR}/plugins/llama-swap.lua"

# Write global settings.json with the llama-swap plugin entry.
# The fake server URL will be injected via the plugin config base_url.
cat > "${AGENT_DIR}/settings.json" <<EOF
{
  "plugins": {
    "llama_swap": {
      "enabled": true,
      "path": "plugins/llama-swap.lua",
      "config": {
        "base_url": "http://127.0.0.1:__PORT__/v1"
      }
    }
  }
}
EOF

# Start the fake server on a free port and capture the chosen port.
SERVER_LOG="${AGENT_DIR}/server.log"
SERVER_PID=""
PORT=""

echo "==> Starting fake llama-swap server"
# Use a short Python helper to atomically pick a free port and start the server.
SERVER_OUT="$(mktemp -t weave-lua-e2e-server-XXXXXX)"
python3 "${EXAMPLES_DIR}/fake_server.py" \
  --port 0 \
  --models dynamic-alpha dynamic-beta \
  --log "${SERVER_LOG}" \
  > "${SERVER_OUT}" &
SERVER_PID=$!

# Read the printed port.
for _ in {1..50}; do
  if [[ -s "${SERVER_OUT}" ]]; then
    PORT="$(head -n1 "${SERVER_OUT}")"
    break
  fi
  sleep 0.1
done

if [[ -z "${PORT}" ]]; then
  echo "FAIL: fake server did not report a port" >&2
  wait "${SERVER_PID}" || true
  cat "${SERVER_LOG}" >&2 || true
  exit 1
fi

echo "==> Fake server listening on 127.0.0.1:${PORT} (pid ${SERVER_PID})"

# Patch settings.json with the actual port.
sed -i "s|__PORT__|${PORT}|g" "${AGENT_DIR}/settings.json"

# Export agent dir so wv uses our fresh settings.
export PRIME_AGENT_CODING_AGENT_DIR="${AGENT_DIR}"

echo "==> Running: wv model list"
MODEL_LIST_OUT="${AGENT_DIR}/model-list.out"
"${BINARY}" model list > "${MODEL_LIST_OUT}" 2>&1 || {
  echo "FAIL: wv model list exited non-zero" >&2
  cat "${MODEL_LIST_OUT}" >&2
  cat "${SERVER_LOG}" >&2
  exit 1
}

echo "==> Model list output:"
cat "${MODEL_LIST_OUT}"

if ! grep -q "llama-swap" "${MODEL_LIST_OUT}"; then
  echo "FAIL: provider llama-swap not in model list" >&2
  cat "${MODEL_LIST_OUT}" >&2
  cat "${SERVER_LOG}" >&2
  exit 1
fi

for id in dynamic-alpha dynamic-beta; do
  if ! grep -q "${id}" "${MODEL_LIST_OUT}"; then
    echo "FAIL: model ${id} not discovered" >&2
    cat "${MODEL_LIST_OUT}" >&2
    cat "${SERVER_LOG}" >&2
    exit 1
  fi
done

echo "==> Running: wv --print --model llama-swap/dynamic-alpha 'hello'"
PRINT_OUT="${AGENT_DIR}/print.out"
"${BINARY}" --print --model llama-swap/dynamic-alpha hello > "${PRINT_OUT}" 2>&1 || {
  echo "FAIL: wv --print exited non-zero" >&2
  cat "${PRINT_OUT}" >&2
  cat "${SERVER_LOG}" >&2
  exit 1
}

echo "==> Print output:"
cat "${PRINT_OUT}"

EXPECTED_TEXT="Hello from llama-swap! Model=dynamic-alpha. You said: 'hello'"
if ! grep -qF "${EXPECTED_TEXT}" "${PRINT_OUT}"; then
  echo "FAIL: expected assistant text not found in print output" >&2
  echo "Expected: ${EXPECTED_TEXT}" >&2
  cat "${PRINT_OUT}" >&2
  cat "${SERVER_LOG}" >&2
  exit 1
fi

echo "==> Server log:"
cat "${SERVER_LOG}"

if ! grep -q "GET /v1/models" "${SERVER_LOG}"; then
  echo "FAIL: server did not log GET /v1/models" >&2
  exit 1
fi

if ! grep -q "GET /v1/models auth=absent" "${SERVER_LOG}"; then
  echo "FAIL: discovery request carried an Authorization header" >&2
  cat "${SERVER_LOG}" >&2
  exit 1
fi

if ! grep -q "POST /v1/chat/completions auth=absent" "${SERVER_LOG}"; then
  echo "FAIL: completion request carried an Authorization header" >&2
  cat "${SERVER_LOG}" >&2
  exit 1
fi

# Copy evidence outside the temporary agent dir before cleanup removes it.
EVIDENCE="${TMPDIR:-/tmp}/weave-llama-swap-evidence"
mkdir -p "${EVIDENCE}"
cp "${MODEL_LIST_OUT}" "${EVIDENCE}/model-list.out"
cp "${PRINT_OUT}" "${EVIDENCE}/print.out"
cp "${SERVER_LOG}" "${EVIDENCE}/server.log"
cp "${AGENT_DIR}/settings.json" "${EVIDENCE}/settings.json"

echo ""
echo "================================================================="
echo "PASS: llama-swap e2e proof complete"
echo "  binary:  ${BINARY}"
echo "  plugin:  ${PLUGIN}"
echo "  agent:   ${AGENT_DIR}"
echo "  server:  http://127.0.0.1:${PORT}"
echo "  evidence: ${EVIDENCE}/"
echo "================================================================="
