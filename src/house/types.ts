export type TicketDomain = "shell" | "read" | "write" | "query" | "carrier";

export type AgentType = "main" | "subagent";

export interface TicketRequest {
  agentId: string;
  agentType: AgentType;
  toolName: string;
  domains: TicketDomain[];
  scope?: TicketScope;
}

export interface TicketScope {
  paths?: string[];
  commands?: string[];
}

export interface TicketResult {
  granted: boolean;
  reason?: string;
  domains: TicketDomain[];
}

export interface HousePolicy {
  agentType: AgentType;
  allowedDomains: TicketDomain[];
  scopeConstraints?: {
    read?: string[];
    write?: string[];
    shell?: string[];
  };
}
