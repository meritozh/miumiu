const DEFAULT_PORT = 3141;

/**
 * Parse a text/event-stream body into typed SSE events.
 * Yields { type, data } for each complete event (separated by \n\n).
 */
export async function* parseSSE(
  body: ReadableStream<Uint8Array>,
): AsyncGenerator<{ type: string; data: string }> {
  const reader = body.pipeThrough(new TextDecoderStream()).getReader();
  let buffer = "";

  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    buffer += value;

    const parts = buffer.split("\n\n");
    buffer = parts.pop()!; // Keep incomplete tail

    for (const part of parts) {
      if (!part.trim()) continue;
      let type = "";
      let data = "";
      for (const line of part.split("\n")) {
        if (line.startsWith("event: ")) type = line.slice(7);
        else if (line.startsWith("data: ")) data = line.slice(6);
      }
      if (type || data) yield { type, data };
    }
  }
}

/**
 * Poll GET /health until the server responds 200 or timeout.
 * Returns true on success, false on timeout.
 */
export async function pollHealth(
  port: number = DEFAULT_PORT,
  timeoutMs: number = 5000,
): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://localhost:${port}/health`);
      if (res.ok) {
        await res.body?.cancel();
        return true;
      }
      await res.body?.cancel();
    } catch { /* server not ready yet */ }
    await new Promise((r) => setTimeout(r, 100));
  }
  return false;
}

/**
 * POST /chat/new to reset the session.
 */
export async function postNewSession(
  port: number = DEFAULT_PORT,
): Promise<{ ok: boolean; status: number; error?: string }> {
  try {
    const res = await fetch(`http://localhost:${port}/chat/new`, {
      method: "POST",
    });
    if (res.ok) {
      await res.json();
      return { ok: true, status: res.status };
    }
    const body = await res.json().catch(() => ({})) as { error?: string };
    return { ok: false, status: res.status, error: body.error };
  } catch (err) {
    return {
      ok: false,
      status: 0,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

/**
 * POST /chat with a user message. Returns the raw Response so the
 * caller can consume the SSE body stream via parseSSE.
 */
export async function postChatTurn(
  port: number,
  message: string,
  signal?: AbortSignal,
): Promise<Response> {
  return await fetch(`http://localhost:${port}/chat`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ message }),
    signal,
  });
}
