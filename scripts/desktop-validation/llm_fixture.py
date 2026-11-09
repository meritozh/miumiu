#!/usr/bin/env python3
"""Isolated, scripted OpenAI-compatible chat-completions SSE fixture.

This stands in for the paid upstream LLM endpoint. It speaks the exact wire
dialect that MiuMiu's `openrouter` provider (rig OpenAI client) dials:

    POST {baseUrl}/chat/completions
    -> text/event-stream, `data: {chat.completion.chunk}\n\n` frames, ending
       with `data: [DONE]\n\n`.

It is deliberately minimal (stdlib only, no pip deps) and scriptable: each
incoming request is matched to a Behavior by a monotonic call counter, so a
test can say "the 3rd chat call should return HTTP 500", "the 5th should
stream slowly then half-close", etc.

The fixture NEVER calls out to the network. It binds 127.0.0.1 only. It does
not know anything about MiuMiu sessions; it just emulates upstream LLM
behavior. MiuMiu cancels an in-flight turn by aborting its own HTTP request
to this server, which is exactly the production cancel path.
"""

from __future__ import annotations

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import List, Optional


# Per-call behavior. Order matters: the Nth chat/completions request uses the
# Nth entry (0-indexed); an out-of-range index falls back to `default_behavior`.
class Behavior:
    NORMAL = "normal"          # stream a fixed payload, then [DONE]
    LONG = "long"              # stream a large Chinese/English payload slowly
    SLOW = "slow"              # normal content but with long inter-chunk delay (for cancel)
    HTTP_500 = "http_500"      # reply 500 plain text, then close
    HALF_CLOSE = "half_close"  # one delta frame, then drop the TCP connection
    EMPTY = "empty"            # immediately [DONE] with no content deltas
    TOOL = "tool"              # emit one tool_call chunk, then stop


def _chunk(content: str) -> str:
    return json.dumps({
        "id": "chatcmpl-fixture",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "test-model",
        "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": None}],
    }, ensure_ascii=False)


def _finish(reason: str) -> str:
    return json.dumps({"id": "chatcmpl-fixture", "object": "chat.completion.chunk", "created": 0,
                       "model": "test-model", "choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})


def _usage() -> str:
    return json.dumps({"id": "chatcmpl-fixture", "object": "chat.completion.chunk", "created": 0,
                       "model": "test-model", "choices": [], "usage": {"prompt_tokens": 11,
                       "completion_tokens": 7, "total_tokens": 18, "prompt_tokens_details": {"cached_tokens": 3}}})


class FixtureState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.behaviors: List[str] = []
        self.slow_delay = 0.6
        self.default_behavior: str = Behavior.NORMAL
        self.call_count = 0
        self.requests: List[dict] = []  # captured (path, body_len, model)

    def set_script(self, behaviors: List[str], default: str = Behavior.NORMAL) -> None:
        with self.lock:
            self.behaviors = list(behaviors)
            self.default_behavior = default
            self.call_count = 0
            self.requests.clear()

    def next_behavior(self) -> str:
        with self.lock:
            idx = self.call_count
            self.call_count += 1
            if idx < len(self.behaviors):
                return self.behaviors[idx]
            return self.default_behavior

    def record(self, path: str, body_len: int, model: Optional[str]) -> None:
        with self.lock:
            self.requests.append({"path": path, "body_len": body_len, "model": model})

    def snapshot(self) -> dict:
        with self.lock:
            return {
                "call_count": self.call_count,
                "behaviors": list(self.behaviors),
                "requests": list(self.requests),
            }


# A multi-line Chinese + code payload used by the "long message scroll" test.
# Sized well above the 2000-char acceptance threshold even after chunking.
_LONG_PARAS = [
    "这是一段用于验收长消息滚动的中文回复，包含多段落、空行与代码块，" * 6,
    "它会被拆成很多小 chunk 流式下发，用来验证 transcript 的增量渲染与滚动高度。" * 6,
    "```python",
    "def main():",
    "    print(\"你好，世界\")",
    "    for i in range(80):",
    "        print(f\"line {i}: 第{i}行内容，用于撑高 transcript。\")",
    "```",
    "English interleaved with Chinese to verify wide-char line wrapping. " * 10,
    "结尾。",
]
LONG_PAYLOAD = "\n".join(_LONG_PARAS)


def _normal_frames() -> List[str]:
    return [
        _chunk("你好"),
        _chunk("，"),
        _chunk("这是多行回复：\n第二行\n第三行。"),
    ]


def _long_frames() -> List[str]:
    # Split the long payload into ~20 small chunks so streaming is observable.
    step = max(1, len(LONG_PAYLOAD) // 20)
    return [_chunk(LONG_PAYLOAD[i:i + step]) for i in range(0, len(LONG_PAYLOAD), step)]


def _tool_frames() -> List[str]:
    return [
        json.dumps({
            "id": "chatcmpl-fixture",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_fx_1",
                    "type": "function",
                    "function": {"name": "read", "arguments": "{\"path\":\".\"}"},
                }]},
                "finish_reason": None,
            }],
        }),
    ]


class _Handler(BaseHTTPRequestHandler):
    # Mute default access logging; the harness prints its own summary.
    def log_message(self, fmt, *args):  # noqa: D401, N802
        return

    def _send_sse_headers(self, total: int) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.send_header("Content-Length", str(total))
        self.end_headers()

    def do_POST(self):  # noqa: N802
        try:
            self._reply()
        except (BrokenPipeError, ConnectionResetError):
            # An acknowledged cancellation deliberately disconnects the upstream.
            return

    def _reply(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        body = self.rfile.read(length) if length else b""
        model = None
        try:
            parsed = json.loads(body.decode("utf-8")) if body else {}
            model = parsed.get("model")
        except Exception:
            parsed = {}

        state: FixtureState = self.server.state  # type: ignore[attr-defined]
        state.record(self.path, length, model)
        behavior = state.next_behavior()

        if not self.path.endswith("/chat/completions"):
            self.send_response(404)
            self.end_headers()
            self.wfile.write(b"not found")
            return

        if behavior == Behavior.HTTP_500:
            body = b"upstream exploded (fixture 500)"
            self.send_response(500)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        # Build the SSE body we would send in total, then stream it chunk by
        # chunk. We must know total length up front because BaseHTTPRequestHandler
        # with Connection: close can use Content-Length; for streaming we omit
        # content-length and just write + flush.
        if behavior == Behavior.EMPTY:
            frames: List[str] = []
        elif behavior == Behavior.TOOL:
            frames = _tool_frames()
        elif behavior == Behavior.LONG:
            frames = _long_frames()
        else:
            frames = _normal_frames()

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        def write_frame(payload: str) -> None:
            self.wfile.write(f"data: {payload}\n\n".encode("utf-8"))
            self.wfile.flush()

        for frame in frames:
            write_frame(frame)
            # SLOW: give the client a window to fire /cancel mid-stream.
            if behavior == Behavior.SLOW:
                time.sleep(state.slow_delay)

        if behavior == Behavior.HALF_CLOSE:
            # One partial delta, then drop the socket without [DONE] or a
            # terminal event. rig surfaces this as a stream error.
            return

        # Terminal usage chunk + [DONE].
        write_frame(_finish("tool_calls" if behavior == Behavior.TOOL else "stop"))
        write_frame(_usage())
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


class LlmFixture:
    """Owns a ThreadingHTTPServer on an ephemeral 127.0.0.1 port."""

    def __init__(self) -> None:
        self.state = FixtureState()
        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self._httpd.state = self.state  # type: ignore[attr-defined]
        self._thread = threading.Thread(
            target=self._httpd.serve_forever, daemon=True
        )

    @property
    def port(self) -> int:
        return self._httpd.server_address[1]

    @property
    def base_url(self) -> str:
        # rig OpenAI client appends /chat/completions to this.
        return f"http://127.0.0.1:{self.port}/v1"

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        try:
            self._httpd.shutdown()
            self._httpd.server_close()
        except Exception:
            pass

    def set_script(self, behaviors: List[str], default: str = Behavior.NORMAL) -> None:
        self.state.set_script(behaviors, default)

    def stats(self) -> dict:
        return self.state.snapshot()
