import type { AgentType, TicketDomain } from "../house/types.ts";

export interface ToolInterface {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
  outputSchema: Record<string, unknown>;
  requiredTickets: TicketDomain[];
  allowedAgentTypes: AgentType[];
}

export interface ToolExecutionContext {
  agentId: string;
  agentType: AgentType;
  workingDir: string;
}

export interface ToolImplementation {
  interfaceName: string;
  priority: number;
  execute(
    input: Record<string, unknown>,
    context: ToolExecutionContext,
  ): Promise<ToolResult>;
}

export interface ToolResult {
  success: boolean;
  output: unknown;
  error?: string;
}
