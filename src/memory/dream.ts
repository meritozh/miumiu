import type { MemoryRecord, MemoryTier } from "./types.ts";
import type { MemoryStore } from "./store.ts";

// --- Content Normalization ---

const SYNONYM_REPLACEMENTS: Array<[RegExp, string]> = [
  [/\bprefers?\b/g, "prefer"],
  [/\blikes?\b/g, "prefer"],
  [/\bdislikes?\b/g, "avoid"],
  [/\bavoids?\b/g, "avoid"],
  [/\bhates?\b/g, "avoid"],
  [/\bbrief\b/g, "concise"],
  [/\bshort\b/g, "concise"],
  [/\bconcisely\b/g, "concise"],
  [/\bbullet[\s-]*points?\b/g, "bulletpoint"],
  [/\bstatus updates?\b/g, "update"],
  [/\bupdates?\b/g, "update"],
];

const DREAM_STOP_WORDS = new Set([
  "a",
  "an",
  "and",
  "during",
  "for",
  "in",
  "is",
  "my",
  "of",
  "prefer",
  "the",
  "to",
  "user",
]);

export function normalizeForComparison(text: string): string {
  let result = text.toLowerCase();
  for (const [pattern, replacement] of SYNONYM_REPLACEMENTS) {
    result = result.replace(pattern, replacement);
  }
  return result.replace(/[^a-z0-9\s]/g, " ").replace(/\s+/g, " ").trim();
}

function tokenizeForDream(text: string): Set<string> {
  const normalized = normalizeForComparison(text);
  const tokens = normalized.match(/[a-z0-9]+/g) ?? [];
  return new Set(
    tokens.filter((t) => t.length > 1 && !DREAM_STOP_WORDS.has(t)),
  );
}

// --- Token Overlap ---

export interface OverlapResult {
  overlapScore: number;
  sharedCount: number;
}

export function computeTokenOverlap(
  textA: string,
  textB: string,
): OverlapResult {
  const tokensA = tokenizeForDream(textA);
  const tokensB = tokenizeForDream(textB);
  if (tokensA.size === 0 || tokensB.size === 0) {
    return { overlapScore: 0, sharedCount: 0 };
  }

  let shared = 0;
  for (const t of tokensA) {
    if (tokensB.has(t)) shared++;
  }

  const minSize = Math.min(tokensA.size, tokensB.size);
  return {
    overlapScore: minSize > 0 ? shared / minSize : 0,
    sharedCount: shared,
  };
}

// --- Preference Direction ---

export type PreferenceDirection = "positive" | "negative" | "unknown";

const NEGATIVE_PATTERN = /\b(?:avoid|dislike|hate)\b/;
const POSITIVE_PATTERN = /\bprefer\b/;

export function detectPreferenceDirection(text: string): PreferenceDirection {
  const normalized = normalizeForComparison(text);
  if (NEGATIVE_PATTERN.test(normalized)) return "negative";
  if (POSITIVE_PATTERN.test(normalized)) return "positive";
  return "unknown";
}

// --- Canonical Selection ---

function tierRank(tier: MemoryTier): number {
  return tier === "long" ? 3 : tier === "middle" ? 2 : 1;
}

export function selectCanonical(
  a: MemoryRecord,
  b: MemoryRecord,
): MemoryRecord {
  if (tierRank(a.tier) !== tierRank(b.tier)) {
    return tierRank(a.tier) > tierRank(b.tier) ? a : b;
  }
  if (a.importanceScore !== b.importanceScore) {
    return a.importanceScore > b.importanceScore ? a : b;
  }
  if (a.mentionCount !== b.mentionCount) {
    return a.mentionCount > b.mentionCount ? a : b;
  }
  if (a.content.length !== b.content.length) {
    return a.content.length > b.content.length ? a : b;
  }
  return a.memoryId < b.memoryId ? a : b;
}

// --- Merge Logic ---

function mergeRecords(
  canonical: MemoryRecord,
  duplicate: MemoryRecord,
): MemoryRecord {
  const summaryParts = [canonical.summary, duplicate.summary]
    .filter((s): s is string => s !== null)
    .flatMap((s) => s.split(" / "))
    .filter((p, i, arr) => arr.indexOf(p) === i);

  return {
    ...canonical,
    summary: summaryParts.length > 0 ? summaryParts.join(" / ") : null,
    tier: tierRank(canonical.tier) >= tierRank(duplicate.tier)
      ? canonical.tier
      : duplicate.tier,
    importanceScore: Math.max(
      canonical.importanceScore,
      duplicate.importanceScore,
    ),
    coreIdentityScore: Math.max(
      canonical.coreIdentityScore,
      duplicate.coreIdentityScore,
    ),
    mentionCount: canonical.mentionCount + duplicate.mentionCount,
    reuseCount: canonical.reuseCount + duplicate.reuseCount,
    confidence: Math.max(canonical.confidence, duplicate.confidence),
    stabilityScore: Math.max(
      canonical.stabilityScore,
      duplicate.stabilityScore,
    ),
    contradictionRisk: Math.max(
      canonical.contradictionRisk,
      duplicate.contradictionRisk,
    ),
    firstSeenAtTs: Math.min(canonical.firstSeenAtTs, duplicate.firstSeenAtTs),
    lastSeenAtTs: Math.max(canonical.lastSeenAtTs, duplicate.lastSeenAtTs),
    lastUsedAtTs: maxNullable(canonical.lastUsedAtTs, duplicate.lastUsedAtTs),
  };
}

function maxNullable(
  a: number | null,
  b: number | null,
): number | null {
  if (a === null && b === null) return null;
  if (a === null) return b;
  if (b === null) return a;
  return Math.max(a, b);
}

// --- Dream Batch ---

export interface DreamBatchResult {
  mergedCount: number;
  supersededCount: number;
  processedIds: string[];
}

export function runDreamBatch(
  store: MemoryStore,
  candidateIds: string[],
): DreamBatchResult {
  const records = candidateIds
    .map((id) => store.getRecord(id))
    .filter((r): r is MemoryRecord => r !== null && r.status === "active");

  let mergedCount = 0;
  const supersededCount = 0;
  const mergedIds = new Set<string>();

  // Stage 1: Exact duplicate merge
  const contentGroups = new Map<string, MemoryRecord[]>();
  for (const record of records) {
    const key = `${record.kind}\0${record.sourceType}\0${
      normalizeForComparison(record.content)
    }`;
    const group = contentGroups.get(key) ?? [];
    group.push(record);
    contentGroups.set(key, group);
  }

  for (const group of contentGroups.values()) {
    if (group.length < 2) continue;
    let canonical = group[0]!;
    for (let i = 1; i < group.length; i++) {
      const duplicate = group[i]!;
      canonical = mergeRecords(canonical, duplicate);
      store.upsertRecord(canonical);
      store.updateStatus(duplicate.memoryId, "merged");
      mergedIds.add(duplicate.memoryId);
      mergedCount++;
    }
  }

  // Stage 2: Near-duplicate merge
  const remaining = records.filter((r) => !mergedIds.has(r.memoryId));

  for (let i = 0; i < remaining.length; i++) {
    const a = remaining[i]!;
    if (mergedIds.has(a.memoryId)) continue;

    for (let j = i + 1; j < remaining.length; j++) {
      const b = remaining[j]!;
      if (mergedIds.has(b.memoryId)) continue;

      const overlap = computeTokenOverlap(a.content, b.content);
      if (overlap.overlapScore < 0.75 || overlap.sharedCount < 2) continue;

      const dirA = detectPreferenceDirection(a.content);
      const dirB = detectPreferenceDirection(b.content);
      if (
        dirA !== "unknown" &&
        dirB !== "unknown" &&
        dirA !== dirB
      ) {
        continue; // direction conflict
      }

      const canonical = selectCanonical(a, b);
      const duplicate = canonical === a ? b : a;
      const merged = mergeRecords(canonical, duplicate);
      store.upsertRecord(merged);
      store.updateStatus(duplicate.memoryId, "merged");
      mergedIds.add(duplicate.memoryId);
      mergedCount++;
    }
  }

  return {
    mergedCount,
    supersededCount,
    processedIds: candidateIds,
  };
}
