import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { registerMcpTools } from "../../src/mcp/bridge.ts";
import { createToolRegistry } from "../../src/tools/registry.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";
import { createHouse } from "../../src/house/broker.ts";
import type { HousePolicy } from "../../src/house/types.ts";
import type { McpManager } from "../../src/mcp/client.ts";
import type { McpToolInfo } from "../../src/mcp/types.ts";

const policies: HousePolicy[] = [
  {
    agentType: "main",
    allowedDomains: ["shell", "read", "write", "query", "carrier"],
  },
];

function makeMockManager(tools: McpToolInfo[]): McpManager {
  return {
    connectAll: async () => {},
    disconnectAll: async () => {},
    getStatuses: () => [],
    listTools: () => tools,
    callTool: (qualifiedName: string, _args) => {
      return Promise.resolve({
        content: [{ type: "text", text: `called ${qualifiedName}` }],
      });
    },
  };
}

describe("registerMcpTools", () => {
  it("registers each discovered MCP tool as an interface + implementation", () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    const mockManager = makeMockManager([
      {
        serverName: "exa",
        toolName: "web_search",
        qualifiedName: "exa:web_search",
        description: "Search the web",
        inputSchema: { type: "object" },
      },
    ]);

    registerMcpTools(mockManager, registry);

    const iface = registry.getInterface("exa:web_search");
    assertEquals(iface?.name, "exa:web_search");
    assertEquals(iface?.description, "Search the web");
  });

  it("MCP tool executes through the registry pipeline", async () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    const mockManager = makeMockManager([
      {
        serverName: "exa",
        toolName: "web_search",
        qualifiedName: "exa:web_search",
        description: "Search the web",
        inputSchema: {},
      },
    ]);

    registerMcpTools(mockManager, registry);

    const result = await registry.execute(
      "exa:web_search",
      { query: "deno" },
      { agentId: "a1", agentType: "main", workingDir: "/tmp" },
    );

    assertEquals(result.success, true);
  });
});
