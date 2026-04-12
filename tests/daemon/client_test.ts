import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { parseSSE } from "../../src/daemon/client.ts";

function streamFromString(text: string): ReadableStream<Uint8Array> {
  const encoder = new TextEncoder();
  return new ReadableStream({
    start(controller) {
      controller.enqueue(encoder.encode(text));
      controller.close();
    },
  });
}

describe("parseSSE", () => {
  it("parses a stream with text_delta and done events", async () => {
    const sse =
      `event: text_delta\ndata: {"delta":"Hello"}\n\nevent: text_delta\ndata: {"delta":" world"}\n\nevent: done\ndata: {"stopReason":"stop"}\n\n`;
    const events: Array<{ type: string; data: string }> = [];
    for await (const event of parseSSE(streamFromString(sse))) {
      events.push(event);
    }
    assertEquals(events.length, 3);
    assertEquals(events[0]!.type, "text_delta");
    assertEquals(events[0]!.data, '{"delta":"Hello"}');
    assertEquals(events[1]!.type, "text_delta");
    assertEquals(events[1]!.data, '{"delta":" world"}');
    assertEquals(events[2]!.type, "done");
  });

  it("handles empty stream gracefully", async () => {
    const events: Array<{ type: string; data: string }> = [];
    for await (const event of parseSSE(streamFromString(""))) {
      events.push(event);
    }
    assertEquals(events.length, 0);
  });

  it("handles events split across chunks", async () => {
    const encoder = new TextEncoder();
    const stream = new ReadableStream({
      start(controller) {
        controller.enqueue(encoder.encode("event: text_del"));
        controller.enqueue(encoder.encode('ta\ndata: {"delta":"hi"}\n\n'));
        controller.close();
      },
    });
    const events: Array<{ type: string; data: string }> = [];
    for await (const event of parseSSE(stream)) {
      events.push(event);
    }
    assertEquals(events.length, 1);
    assertEquals(events[0]!.type, "text_delta");
    assertEquals(events[0]!.data, '{"delta":"hi"}');
  });
});
