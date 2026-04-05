interface DreamNearDuplicateCandidate {
  memoryId?: string;
  content: string;
  summary: string | null;
  tier?: 'short' | 'middle' | 'long';
  importanceScore?: number;
  mentionCount?: number;
}

interface DreamTokenOverlapScore {
  overlapScore: number;
  sharedTokenCount: number;
  leftTokenCount: number;
  rightTokenCount: number;
  jaccardScore: number;
}

interface DreamNearDuplicatePairClassification {
  isNearDuplicate: boolean;
  canonicalMemoryId: string | null;
  sourceNormalizedContent: string;
  targetNormalizedContent: string;
  overlapScore: number;
  sharedTokenCount: number;
  reasonCodes: string[];
}

export function classifyDreamNearDuplicatePair(
  source: DreamNearDuplicateCandidate,
  target: DreamNearDuplicateCandidate
): DreamNearDuplicatePairClassification {
  const sourceNormalizedContent = normalizeDreamEquivalenceRecord(source);
  const targetNormalizedContent = normalizeDreamEquivalenceRecord(target);
  const overlap = scoreDreamTokenOverlap(sourceNormalizedContent, targetNormalizedContent);
  const sourceDirection = detectDreamPreferenceDirection(sourceNormalizedContent);
  const targetDirection = detectDreamPreferenceDirection(targetNormalizedContent);
  const reasonCodes: string[] = [];

  if (overlap.sharedTokenCount > 0) {
    reasonCodes.push('semantic_overlap');
  }

  if (sourceDirection !== 'unknown' && targetDirection !== 'unknown') {
    reasonCodes.push(sourceDirection === targetDirection ? 'preference_direction_aligned' : 'preference_direction_conflict');
  }

  const hasDirectionConflict = sourceDirection !== 'unknown'
    && targetDirection !== 'unknown'
    && sourceDirection !== targetDirection;
  const isNearDuplicate = overlap.overlapScore >= 0.75
    && overlap.sharedTokenCount >= 2
    && !hasDirectionConflict;
  const canonicalMemoryId = isNearDuplicate ? chooseDreamNearDuplicateCanonical(source, target, sourceNormalizedContent, targetNormalizedContent).memoryId ?? null : null;

  return {
    isNearDuplicate,
    canonicalMemoryId,
    sourceNormalizedContent,
    targetNormalizedContent,
    overlapScore: overlap.overlapScore,
    sharedTokenCount: overlap.sharedTokenCount,
    reasonCodes
  };
}

function normalizeDreamEquivalenceText(value: string | null | undefined): string {
  return (value ?? '')
    .toLowerCase()
    .replace(/\bbullet[\s-]*points?\b/g, ' bulletpoint ')
    .replace(/\bstatus updates?\b/g, ' update ')
    .replace(/\bupdates?\b/g, ' update ')
    .replace(/\bbrief\b/g, ' concise ')
    .replace(/\bshort\b/g, ' concise ')
    .replace(/\bconcisely\b/g, ' concise ')
    .replace(/\bprefers?\b/g, ' prefer ')
    .replace(/\blikes?\b/g, ' prefer ')
    .replace(/\bdislikes?\b/g, ' avoid ')
    .replace(/\bavoids?\b/g, ' avoid ')
    .replace(/\bhates?\b/g, ' avoid ')
    .replace(/[^a-z0-9\s]/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
}

function scoreDreamTokenOverlap(left: string, right: string): DreamTokenOverlapScore {
  const leftTokens = extractDreamEquivalenceTokens(left);
  const rightTokens = extractDreamEquivalenceTokens(right);
  const sharedTokenCount = [...leftTokens].filter((token) => rightTokens.has(token)).length;
  const smallestSetSize = Math.min(leftTokens.size, rightTokens.size);
  const unionSize = new Set([...leftTokens, ...rightTokens]).size;

  return {
    overlapScore: smallestSetSize > 0 ? sharedTokenCount / smallestSetSize : 0,
    sharedTokenCount,
    leftTokenCount: leftTokens.size,
    rightTokenCount: rightTokens.size,
    jaccardScore: unionSize > 0 ? sharedTokenCount / unionSize : 0
  };
}

function normalizeDreamEquivalenceRecord(record: DreamNearDuplicateCandidate): string {
  return normalizeDreamEquivalenceText([record.summary, record.content].filter((value) => value && value.trim().length > 0).join(' '));
}

function extractDreamEquivalenceTokens(value: string): Set<string> {
  return new Set(normalizeDreamEquivalenceText(value)
    .split(' ')
    .filter((token) => token.length > 1)
    .filter((token) => !DREAM_EQUIVALENCE_STOP_WORDS.has(token)));
}

function detectDreamPreferenceDirection(value: string): 'positive' | 'negative' | 'unknown' {
  if (/\b(?:avoid|dislike|hate)\b/.test(value)) {
    return 'negative';
  }

  if (/\bprefer\b/.test(value)) {
    return 'positive';
  }

  return 'unknown';
}

function chooseDreamNearDuplicateCanonical(
  left: DreamNearDuplicateCandidate,
  right: DreamNearDuplicateCandidate,
  leftNormalizedContent: string,
  rightNormalizedContent: string
): DreamNearDuplicateCandidate {
  const comparisons = [
    (tierRank(right.tier ?? 'short') - tierRank(left.tier ?? 'short')),
    ((right.importanceScore ?? 0) - (left.importanceScore ?? 0)),
    ((right.mentionCount ?? 0) - (left.mentionCount ?? 0)),
    (extractDreamEquivalenceTokens(rightNormalizedContent).size - extractDreamEquivalenceTokens(leftNormalizedContent).size),
    (rightNormalizedContent.length - leftNormalizedContent.length)
  ];

  for (const comparison of comparisons) {
    if (comparison > 0) {
      return right;
    }

    if (comparison < 0) {
      return left;
    }
  }

  return (right.memoryId ?? '').localeCompare(left.memoryId ?? '') < 0 ? right : left;
}

const DREAM_EQUIVALENCE_STOP_WORDS = new Set([
  'a',
  'an',
  'and',
  'during',
  'for',
  'in',
  'is',
  'my',
  'of',
  'prefer',
  'the',
  'to',
  'user'
]);

function tierRank(tier: 'short' | 'middle' | 'long'): number {
  if (tier === 'long') {
    return 3;
  }

  if (tier === 'middle') {
    return 2;
  }

  return 1;
}
