export { promoteToKnowledge, removeKnowledgeFile } from "./knowledge_writer.ts";
export { selectCandidates } from "./candidate_selector.ts";
export {
  type DreamCycleOptions,
  type DreamCycleResult,
  runDreamCycle,
} from "./dream_cycle.ts";
export {
  createDaemonLogger,
  type DaemonLoopOptions,
  runDaemonLoop,
  sleepAbortable,
} from "./loop.ts";
export {
  serviceStart,
  type ServiceStartResult,
  serviceStatus,
  type ServiceStatusResult,
  serviceStop,
  type ServiceStopResult,
} from "./service.ts";
export {
  type ChatServer,
  type ChatServerOptions,
  createChatServer,
} from "./server.ts";
export {
  parseSSE,
  pollHealth,
  postChatTurn,
  postNewSession,
} from "./client.ts";
