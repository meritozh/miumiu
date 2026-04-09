import type { LlmRouter } from "../llm/router.ts";
import type { JudgeScores } from "./types.ts";

export const IDENTITY_SIGNALS = [
  "call the user",
  "name the user",
  "identity",
  "soul",
  "my name is",
  "i am",
  "call me",
  "preferred name",
  "user's name",
];

export function heuristicJudge(content: string): JudgeScores {
  const lower = content.toLowerCase();
  const isIdentity = IDENTITY_SIGNALS.some((s) => lower.includes(s));

  if (isIdentity) {
    return {
      importanceScore: 0.95,
      coreIdentityScore: 0.92,
      contradictionRisk: 0.05,
      confidence: 0.6,
    };
  }

  return {
    importanceScore: 0.65,
    coreIdentityScore: 0.35,
    contradictionRisk: 0.2,
    confidence: 0.5,
  };
}

const JUDGE_SYSTEM_PROMPT =
  `You are a memory scoring judge. Given a memory about a user, return a JSON object with these scores (each 0.0 to 1.0):
- importanceScore: How important is this information for understanding and assisting the user?
- coreIdentityScore: How central is this to the user's identity (name, role, core values)?
- contradictionRisk: How likely is this to contradict existing knowledge?
- confidence: How confident are you in these scores?

Return ONLY valid JSON, no explanation.`;

export function createLlmJudge(
  router: LlmRouter | null,
): (content: string) => Promise<JudgeScores> {
  return async (content: string): Promise<JudgeScores> => {
    if (!router) return heuristicJudge(content);

    try {
      const response = await router.chat({
        messages: [{ role: "user", content, timestamp: Date.now() }],
        taskType: "memory_judge",
        systemPrompt: JUDGE_SYSTEM_PROMPT,
        maxTokens: 200,
        temperature: 0,
      });

      const text = response.content
        .filter((c) => c.type === "text")
        .map((c) => (c as { type: "text"; text: string }).text)
        .join("");

      const parsed = JSON.parse(text) as Partial<JudgeScores>;
      return {
        importanceScore: clamp(parsed.importanceScore ?? 0.65),
        coreIdentityScore: clamp(parsed.coreIdentityScore ?? 0.35),
        contradictionRisk: clamp(parsed.contradictionRisk ?? 0.2),
        confidence: clamp(parsed.confidence ?? 0.5),
      };
    } catch {
      return heuristicJudge(content);
    }
  };
}

function clamp(n: number, min = 0, max = 1): number {
  return Math.min(max, Math.max(min, n));
}
