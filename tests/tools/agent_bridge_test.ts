import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { toAgentTools } from "../../src/tools/agent_bridge.ts";
import { createToolRegistry } from "../../src/tools/registry.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";
import { createHouse } from "../../src/house/broker.ts";
import type { HousePolicy } from "../../src/house/types.ts";
import type {
  ToolExecutionContext,
  ToolImplementation,
  ToolInterface,
  ToolResult,
} from "../../src/tools/types.ts";

const policies: HousePolicy[] = [
  {
    agentType: "main",
    allowedDomains: ["shell", "read", "write", "query", "carrier"],
  },
  { agentType: "subagent", allowedDomains: ["read", "query"] },
];

function makeRegistry(
  ifaces: ToolInterface[],
  impls: ToolImplementation[],
) {
  const engine = createHookEngine();
  const house = createHouse(policies, engine);
  const registry = createToolRegistry(house, engine);
  for (const i of ifaces) registry.registerInterface(i);
  for (const i of impls) registry.registerImplementation(i);
  return registry;
}

const ctx: ToolExecutionContext = {
  agentId: "agent-1",
  agentType: "main",
  workingDir: "/tmp",
};

describe("toAgentTools", () => {
  it("returns one AgentTool per registered interface with name/description", () => {
    const iface: ToolInterface = {
      name: "alpha",
      description: "the alpha tool",
      inputSchema: { type: "object" },
      outputSchema: {},
      requiredTickets: [],
      allowedAgentTypes: ["main", "subagent"],
    };
    const impl: ToolImplementation = {
      interfaceName: "alpha",
      priority: 10,
      async execute(): Promise<ToolResult> {
        return { success: true, output: "alpha-result" };
      },
    };

    const registry = makeRegistry([iface], [impl]);
    const tools = toAgentTools(registry, ctx);

    assertEquals(tools.length, 1);
    assertEquals(tools[0]!.name, "alpha");
    assertEquals(tools[0]!.description, "the alpha tool");
    assertEquals(tools[0]!.label, "alpha");
  });

  it("delegates execute to registry.execute and returns content with stringified output", async () => {
    const iface: ToolInterface = {
      name: "beta",
      description: "beta",
      inputSchema: {},
      outputSchema: {},
      requiredTickets: [],
      allowedAgentTypes: ["main"],
    };
    const impl: ToolImplementation = {
      interfaceName: "beta",
      priority: 10,
      async execute(input): Promise<ToolResult> {
        return { success: true, output: { received: input } };
      },
    };

    const registry = makeRegistry([iface], [impl]);
    const [tool] = toAgentTools(registry, ctx);

    const result = await tool!.execute("call-1", { foo: "bar" });
    assertEquals(result.content.length, 1);
    assertEquals(result.content[0]!.type, "text");
    // stringified JSON of { received: { foo: "bar" } }
    const text = (result.content[0] as { type: "text"; text: string }).text;
    assertEquals(text.includes('"foo":"bar"'), true);
  });

  it("returns the registry error string when ToolResult.success is false", async () => {
    const iface: ToolInterface = {
      name: "gamma",
      description: "gamma",
      inputSchema: {},
      outputSchema: {},
      requiredTickets: [],
      allowedAgentTypes: ["main"],
    };
    const impl: ToolImplementation = {
      interfaceName: "gamma",
      priority: 10,
      async execute(): Promise<ToolResult> {
        return { success: false, output: null, error: "explicit failure" };
      },
    };

    const registry = makeRegistry([iface], [impl]);
    const [tool] = toAgentTools(registry, ctx);

    const result = await tool!.execute("call-1", {});
    const text = (result.content[0] as { type: "text"; text: string }).text;
    assertEquals(text.includes("explicit failure"), true);
  });

  it("surfaces House permission denials as error content", async () => {
    const iface: ToolInterface = {
      name: "delta_write",
      description: "delta",
      inputSchema: {},
      outputSchema: {},
      requiredTickets: ["write"],
      allowedAgentTypes: ["main", "subagent"],
    };
    const impl: ToolImplementation = {
      interfaceName: "delta_write",
      priority: 10,
      async execute(): Promise<ToolResult> {
        return { success: true, output: "should not reach" };
      },
    };

    const registry = makeRegistry([iface], [impl]);
    const subagentCtx: ToolExecutionContext = {
      agentId: "sub",
      agentType: "subagent", // not allowed write per policy
      workingDir: "/tmp",
    };
    const [tool] = toAgentTools(registry, subagentCtx);

    const result = await tool!.execute("call-1", {});
    const text = (result.content[0] as { type: "text"; text: string }).text;
    assertEquals(text.toLowerCase().includes("denied"), true);
  });
});
