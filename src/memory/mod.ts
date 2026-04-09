export { closeDatabase, openDatabase } from "./db.ts";
export {
  bootstrapDirectories,
  getDefaultRoot,
  resolveRuntimePaths,
} from "./paths.ts";
export type { RuntimePaths } from "./paths.ts";
export { initSchema, SCHEMA_VERSION } from "./schema.ts";
export { createMemoryStore } from "./store.ts";
export type { MemoryStore } from "./store.ts";
export {
  getBaseRetrievalScore,
  retrieveMemories,
  STOP_WORDS,
  tokenize,
} from "./retriever.ts";
export { createLlmJudge, heuristicJudge } from "./judge.ts";
export { createLlmExtractor, fallbackExtract } from "./extractor.ts";
export {
  computeEvolutionSignals,
  decideDreamAction,
  decideForegroundAction,
  decideTierAction,
} from "./evolution.ts";
export type { TierAction } from "./evolution.ts";
export {
  computeTokenOverlap,
  detectPreferenceDirection,
  normalizeForComparison,
  runDreamBatch,
  selectCanonical,
} from "./dream.ts";
export { listKnowledge, readKnowledge, writeKnowledge } from "./knowledge.ts";
export type {
  DreamRun,
  EvolutionAction,
  EvolutionActionType,
  EvolutionSignals,
  JudgeScores,
  MemoryAudit,
  MemoryCandidate,
  MemoryEvent,
  MemoryKind,
  MemoryLink,
  MemoryRecord,
  MemoryStatus,
  MemoryTier,
  MemoryUsage,
} from "./types.ts";
