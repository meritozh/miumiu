#!/usr/bin/env python3
"""Minimal, faithful re-implementation of the DaemonClient HTTP surface.

This is NOT a UI harness and NOT a mock. It speaks the exact production HTTP
protocol that `src/daemon/client.rs::DaemonClient` speaks:

  * Header `x-miumiu-api-version: 2` on every controlled request.
  * Header `x-miumiu-memory-capability: <capability file content>` on every
    request except GET /health.
  * POST /chat returns `text/event-stream`; the response carries the request
    id in the `x-miumiu-request-id` header.
  * POST /chat/{sessionId}/cancel requires that same request id header and
    returns 202 with `{ok, sessionId, status}`.

We deliberately re-derive these wire rules from source rather than reuse a
Python SDK, so the acceptance suite exercises the real boundary the desktop
window will also hit.
"""

from __future__ import annotations

import json
import socket
import time
import uuid
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from typing import Dict, Iterator, List, Optional, Tuple

API_VERSION = "2"
HDR_API_VERSION = "x-miumiu-api-version"
HDR_REQUEST_ID = "x-miumiu-request-id"
HDR_CAPABILITY = "x-miumiu-memory-capability"


class DaemonError(RuntimeError):
    def __init__(self, status: int, body: str):
        super().__init__(f"daemon HTTP {status}: {body}")
        self.status = status
        self.body = body


@dataclass
class ChatStream:
    """A live /chat SSE response. Iterate `events` to consume."""
    request_id: str
    raw: object  # urllib.response.addinfourl
    _events: List[Tuple[str, str]] = field(default_factory=list)

    def events(self) -> Iterator[Tuple[str, str]]:
        """Yield (event_name, data) tuples until the stream ends.

        Frames are split on a blank line (\\n\\n). Within a frame we track the
        last-seen `event:` line and the concatenated `data:` lines — matching
        the Rust `sse_fields` helper in client.rs.
        """
        event_name = ""
        lines = []
        while True:
            line = self.raw.readline()
            if not line:
                return
            line = line.decode("utf-8").rstrip("\r\n")
            if not line:
                if event_name and lines:
                    yield event_name, "\n".join(lines)
                event_name, lines = "", []
            elif line.startswith("event:"):
                event_name = line[6:].lstrip(" ")
            elif line.startswith("data:"):
                data = line[5:]
                lines.append(data[1:] if data.startswith(" ") else data)


class DaemonClient:
    def __init__(self, base_url: str, capability: Optional[str]):
        self.base_url = base_url.rstrip("/")
        self.capability = capability

    # ---- low level -------------------------------------------------------
    def _headers(self, extra: Optional[Dict[str, str]] = None, *, controlled: bool = True) -> Dict[str, str]:
        h = {"Accept": "application/json"}
        if controlled:
            h[HDR_API_VERSION] = API_VERSION
            if self.capability:
                h[HDR_CAPABILITY] = self.capability
        if extra:
            h.update(extra)
        return h

    def _request(self, method: str, path: str, body: Optional[dict] = None,
                 extra_headers: Optional[Dict[str, str]] = None,
                 *, controlled: bool = True, timeout: float = 30.0):
        url = f"{self.base_url}{path}"
        data = None
        headers = self._headers(extra_headers, controlled=controlled)
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, method=method, headers=headers)
        try:
            return urllib.request.urlopen(req, timeout=timeout)
        except urllib.error.HTTPError as e:
            text = e.read().decode("utf-8", errors="replace")
            raise DaemonError(e.code, text) from None

    def _json(self, method: str, path: str, body: Optional[dict] = None,
              extra_headers: Optional[Dict[str, str]] = None) -> dict:
        resp = self._request(method, path, body, extra_headers)
        raw = resp.read().decode("utf-8", errors="replace")
        return json.loads(raw) if raw else {}

    # ---- control plane ---------------------------------------------------
    def health(self) -> dict:
        # /health is the one unauthenticated endpoint.
        raw = self._request("GET", "/health", controlled=False).read()
        return json.loads(raw)

    def bootstrap(self) -> dict:
        return self._json("GET", "/v1/bootstrap")

    def new_session(self) -> str:
        out = self._json("POST", "/chat/new", body={})
        sid = out.get("sessionId")
        if not sid:
            raise DaemonError(0, f"missing sessionId in {out}")
        return sid

    def session(self, session_id: str, cursor: Optional[str] = None) -> dict:
        path = f"/v1/sessions/{session_id}"
        if cursor:
            path += f"?cursor={cursor}"
        return self._json("GET", path)

    def clear_session(self, session_id: str) -> None:
        self._json("POST", f"/v1/sessions/{session_id}/clear", body={})

    # ---- chat plane ------------------------------------------------------
    def chat(self, session_id: str, message: str) -> ChatStream:
        message_id = str(uuid.uuid4())
        body = {
            "messageId": message_id,
            "sessionId": session_id,
            "message": message,
            "canonicalMessage": message,
            "modelMessage": message,
        }
        resp = self._request("POST", "/chat", body=body, timeout=60.0)
        rid = resp.headers.get(HDR_REQUEST_ID)
        if resp.headers.get("x-miumiu-message-id") != message_id:
            raise DaemonError(0, "daemon did not acknowledge the submitted messageId")
        if not rid:
            raise DaemonError(0, "chat response missing x-miumiu-request-id")
        return ChatStream(request_id=rid, raw=resp)

    def cancel(self, session_id: str, request_id: str) -> dict:
        return self._json(
            "POST",
            f"/chat/{session_id}/cancel",
            body={},
            extra_headers={HDR_REQUEST_ID: request_id},
        )

    def set_chat_route(self, provider: str, model: str) -> dict:
        return self._json(
            "POST",
            "/v1/models/chat-route",
            body={"provider": provider, "model": model},
        )

    # ---- memory / context / tools / catalog -----------------------------
    def working_context(self, session: str, run: str):
        return self._json("GET", f"/v1/sessions/{session}/runs/{run}/working-context")

    def recall(self, query: str):
        request_id = str(uuid.uuid4())
        envelope = self._json("POST", "/memory/operator", {"apiVersion": "miumiu.memory-operator.v1",
             "operation": "recall", "requestId": request_id, "arguments": {"query": query, "limit": 20}})
        if envelope.get("requestId") != request_id or not envelope.get("ok"):
            raise AssertionError("memory operator did not acknowledge the recall request")
        return envelope

    def memory_search(self, q: str, limit: int = 5) -> dict:
        return self._json("GET", f"/memory/search?q={urllib.parse.quote(q)}&limit={limit}")

    def context_read(self, session_id: str) -> dict:
        # ContextReadRequest is a tagged enum; the history variant wire shape
        # is {"command":"history","session":...,"after":0,"limit":100}.
        return self._json(
            "POST",
            "/context/read",
            body={"command": "history", "session": session_id,
                  "after": 0, "limit": 100},
        )

    def context_source_text(self, session_id: str, sequence: int = 0,
                            offset: int = 0, limit: int = 4096) -> dict:
        return self._json(
            "POST",
            "/context/source-text",
            body={"session": session_id, "sequence": sequence,
                  "offset": offset, "limit": limit},
        )

    def tool_call(self, tool_call_id: str) -> dict:
        return self._json("GET", f"/v1/tools/calls/{tool_call_id}")

    def catalog(self) -> dict:
        return self._json("GET", "/v1/catalog")


def wait_for_health(base_url: str, timeout: float = 45.0) -> dict:
    """Poll GET /health until 200. Returns the parsed health body."""
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            raw = urllib.request.urlopen(f"{base_url}/health", timeout=1.0).read()
            return json.loads(raw)
        except Exception as e:  # noqa: BLE001
            last = e
            time.sleep(0.25)
    raise TimeoutError(f"daemon at {base_url} did not become healthy: {last}")


def read_capability_file(path: str) -> Optional[str]:
    import os
    try:
        with open(path, "r", encoding="utf-8") as f:
            return f.read().strip() or None
    except OSError:
        return None


def wait_for_capability(path: str, timeout: float = 30.0) -> str:
    deadline = time.time() + timeout
    while time.time() < deadline:
        cap = read_capability_file(path)
        if cap:
            return cap
        time.sleep(0.2)
    raise TimeoutError(f"capability file did not appear at {path}")
