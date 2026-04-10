import type { ToolRegistry } from "../tools/registry.ts";
import type {
  ToolImplementation,
  ToolInterface,
  ToolResult,
} from "../tools/types.ts";
import type { McpManager } from "./client.ts";

export function registerMcpTools(
  manager: McpManager,
  registry: ToolRegistry,
): void {
  const tools = manager.listTools();

  for (const tool of tools) {
    const iface: ToolInterface = {
      name: tool.qualifiedName,
      description: tool.description,
      inputSchema: tool.inputSchema,
      outputSchema: { type: "object" },
      requiredTickets: ["carrier"], // MCP tools require external carrier access
      allowedAgentTypes: ["main", "subagent"],
    };
    registry.registerInterface(iface);

    const impl: ToolImplementation = {
      interfaceName: tool.qualifiedName,
      priority: 10,
      async execute(input): Promise<ToolResult> {
        try {
          const output = await manager.callTool(tool.qualifiedName, input);
          return { success: true, output };
        } catch (err) {
          return {
            success: false,
            output: null,
            error: err instanceof Error ? err.message : String(err),
          };
        }
      },
    };
    registry.registerImplementation(impl);
  }
}
