#!/usr/bin/env python3
"""Deterministic fake llama-swap OpenAI-compatible server.

Python 3 stdlib only. Serves:
  GET  /v1/models      -> OpenAI-style model list
  POST /v1/chat/completions -> non-streaming JSON or SSE streaming echo

Model IDs come from CLI args or LLAMA_SWAP_MODELS env (defaults: dynamic-alpha, dynamic-beta).
Logs every request to --log or LLAMA_SWAP_LOG (defaults to stderr if unset).
Binds 127.0.0.1 on the configured port (0 picks a free port) and prints the port.
"""

import argparse
import json
import os
import signal
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import urlparse


def parse_args():
    parser = argparse.ArgumentParser(description="Fake llama-swap OpenAI server")
    parser.add_argument("--port", type=int, default=int(os.environ.get("LLAMA_SWAP_PORT", "0")),
                        help="Port to bind (0 for ephemeral)")
    parser.add_argument("--models", nargs="*",
                        default=os.environ.get("LLAMA_SWAP_MODELS", "dynamic-alpha,dynamic-beta").split(","),
                        help="Model IDs to advertise")
    parser.add_argument("--log", default=os.environ.get("LLAMA_SWAP_LOG"),
                        help="Path to request log file")
    parser.add_argument("--owned-by", default=os.environ.get("LLAMA_SWAP_OWNED_BY", "llama-swap-fake"),
                        help="Value for owned_by field")
    return parser.parse_args()


ARGS = None


def log_line(text):
    ts = time.strftime("%Y-%m-%dT%H:%M:%S%z", time.localtime())
    line = f"{ts} {text}"
    if ARGS and ARGS.log:
        with open(ARGS.log, "a", encoding="utf-8") as f:
            f.write(line + "\n")
    else:
        print(line, file=sys.stderr)


def model_list():
    now = int(time.time())
    return {
        "object": "list",
        "data": [
            {
                "id": mid.strip(),
                "object": "model",
                "created": now,
                "owned_by": ARGS.owned_by,
            }
            for mid in ARGS.models if mid.strip()
        ],
    }


def flatten_content(content) -> str:
    """Flatten OpenAI chat content (string or list of content blocks)."""
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = []
        for block in content:
            if isinstance(block, dict) and block.get("type") == "text":
                parts.append(block.get("text", ""))
        return "".join(parts)
    return str(content)


def header_summary(headers) -> str:
    return "auth=present" if headers.get("Authorization") else "auth=absent"


def summarize_body(body: bytes) -> str:
    if not body:
        return "<empty>"
    try:
        data = json.loads(body.decode("utf-8"))
        messages = data.get("messages", [])
        user_texts = [
            flatten_content(msg.get("content", ""))
            for msg in messages
            if isinstance(msg, dict) and msg.get("role") == "user"
        ]
        last_user = user_texts[-1] if user_texts else ""
        return (
            f"model={data.get('model', '?')} "
            f"messages={len(messages)} "
            f"last_user={last_user!r} "
            f"stream={data.get('stream', False)}"
        )
    except Exception:
        return body.decode("utf-8", errors="replace")[:200]


def make_echo_content(request_body: dict) -> str:
    messages = request_body.get("messages", [])
    user_texts = [
        flatten_content(msg.get("content", ""))
        for msg in messages
        if isinstance(msg, dict) and msg.get("role") == "user"
    ]
    last_user = user_texts[-1] if user_texts else ""
    model = request_body.get("model", "unknown")
    return f"Hello from llama-swap! Model={model}. You said: {last_user!r}"


def non_streaming_response(request_body: dict):
    content = make_echo_content(request_body)
    return {
        "id": "chatcmpl-fake-llama-swap",
        "object": "chat.completion",
        "created": int(time.time()),
        "model": request_body.get("model", "unknown"),
        "choices": [
            {
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop",
            }
        ],
        "usage": {"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30},
    }


def streaming_chunks(request_body: dict):
    content = make_echo_content(request_body)
    model = request_body.get("model", "unknown")
    words = content.split(" ")
    for i, word in enumerate(words):
        chunk = {
            "id": "chatcmpl-fake-llama-swap",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "delta": {"role": "assistant", "content": word + (" " if i + 1 < len(words) else "")},
                    "finish_reason": None,
                }
            ],
        }
        yield f"data: {json.dumps(chunk)}\n\n"
    final = {
        "id": "chatcmpl-fake-llama-swap",
        "object": "chat.completion.chunk",
        "created": int(time.time()),
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
    }
    yield f"data: {json.dumps(final)}\n\n"
    yield "data: [DONE]\n\n"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        # Silence default access log; we log explicitly.
        pass

    def _send_json(self, status, obj):
        body = json.dumps(obj).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _send_sse(self, status, generator):
        self.send_response(status)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        for part in generator:
            self.wfile.write(part.encode("utf-8"))
            self.wfile.flush()

    def do_GET(self):
        parsed = urlparse(self.path)
        log_line(f"GET {parsed.path} {header_summary(self.headers)}")
        if parsed.path == "/v1/models":
            self._send_json(200, model_list())
        else:
            self._send_json(404, {"error": "not found"})

    def do_POST(self):
        parsed = urlparse(self.path)
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length) if length > 0 else b""
        summary = summarize_body(body)
        log_line(f"POST {parsed.path} {header_summary(self.headers)} body={summary}")

        if parsed.path != "/v1/chat/completions":
            self._send_json(404, {"error": "not found"})
            return

        try:
            request_body = json.loads(body.decode("utf-8"))
        except Exception as exc:
            self._send_json(400, {"error": f"bad json: {exc}"})
            return

        if request_body.get("stream"):
            self._send_sse(200, streaming_chunks(request_body))
        else:
            self._send_json(200, non_streaming_response(request_body))


def main():
    global ARGS
    ARGS = parse_args()
    # Clean empty model IDs from trailing commas / bad split.
    ARGS.models = [m.strip() for m in ARGS.models if m.strip()]

    server = HTTPServer(("127.0.0.1", ARGS.port), Handler)
    port = server.server_address[1]
    log_line(f"LISTEN {port}")
    print(port, flush=True)

    def handle_signal(signum, frame):
        # `server.shutdown()` must be called from a thread other than the one
        # running `serve_forever()`, so run it on a short-lived daemon thread.
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, handle_signal)
    signal.signal(signal.SIGINT, handle_signal)

    try:
        server.serve_forever()
    finally:
        server.server_close()
        log_line("SHUTDOWN")


if __name__ == "__main__":
    main()
