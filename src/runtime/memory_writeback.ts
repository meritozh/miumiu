import { createLlmExtractor } from "../memory/extractor.ts";
import { createLlmJudge } from "../memory/judge.ts";
import { decideForegroundAction } from "../memory/evolution.ts";
import type { MemoryStore } from "../memory/store.ts";
import type {
  EvolutionAction,
  JudgeScores,
  MemoryCandidate,
  MemoryRecord,
} from "../memory/types.ts";
import type { LlmRouter } from "../llm/router.ts";

function buildMemoryRecord(
  candidate: MemoryCandidate,
  scores: JudgeScores,
  nowTs: number,
): MemoryRecord {
  return {
    memoryId: crypto.randomUUID(),
    kind: candidate.kind,
    content: candidate.content,
    summary: candidate.summary,
    tier: "short",
    status: "active",
    sourceType: candidate.sourceType,
    importanceScore: scores.importanceScore,
    coreIdentityScore: scores.coreIdentityScore,
    mentionCount: 1,
    reuseCount: 0,
    confidence: scores.confidence,
    stabilityScore: 0.5,
    contradictionRisk: scores.contradictionRisk,
    firstSeenAtTs: nowTs,
    lastSeenAtTs: nowTs,
    lastUsedAtTs: null,
    originEventId: null,
  };
}

/**
 * Extract user facts from a single user turn, score them, persist them, and
 * record a foreground evolution action per candidate. Designed to be called
 * fire-and-forget from the chat loop after agent_end.
 *
 * The function does NOT catch errors internally. Extraction, judgment, and
 * database write failures all propagate as a rejected promise. The caller
 * (chat loop) must wrap the call with .catch() to log via the hook engine
 * error handler and ensure write-back failures do not block the next prompt.
 */
export async function runWriteback(
  store: MemoryStore,
  router: LlmRouter | null,
  userText: string,
  sessionId: string,
): Promise<void> {
  const extract = createLlmExtractor(router);
  const judge = createLlmJudge(router);
  const candidates = await extract(userText);
  const nowTs = Date.now();

  for (const candidate of candidates) {
    const scores = await judge(candidate.content);
    const record = buildMemoryRecord(candidate, scores, nowTs);
    store.upsertRecord(record);

    const decision = decideForegroundAction({
      isIdentityCritical: scores.coreIdentityScore >= 0.9,
      mentionStrength: 1,
      correctionPressure: 0,
      contradictionPressure: 0,
    });

    const action: EvolutionAction = {
      actionId: crypto.randomUUID(),
      actionType: decision.type,
      memoryId: record.memoryId,
      sessionId,
      detailJson: JSON.stringify({ reason: decision.reason }),
      createdAtTs: nowTs,
    };
    store.recordEvolutionAction(action);
  }
}
