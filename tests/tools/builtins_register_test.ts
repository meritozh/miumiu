import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { registerBuiltinImplementations } from "../../src/tools/builtins.ts";
import { createToolRegistry } from "../../src/tools/registry.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";
import { createHouse } from "../../src/house/broker.ts";
import type { HousePolicy } from "../../src/house/types.ts";

const policies: HousePolicy[] = [
  {
    agentType: "main",
    allowedDomains: ["shell", "read", "write", "query", "carrier"],
  },
  { agentType: "subagent", allowedDomains: ["read", "query"] },
];

describe("registerBuiltinImplementations", () => {
  it("registers read, write, edit, glob, grep with implementations", () => {
    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    registerBuiltinImplementations(registry);

    const names = registry.listAvailable().map((i) => i.name).sort();
    assertEquals(names, ["edit", "glob", "grep", "read", "write"]);
  });
});
