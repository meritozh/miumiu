import { t } from "nsh/i18n";
import type {
  AgentsFileState, CatalogListing, OntologyCapability, OntologyFault, ScriptState, SessionCapabilities,
  SkillRejectReason, ToolRow, ToolState,
} from "./types";

export function agentsFileLabel(value: AgentsFileState): string {
  switch (value) {
    case "loaded": return t("inspector.capabilities.agentsLoaded");
    case "tooLarge": return t("inspector.capabilities.agentsTooLarge");
    case "refused": return t("inspector.capabilities.agentsRefused");
    case "unreadable": return t("inspector.capabilities.agentsUnreadable");
  }
}

export function toolLabel(value: ToolState): string {
  switch (value) {
    case "callable": return t("inspector.capabilities.callable");
    case "refusedByMode": return t("inspector.capabilities.refusedByMode");
    case "changed": return t("inspector.capabilities.changed");
    case "unavailable": return t("inspector.capabilities.unavailable");
    case "nextSession": return t("inspector.capabilities.nextSession");
    case "hiddenByMode": return t("inspector.capabilities.hiddenByMode");
    case "ungranted": return t("inspector.capabilities.ungranted");
  }
}

export function catalogLabel(value: CatalogListing): string {
  switch (value) {
    case "listed": return t("inspector.capabilities.listed");
    case "truncated": return t("inspector.capabilities.truncated");
    case "omitted": return t("inspector.capabilities.omitted");
  }
}

export function skillRejectLabel(value: SkillRejectReason): string {
  switch (value) {
    case "duplicateName": return t("inspector.capabilities.rejectDuplicateName");
    case "tooLarge": return t("inspector.capabilities.rejectTooLarge");
    case "notRegularFile": return t("inspector.capabilities.rejectNotRegularFile");
    case "invalidName": return t("inspector.capabilities.rejectInvalidName");
    case "unreadable": return t("inspector.capabilities.rejectUnreadable");
  }
}

export function scriptLabel(value: ScriptState): string {
  switch (value) {
    case "notExecutable": return t("inspector.capabilities.notExecutable");
    case "unconfined": return t("inspector.capabilities.unconfined");
    default: return toolLabel(value.tool);
  }
}

export function faultLabel(value: OntologyFault): string {
  switch (value) {
    case "schemaMismatch": return t("inspector.capabilities.schemaMismatch");
    case "conflict": return t("inspector.capabilities.conflict");
  }
}

export function ontologyLabel(value: OntologyCapability): string {
  switch (value) {
    case "unconfigured": return t("inspector.capabilities.unconfigured");
    case "ungranted": return t("inspector.capabilities.ungranted");
    case "connecting": return t("inspector.capabilities.connecting");
    case "retrying": return t("inspector.capabilities.retrying");
    default: return "disabled" in value ? faultLabel(value.disabled) : t("inspector.capabilities.ready");
  }
}

export function featureLabel(value: string): string {
  switch (value) {
    case "workspace/read": return t("inspector.capabilities.read");
    case "workspace/write": return t("inspector.capabilities.write");
    case "process/shell": return t("inspector.capabilities.shell");
    case "network/web": return t("inspector.capabilities.web");
    case "knowledge/memory": return t("inspector.capabilities.memoryGrant");
    case "knowledge/ontology": return t("inspector.capabilities.ontology");
    case "extension/skills": return t("inspector.capabilities.skills");
    case "extension/mcp": return t("inspector.capabilities.mcp");
    case "orchestration/delegate": return t("inspector.capabilities.delegate");
    default: return value;
  }
}

const pending = (state: ToolState) => state === "changed" || state === "nextSession";
const hasPending = (rows: ToolRow[]) => rows.some(row => pending(row.state));

export function needsNewSession(caps: SessionCapabilities): boolean {
  if (!caps.profile.current) return true;
  if ("external" in caps.agent) return false;
  const { tools, skills, mcp, ontology } = caps.agent.builtin;
  return hasPending(tools) || pending(skills.instructions)
    || skills.skills.some(skill => skill.scripts.some(({ state }) => typeof state === "object" && pending(state.tool)))
    || mcp.some(server => hasPending(server.tools))
    || (typeof ontology === "object" && "ready" in ontology && hasPending(ontology.ready));
}
