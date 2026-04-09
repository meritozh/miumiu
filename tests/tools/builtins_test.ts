import { assert, assertEquals } from "jsr:@std/assert";
import { afterEach, describe, it } from "jsr:@std/testing/bdd";
import { createToolRegistry } from "../../src/tools/registry.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";
import { createHouse } from "../../src/house/broker.ts";
import { BUILTIN_INTERFACES } from "../../src/tools/interfaces/builtins.ts";
import {
  createReadTool,
  createWriteTool,
} from "../../src/tools/implementations/file_tools.ts";
import {
  createGlobTool,
  createGrepTool,
} from "../../src/tools/implementations/search_tools.ts";
import type { HousePolicy } from "../../src/house/types.ts";

const policies: HousePolicy[] = [
  {
    agentType: "main",
    allowedDomains: ["shell", "read", "write", "query", "carrier"],
  },
];

describe("built-in tool interfaces", () => {
  it("defines all 9 tool interfaces", () => {
    const names = BUILTIN_INTERFACES.map((i) => i.name);
    assert(names.includes("read"));
    assert(names.includes("write"));
    assert(names.includes("edit"));
    assert(names.includes("glob"));
    assert(names.includes("grep"));
    assert(names.includes("task"));
    assert(names.includes("web_search"));
    assert(names.includes("web_fetch"));
    assert(names.includes("notebook"));
  });
});

describe("read tool", () => {
  const testDir = `/tmp/miumiu-tool-test-${Date.now()}`;

  afterEach(() => {
    try {
      Deno.removeSync(testDir, { recursive: true });
    } catch { /* ignore */ }
  });

  it("reads a file", async () => {
    Deno.mkdirSync(testDir, { recursive: true });
    Deno.writeTextFileSync(`${testDir}/test.txt`, "hello world");

    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    for (const iface of BUILTIN_INTERFACES) {
      registry.registerInterface(iface);
    }
    registry.registerImplementation(createReadTool());

    const result = await registry.execute(
      "read",
      { path: `${testDir}/test.txt` },
      { agentId: "a1", agentType: "main", workingDir: testDir },
    );

    assertEquals(result.success, true);
    assertEquals(result.output, "hello world");
  });
});

describe("write tool", () => {
  const testDir = `/tmp/miumiu-tool-test-${Date.now()}`;

  afterEach(() => {
    try {
      Deno.removeSync(testDir, { recursive: true });
    } catch { /* ignore */ }
  });

  it("writes a file", async () => {
    Deno.mkdirSync(testDir, { recursive: true });

    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    for (const iface of BUILTIN_INTERFACES) {
      registry.registerInterface(iface);
    }
    registry.registerImplementation(createWriteTool());

    const result = await registry.execute(
      "write",
      { path: `${testDir}/out.txt`, content: "written content" },
      { agentId: "a1", agentType: "main", workingDir: testDir },
    );

    assertEquals(result.success, true);
    const content = Deno.readTextFileSync(`${testDir}/out.txt`);
    assertEquals(content, "written content");
  });
});

describe("glob tool", () => {
  const testDir = `/tmp/miumiu-tool-test-${Date.now()}`;

  afterEach(() => {
    try {
      Deno.removeSync(testDir, { recursive: true });
    } catch { /* ignore */ }
  });

  it("finds files by pattern", async () => {
    Deno.mkdirSync(`${testDir}/sub`, { recursive: true });
    Deno.writeTextFileSync(`${testDir}/a.ts`, "");
    Deno.writeTextFileSync(`${testDir}/b.txt`, "");
    Deno.writeTextFileSync(`${testDir}/sub/c.ts`, "");

    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    for (const iface of BUILTIN_INTERFACES) {
      registry.registerInterface(iface);
    }
    registry.registerImplementation(createGlobTool());

    const result = await registry.execute(
      "glob",
      { pattern: "**/*.ts", path: testDir },
      { agentId: "a1", agentType: "main", workingDir: testDir },
    );

    assertEquals(result.success, true);
    const files = result.output as string[];
    assertEquals(files.length, 2);
  });
});

describe("grep tool", () => {
  const testDir = `/tmp/miumiu-tool-test-${Date.now()}`;

  afterEach(() => {
    try {
      Deno.removeSync(testDir, { recursive: true });
    } catch { /* ignore */ }
  });

  it("searches file content", async () => {
    Deno.mkdirSync(testDir, { recursive: true });
    Deno.writeTextFileSync(
      `${testDir}/a.ts`,
      "const foo = 1;\nconst bar = 2;",
    );
    Deno.writeTextFileSync(`${testDir}/b.ts`, "const baz = 3;");

    const engine = createHookEngine();
    const house = createHouse(policies, engine);
    const registry = createToolRegistry(house, engine);

    for (const iface of BUILTIN_INTERFACES) {
      registry.registerInterface(iface);
    }
    registry.registerImplementation(createGrepTool());

    const result = await registry.execute(
      "grep",
      { pattern: "foo", path: testDir },
      { agentId: "a1", agentType: "main", workingDir: testDir },
    );

    assertEquals(result.success, true);
    const matches = result.output as Array<
      { file: string; line: number; text: string }
    >;
    assertEquals(matches.length, 1);
    assert(matches[0]!.text.includes("foo"));
  });
});
