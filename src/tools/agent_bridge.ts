import type { AgentTool } from "@mariozechner/pi-agent-core";
import type { TSchema } from "@mariozechner/pi-ai";
import type { ToolRegistry } from "./registry.ts";
import type { ToolExecutionContext } from "./types.ts";

/**
 * Adapt a ToolRegistry to a flat list of pi-agent-core AgentTools.
 *
 * The bridge keeps the registry as the single source of truth for House
 * permission gating, hook events, and the interface/impl split. pi-agent-core
 * sees a flat list and never touches the registry directly.
 *
 * Param-type narrowing is intentionally lost: our inputSchema is a plain JSON
 * Schema and pi-agent-core's AgentTool.parameters is typed as TSchema (TypeBox).
 * TypeBox produces JSON Schema at runtime, so a structural cast is safe.
 */
export function toAgentTools(
  registry: ToolRegistry,
  context: ToolExecutionContext,
): AgentTool[] {
  return registry.listAvailable().map((iface) => ({
    name: iface.name,
    label: iface.name,
    description: iface.description,
    parameters: iface.inputSchema as unknown as TSchema,
    execute: async (
      _toolCallId: string,
      params: unknown,
    ) => {
      const result = await registry.execute(
        iface.name,
        params as Record<string, unknown>,
        context,
      );
      const text = result.success
        ? typeof result.output === "string"
          ? result.output
          : JSON.stringify(result.output)
        : `Error: ${result.error ?? "unknown"}`;
      return {
        content: [{ type: "text" as const, text }],
        details: result,
      };
    },
  }));
}
