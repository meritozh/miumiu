#!/usr/bin/env python3
"""Acceptance scenarios for the native-desktop refactor.

Each scenario drives the *real* daemon over the production DaemonClient HTTP
surface. Nothing here touches GPUI; the GPUI-window assertions (visual layout,
keyboard focus, pixel scroll) are documented in README.md and run later with
the built `miumiu-desktop` binary + the macOS GUI automation skill.

Conventions:
  * Each `sXX_*` function takes a Harness and returns None on success, or
    raises AssertionError / DaemonError on failure.
  * We talk to 127.0.0.1 only. The LLM upstream is the in-process fixture.
"""

from __future__ import annotations

import time
from typing import List, Tuple

from llm_fixture import Behavior


# ---------------------------------------------------------------------------
# helpers
# ---------------------------------------------------------------------------

def drain_chat(client, session_id: str, message: str,
                max_events: int = 500, timeout: float = 30.0):
    """POST /chat and drain the SSE stream. Returns (events, request_id)."""
    stream = client.chat(session_id, message)
    events: List[Tuple[str, str]] = []
    deadline = time.time() + timeout
    for ev, data in stream.events():
        events.append((ev, data))
        if ev in ("done", "error"):
            break
        if len(events) >= max_events:
            break
        if time.time() > deadline:
            break
    return events, stream.request_id


def assert_true(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


# ---------------------------------------------------------------------------
# s01 — Chinese / multiline input: send, stream, cancel mid-stream.
# ---------------------------------------------------------------------------

def s01_send_cancel_stream(h):
    client = h.client
    h.fixture.set_script([Behavior.SLOW], default=Behavior.NORMAL)

    sid = client.new_session()
    multiline = (
        "你好，请用中文回答。\n"
        "这是第二行，包含多行输入。\n"
        "第三行：`code` 片段。\n"
    )

    stream = client.chat(sid, multiline)
    rid = stream.request_id

    # Collect a few deltas to prove streaming started, then cancel.
    seen_delta = 0
    terminal = None
    cancelled = False
    cancel_resp = None
    deadline = time.time() + 20.0
    for ev, data in stream.events():
        if ev == "text_delta":
            seen_delta += 1
        # Fire cancel as soon as we have seen at least one streamed chunk,
        # and at most once.
        if seen_delta >= 1 and not cancelled:
            cancel_resp = client.cancel(sid, rid)
            cancelled = True
        if ev in ("done", "error"):
            terminal = ev
            break
        if time.time() > deadline:
            break

    assert_true(cancel_resp is not None, "cancel endpoint was never called")
    assert_true(
        cancel_resp.get("status") == "cancelling",
        f"unexpected cancel status: {cancel_resp}",
    )
    assert_true(seen_delta >= 1, "no streamed text_delta observed before cancel")
    assert_true(terminal is not None, "no terminal stream event after cancellation")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        turns = client.session(sid).get("conversations", [])
        if turns and turns[-1]["status"] == "cancelled":
            assert_true(any(i.get("content", {}).get("text") == multiline for i in turns[-1]["items"]), "multiline original lost")
            break
        time.sleep(0.1)
    else:
        raise AssertionError("cancellation receipt did not settle the durable turn")


# ---------------------------------------------------------------------------
# s02 — Session switching.
# ---------------------------------------------------------------------------

def s02_session_switching(h):
    client = h.client
    h.fixture.set_script([Behavior.NORMAL, Behavior.NORMAL])

    a = client.new_session()
    drain_chat(client, a, "第一个会话的消息 A")

    b = client.new_session()
    drain_chat(client, b, "第二个会话的消息 B")

    snap_a = client.session(a)
    snap_b = client.session(b)

    joined_a = json_join_turns(snap_a)
    joined_b = json_join_turns(snap_b)

    assert_true("消息 A" in joined_a, "session A transcript missing its turn")
    assert_true("消息 B" in joined_b, "session B transcript missing its turn")
    assert_true("消息 B" not in joined_a, "session A leaked B's content")
    assert_true("消息 A" not in joined_b, "session B leaked A's content")

    boot = client.bootstrap()
    # ChatSessionSummary serializes as snake_case (no camelCase rename).
    ids = {s.get("session_id") for s in boot.get("sessions", [])}
    assert_true(a in ids and b in ids, f"bootstrap sessions missing new ids: {ids}")


# ---------------------------------------------------------------------------
# s03 — Model / config entry (set_chat_route + bootstrap).
# ---------------------------------------------------------------------------

def s03_model_config(h):
    client = h.client
    boot = client.bootstrap()
    assert_true(boot.get("providers"), "bootstrap has no providers")
    assert_true(boot.get("models"), "bootstrap has no models")
    assert_true(boot.get("chatRoute"), "bootstrap has no chatRoute")

    target_model = "deepseek/deepseek-chat-v3.1"
    client.set_chat_route("openrouter", target_model)

    boot2 = client.bootstrap()
    route = boot2.get("chatRoute") or {}
    assert_true(
        route.get("model") == target_model,
        f"chatRoute.model did not update: {route}",
    )

    # Real end-to-end: the NEXT chat turn must actually send the new model
    # name upstream. The fixture records the model field per request.
    h.fixture.set_script([Behavior.NORMAL])
    sid = client.new_session()
    drain_chat(client, sid, "route switched — upstream should see the new model")
    stats = h.fixture.stats()
    upstream_model = (stats["requests"][-1] or {}).get("model")
    assert_true(
        upstream_model == target_model,
        f"upstream LLM call still used model={upstream_model!r}, expected {target_model!r}",
    )


# ---------------------------------------------------------------------------
# s04 — Loading / empty / error / disconnect states.
# ---------------------------------------------------------------------------

def s04_states(h):
    client = h.client

    # empty: a brand-new session has no turns.
    empty_sid = client.new_session()
    snap = client.session(empty_sid)
    assert_true(snap.get("conversations") == [], "fresh session should have no turns")

    # error: upstream returns 500 -> SSE stream ends with an `error` event.
    h.fixture.set_script([Behavior.HTTP_500], default=Behavior.HTTP_500)
    err_sid = client.new_session()
    events, _ = drain_chat(client, err_sid, "trigger upstream 500", timeout=15.0)
    kinds = [e for e, _ in events]
    assert_true("error" in kinds, f"expected an error event, got {kinds}")

    # disconnect: upstream sends partial deltas then EOFs without [DONE].
    # The daemon treats a clean EOF as a completed turn (emits `done`); the
    # user-facing contract is that the turn ENDS (no hanging stream) and a
    # subsequent retry works.
    h.fixture.set_script([Behavior.HALF_CLOSE, Behavior.NORMAL])
    disc_sid = client.new_session()
    events2, _ = drain_chat(client, disc_sid, "trigger half-close", timeout=15.0)
    kinds2 = [e for e, _ in events2]
    assert_true(
        "done" in kinds2 or "error" in kinds2,
        f"half-close turn did not terminate: {kinds2}",
    )
    assert_true(len(events2) >= 1, "expected at least one partial event on half-close")
    # Retry after disconnect: the SAME session accepts a new turn.
    events2b, _ = drain_chat(client, disc_sid, "retry after disconnect", timeout=15.0)
    kinds2b = [e for e, _ in events2b]
    assert_true("done" in kinds2b, f"post-disconnect retry did not complete: {kinds2b}")

    # loading: while a slow turn is in flight, the session snapshot already
    # carries an in-progress turn.
    h.fixture.set_script([Behavior.SLOW])
    load_sid = client.new_session()
    stream = client.chat(load_sid, "slow turn for loading state")
    saw_delta = False
    for ev, data in stream.events():
        if ev == "text_delta":
            saw_delta = True
            break
        if ev in ("done", "error"):
            break
    assert_true(saw_delta, "slow fixture did not stream any delta")
    snap_mid = client.session(load_sid)
    assert_true(
        len(snap_mid.get("conversations", [])) >= 1,
        "mid-turn session snapshot should show an in-progress turn",
    )
    # Drain the rest so we don't leave a running turn around.
    for ev, data in stream.events():
        if ev in ("done", "error"):
            break


# ---------------------------------------------------------------------------
# s05 — Long message payload (feeds transcript scroll).
# ---------------------------------------------------------------------------

def s05_long_message_scroll(h):
    client = h.client
    h.fixture.set_script([Behavior.LONG])
    sid = client.new_session()
    events, _ = drain_chat(client, sid, "给我一段很长的回复", timeout=60.0)
    total = sum(len(d) for ev, d in events if ev == "text_delta")
    assert_true(total > 1000, f"long reply only produced {total} chars")

    snap = client.session(sid)
    joined = json_join_turns(snap)
    assert_true(len(joined) > 1000, f"persisted transcript only {len(joined)} chars")
    assert_true("```python" in joined or "你好" in joined, "long reply lost markdown/code content")


# ---------------------------------------------------------------------------
# s06 — Details sidebar: protocol-level data sources (keyboard is GUI-only).
# ---------------------------------------------------------------------------

def s06_details_panel_data(h):
    """The details panel renders Sub-agents / Tasks / Providers / Activity.
    We assert the bootstrap carries all four data sources so the panel has
    something to render. The actual keybindings (cmd-b toggle, `d` inspect,
    esc close) are GPUI-window actions covered by the GUI runbook."""
    boot = h.client.bootstrap()
    assert_true("providers" in boot, "bootstrap missing providers for details panel")
    assert_true("tasks" in boot, "bootstrap missing tasks for details panel")
    assert_true("subAgents" in boot, "bootstrap missing subAgents for details panel")
    # Activity is accumulated client-side from events; nothing to assert there
    # at the protocol level beyond bootstrap succeeding.


# ---------------------------------------------------------------------------
# s07 — Context + Memory real endpoints (via DaemonClient, not MMDB directly).
# ---------------------------------------------------------------------------

def s07_context_memory(h):
    client = h.client
    # Seed one real turn so context/memory have data to read.
    h.fixture.set_script([Behavior.NORMAL])
    sid = client.new_session()
    drain_chat(client, sid, "记住这个词：金桂桂花。")

    # /memory/search — must return a well-formed envelope.
    mem = client.memory_search("金桂", limit=5)
    assert_true("error" not in mem, f"memory search failed: {mem}")
    assert_true("results" in mem, f"/memory/search missing `results`: {list(mem)}")
    assert_true(isinstance(mem["results"], list), "/memory/search.results is not a list")
    for r in mem["results"]:
        assert_true("text" in r, f"memory result missing `text`: {r}")
        assert_true("scope" in r, f"memory result missing `scope`: {r}")

    client.recall("金桂")
    turn = client.session(sid)["conversations"][-1]
    working = client.working_context(sid, turn["runId"])
    assert_true(working["runId"] == turn["runId"] and working["revision"] > 0, "working context identity not bound")
    assert_true(isinstance(working["progress"], list), "working context must expose typed progress")
    other=client.new_session()
    try:
        foreign=client.working_context(other, turn["runId"])
    except Exception as error:
        assert_true(getattr(error, "status", None) in (403,404), f"unexpected isolation response {error}")
    else:
        assert_true(foreign is None, "working context leaked to another session")

    # /context/read — envelope must be {ok:true, value}.
    ctx = client.context_read(sid)
    assert_true(ctx.get("ok") is True, f"/context/read not ok: {ctx}")
    assert_true(ctx["value"]["entries"], "missing original history entries")

    # /context/source-text — paging fields must be internally consistent.
    # Sequences are 1-based; derive a valid one from the history response.
    seq = 1
    def _find_seq(node):
        if isinstance(node, dict):
            for k, v in node.items():
                if k in ("sequence", "seq") and isinstance(v, int) and v >= 1:
                    return v
                r = _find_seq(v)
                if r: return r
        elif isinstance(node, list):
            for v in node:
                r = _find_seq(v)
                if r: return r
        return None
    found = _find_seq(ctx.get("value"))
    if found:
        seq = found

    page = client.context_source_text(sid, sequence=seq, offset=0, limit=4096)
    for field in ("text", "offset", "nextOffset", "totalBytes"):
        assert_true(field in page, f"/context/source-text missing `{field}`: {list(page)}")
    assert_true("金桂" in page["text"], "source bytes mismatch")
    assert_true(page["offset"] == 0, f"offset should be 0, got {page['offset']}")
    if page.get("nextOffset") is not None:
        assert_true(
            page["nextOffset"] >= page["offset"],
            f"nextOffset {page['nextOffset']} < offset {page['offset']}",
        )


# ---------------------------------------------------------------------------
# s08 — Tool call inspection + model catalog (details panel data sources).
# ---------------------------------------------------------------------------

def s08_tools_catalog(h):
    client = h.client

    # Catalog endpoint must return a structured model list, not just 200.
    cat = client.catalog()
    # /v1/catalog returns a list of {info:{id,name,...}, source, selectable}.
    models = cat if isinstance(cat, list) else (cat.get("models") or cat.get("items") or [])
    assert_true(isinstance(models, list) and len(models) > 0,
                f"/v1/catalog has no models: {list(cat)[:8]}")
    first = models[0]
    info = first.get("info", first) if isinstance(first, dict) else {}
    assert_true(info.get("id") or info.get("name"),
                f"catalog model entry missing id/name: {first}")

    # Drive one tool-call turn; capture tool_start's tool_call_id, then fetch
    # the per-call detail the details panel renders.
    h.fixture.set_script([Behavior.TOOL])
    sid = client.new_session()
    stream = client.chat(sid, "call the read tool please")
    tool_call_id = None
    tool_name = None
    import json as _json
    for ev, data in stream.events():
        if ev == "tool_start":
            try:
                payload = _json.loads(data)
                tool_call_id = payload.get("tool_call_id")
                tool_name = payload.get("tool_name")
            except Exception:
                pass
        if ev in ("done", "error"):
            break
    assert_true(tool_call_id, "no tool_start event observed; fixture TOOL behavior not wired")

    detail = client.tool_call(tool_call_id)
    assert_true(detail, "tool_call detail is empty")
    # The detail record should echo the tool name (or otherwise reference it).
    blob = _json.dumps(detail, ensure_ascii=False)
    assert_true(
        tool_name in blob or "read" in blob,
        f"tool_call detail does not reference tool {tool_name!r}: {blob[:200]}",
    )


SCENARIOS = {
    "s01_send_cancel": s01_send_cancel_stream,
    "s02_sessions": s02_session_switching,
    "s03_model_config": s03_model_config,
    "s04_states": s04_states,
    "s05_long_scroll": s05_long_message_scroll,
    "s06_details_data": s06_details_panel_data,
    "s07_context_memory": s07_context_memory,
    "s08_tools_catalog": s08_tools_catalog,
}


def json_join_turns(snap: dict) -> str:
    """Recursively collect every string in a SessionSnapshot for substring
    assertions. Field names in ConversationTurnRecord are internal; walking
    the whole JSON tree is robust to renames while still proving the user's
    turn text actually persisted to the daemon."""
    parts: List[str] = []

    def walk(node):
        if isinstance(node, str):
            parts.append(node)
        elif isinstance(node, dict):
            for v in node.values():
                walk(v)
        elif isinstance(node, list):
            for v in node:
                walk(v)

    walk(snap)
    return "\n".join(parts)
