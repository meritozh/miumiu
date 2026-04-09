import type { LlmRouter } from "../llm/router.ts";
import type { MemoryCandidate } from "./types.ts";

export function fallbackExtract(text: string): MemoryCandidate[] {
  return [
    {
      content: text,
      summary: null,
      kind: "user",
      sourceType: "chat",
      metadata: {},
    },
  ];
}

const EXTRACTOR_SYSTEM_PROMPT =
  `You are a memory extraction agent. Given conversation text, extract discrete facts about the user as a JSON array. Each item should have:
- content: The fact as a standalone statement
- summary: A brief 1-line summary (or null)
- kind: Always "user"
- sourceType: "chat"

Extract only personal facts, preferences, and identity information. Skip greetings and transient conversation. Return ONLY valid JSON array, no explanation.`;

export function createLlmExtractor(
  router: LlmRouter | null,
): (text: string) => Promise<MemoryCandidate[]> {
  return async (text: string): Promise<MemoryCandidate[]> => {
    if (!router) return fallbackExtract(text);

    try {
      const response = await router.chat({
        messages: [{ role: "user", content: text, timestamp: Date.now() }],
        taskType: "memory_extract",
        systemPrompt: EXTRACTOR_SYSTEM_PROMPT,
        maxTokens: 1000,
        temperature: 0,
      });

      const responseText = response.content
        .filter((c) => c.type === "text")
        .map((c) => (c as { type: "text"; text: string }).text)
        .join("");

      const parsed = JSON.parse(responseText) as Array<
        Partial<MemoryCandidate>
      >;
      return parsed.map((item) => ({
        content: item.content ?? text,
        summary: item.summary ?? null,
        kind: "user" as const,
        sourceType: item.sourceType ?? "chat",
        metadata: item.metadata ?? {},
      }));
    } catch {
      return fallbackExtract(text);
    }
  };
}
