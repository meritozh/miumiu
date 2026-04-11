import { assert, assertEquals } from "jsr:@std/assert";
import { afterEach, describe, it } from "jsr:@std/testing/bdd";
import {
  bootstrapDirectories,
  resolveRuntimePaths,
} from "../../src/memory/paths.ts";

describe("resolveRuntimePaths", () => {
  it("resolves all canonical paths from a root", () => {
    const paths = resolveRuntimePaths("/tmp/test-miumiu");
    assertEquals(paths.root, "/tmp/test-miumiu");
    assertEquals(paths.config, "/tmp/test-miumiu/config.json");
    assertEquals(paths.stateDir, "/tmp/test-miumiu/state");
    assertEquals(paths.memoryDb, "/tmp/test-miumiu/state/memory.db");
    assertEquals(paths.knowledgeDir, "/tmp/test-miumiu/data/memory/knowledge");
    assertEquals(paths.profileMd, "/tmp/test-miumiu/data/memory/profile.md");
    assertEquals(paths.indexMd, "/tmp/test-miumiu/data/memory/index.md");
    assertEquals(paths.agentsDir, "/tmp/test-miumiu/data/memory/agents");
    assertEquals(
      paths.conversationsDir,
      "/tmp/test-miumiu/data/memory/conversations",
    );
    assertEquals(paths.runDir, "/tmp/test-miumiu/run");
    assertEquals(paths.pidFile, "/tmp/test-miumiu/run/miumiu.pid");
    assertEquals(paths.daemonLog, "/tmp/test-miumiu/run/daemon.log");
    assertEquals(paths.skillsDir, "/tmp/test-miumiu/skills");
    assertEquals(paths.hooksDir, "/tmp/test-miumiu/hooks");
  });
});

describe("bootstrapDirectories", () => {
  const testRoot = `/tmp/miumiu-test-${Date.now()}`;

  afterEach(() => {
    try {
      Deno.removeSync(testRoot, { recursive: true });
    } catch {
      // ignore if already gone
    }
  });

  it("creates the full directory tree", () => {
    const paths = resolveRuntimePaths(testRoot);
    bootstrapDirectories(paths);

    const dirs = [
      paths.stateDir,
      paths.knowledgeDir,
      paths.agentsDir,
      paths.conversationsDir,
      paths.runDir,
      paths.skillsDir,
      paths.hooksDir,
    ];

    for (const dir of dirs) {
      const stat = Deno.statSync(dir);
      assert(stat.isDirectory, `Expected ${dir} to be a directory`);
    }
  });

  it("is idempotent", () => {
    const paths = resolveRuntimePaths(testRoot);
    bootstrapDirectories(paths);
    bootstrapDirectories(paths); // second call should not throw
  });
});
