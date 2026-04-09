import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createToolRegistry } from "../../src/tools/registry.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";
import { createHouse } from "../../src/house/broker.ts";
import type { HousePolicy } from "../../src/house/types.ts";
import type {
  ToolImplementation,
  ToolInterface,
  ToolResult,
} from "../../src/tools/types.ts";

const testInterface: ToolInterface = {
  name: "test_tool",
  description: "A test tool",
  inputSchema: {},
  outputSchema: {},
  requiredTickets: ["read"],
  allowedAgentTypes: ["main", "subagent"],
};

const testImpl: ToolImplementation = {
  interfaceName: "test_tool",
  priority: 10,
  async execute(): Promise<ToolResult> {
    return { success: true, output: "test result" };
  },
};

const policies: HousePolicy[] = [
  {
    agentType: "main",
    allowedDomains: ["shell", "read", "write", "query", "carrier"],
  },
  { agentType: "subagent", allowedDomains: ["read", "query"] },
];

describe("ToolRegistry", () => {
  it("registers interface and implementation", () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    registry.registerInterface(testInterface);
    registry.registerImplementation(testImpl);

    const iface = registry.getInterface("test_tool");
    assertEquals(iface?.name, "test_tool");
  });

  it("executes tool through House + hooks pipeline", async () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    registry.registerInterface(testInterface);
    registry.registerImplementation(testImpl);

    const result = await registry.execute("test_tool", {}, {
      agentId: "agent-1",
      agentType: "main",
      workingDir: "/tmp",
    });

    assertEquals(result.success, true);
    assertEquals(result.output, "test result");
  });

  it("rejects execution when House denies permission", async () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    const writeInterface: ToolInterface = {
      name: "write_tool",
      description: "Write tool",
      inputSchema: {},
      outputSchema: {},
      requiredTickets: ["write"],
      allowedAgentTypes: ["main", "subagent"],
    };
    const writeImpl: ToolImplementation = {
      interfaceName: "write_tool",
      priority: 10,
      async execute(): Promise<ToolResult> {
        return { success: true, output: "written" };
      },
    };

    registry.registerInterface(writeInterface);
    registry.registerImplementation(writeImpl);

    const result = await registry.execute("write_tool", {}, {
      agentId: "agent-2",
      agentType: "subagent",
      workingDir: "/tmp",
    });

    assertEquals(result.success, false);
    assertEquals(result.error?.includes("denied"), true);
  });

  it("selects highest priority implementation", async () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    registry.registerInterface(testInterface);
    registry.registerImplementation({
      interfaceName: "test_tool",
      priority: 5,
      async execute(): Promise<ToolResult> {
        return { success: true, output: "low priority" };
      },
    });
    registry.registerImplementation({
      interfaceName: "test_tool",
      priority: 20,
      async execute(): Promise<ToolResult> {
        return { success: true, output: "high priority" };
      },
    });

    const result = await registry.execute("test_tool", {}, {
      agentId: "agent-1",
      agentType: "main",
      workingDir: "/tmp",
    });

    assertEquals(result.output, "high priority");
  });

  it("rejects execution for disallowed agent type", async () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    const mainOnlyInterface: ToolInterface = {
      name: "admin_tool",
      description: "Main only",
      inputSchema: {},
      outputSchema: {},
      requiredTickets: [],
      allowedAgentTypes: ["main"],
    };
    registry.registerInterface(mainOnlyInterface);
    registry.registerImplementation({
      interfaceName: "admin_tool",
      priority: 10,
      async execute(): Promise<ToolResult> {
        return { success: true, output: "admin" };
      },
    });

    const result = await registry.execute("admin_tool", {}, {
      agentId: "agent-2",
      agentType: "subagent",
      workingDir: "/tmp",
    });

    assertEquals(result.success, false);
  });

  it("emits tool:before and tool:after hooks", async () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);
    const events: string[] = [];

    engine.on("tool:before", "after", (e) => {
      events.push(e.name);
    });
    engine.on("tool:after", "after", (e) => {
      events.push(e.name);
    });

    registry.registerInterface(testInterface);
    registry.registerImplementation(testImpl);

    await registry.execute("test_tool", {}, {
      agentId: "agent-1",
      agentType: "main",
      workingDir: "/tmp",
    });

    assertEquals(events.includes("tool:before"), true);
    assertEquals(events.includes("tool:after"), true);
  });

  it("lists available tools", () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    registry.registerInterface(testInterface);
    registry.registerImplementation(testImpl);

    const tools = registry.listAvailable();
    assertEquals(tools.length, 1);
    assertEquals(tools[0]!.name, "test_tool");
  });
});
