import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { join } from "node:path";
import { promoteToKnowledge } from "../../src/daemon/knowledge_writer.ts";
import type { MemoryRecord } from "../../src/memory/types.ts";
import type { RuntimePaths } from "../../src/memory/paths.ts";

function tempKnowledgeDir(): { paths: RuntimePaths; cleanup: () => void } {
  const root = Deno.makeTempDirSync({ prefix: "miumiu-knowledge-test-" });
  const paths = {
    root,
    config: join(root, "config.json"),
    stateDir: join(root, "state"),
    memoryDb: join(root, "state/memory.db"),
    dataDir: join(root, "data"),
    memoryDir: join(root, "data/memory"),
    knowledgeDir: join(root, "data/memory/knowledge"),
    agentsDir: join(root, "data/memory/agents"),
    conversationsDir: join(root, "data/memory/conversations"),
    profileMd: join(root, "data/memory/profile.md"),
    indexMd: join(root, "data/memory/index.md"),
    runDir: join(root, "run"),
    pidFile: join(root, "run/miumiu.pid"),
    daemonLog: join(root, "run/daemon.log"),
    skillsDir: join(root, "skills"),
    hooksDir: join(root, "hooks"),
  } satisfies RuntimePaths;
  return {
    paths,
    cleanup: () => {
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    },
  };
}

function makeRecord(overrides: Partial<MemoryRecord> = {}): MemoryRecord {
  return {
    memoryId: "00000000-0000-0000-0000-000000000001",
    kind: "user",
    content: "The user prefers concise responses.",
    summary: "Prefers concise responses",
    tier: "long",
    status: "active",
    sourceType: "chat",
    importanceScore: 0.92,
    coreIdentityScore: 0.35,
    mentionCount: 5,
    reuseCount: 3,
    confidence: 0.9,
    stabilityScore: 0.8,
    contradictionRisk: 0.05,
    firstSeenAtTs: 1712800000000,
    lastSeenAtTs: 1712886400000,
    lastUsedAtTs: 1712886400000,
    originEventId: null,
    ...overrides,
  };
}

describe("promoteToKnowledge", () => {
  it("writes a markdown file named <memoryId>.md to knowledgeDir", () => {
    const { paths, cleanup } = tempKnowledgeDir();
    try {
      const record = makeRecord();
      promoteToKnowledge(paths, record);
      const filename = `${record.memoryId}.md`;
      const filePath = join(paths.knowledgeDir, filename);
      const exists = (() => {
        try {
          Deno.statSync(filePath);
          return true;
        } catch {
          return false;
        }
      })();
      assertEquals(exists, true);
    } finally {
      cleanup();
    }
  });

  it("output contains frontmatter with all 10 required fields", () => {
    const { paths, cleanup } = tempKnowledgeDir();
    try {
      const record = makeRecord();
      promoteToKnowledge(paths, record);
      const filePath = join(paths.knowledgeDir, `${record.memoryId}.md`);
      const content = Deno.readTextFileSync(filePath);
      const frontmatterMatch = content.match(/^---\n([\s\S]*?)\n---\n/);
      assertEquals(frontmatterMatch !== null, true);
      const frontmatter = frontmatterMatch![1]!;
      assertEquals(frontmatter.includes(`memoryId: ${record.memoryId}`), true);
      assertEquals(frontmatter.includes("kind: user"), true);
      assertEquals(frontmatter.includes("tier: long"), true);
      assertEquals(frontmatter.includes("promotedAt:"), true);
      assertEquals(frontmatter.includes("firstSeen:"), true);
      assertEquals(frontmatter.includes("lastSeen:"), true);
      assertEquals(frontmatter.includes("mentionCount: 5"), true);
      assertEquals(frontmatter.includes("reuseCount: 3"), true);
      assertEquals(frontmatter.includes("importanceScore: 0.92"), true);
      assertEquals(frontmatter.includes("coreIdentityScore: 0.35"), true);
    } finally {
      cleanup();
    }
  });

  it("body contains the record's content after the frontmatter", () => {
    const { paths, cleanup } = tempKnowledgeDir();
    try {
      const record = makeRecord({
        content: "The user's favorite color is blue.",
        summary: "Favorite color: blue",
      });
      promoteToKnowledge(paths, record);
      const content = Deno.readTextFileSync(
        join(paths.knowledgeDir, `${record.memoryId}.md`),
      );
      const parts = content.split(/\n---\n/);
      assertEquals(parts.length >= 2, true);
      const body = parts[1]!;
      assertEquals(body.includes("The user's favorite color is blue."), true);
    } finally {
      cleanup();
    }
  });

  it("is idempotent: writing the same record twice produces identical bytes", () => {
    const { paths, cleanup } = tempKnowledgeDir();
    try {
      const record = makeRecord();
      const nowTs = 1712900000000;
      promoteToKnowledge(paths, record, nowTs);
      const first = Deno.readTextFileSync(
        join(paths.knowledgeDir, `${record.memoryId}.md`),
      );
      promoteToKnowledge(paths, record, nowTs);
      const second = Deno.readTextFileSync(
        join(paths.knowledgeDir, `${record.memoryId}.md`),
      );
      assertEquals(first, second);
    } finally {
      cleanup();
    }
  });

  it("two different records produce two different files", () => {
    const { paths, cleanup } = tempKnowledgeDir();
    try {
      const a = makeRecord({
        memoryId: "00000000-0000-0000-0000-0000000000aa",
      });
      const b = makeRecord({
        memoryId: "00000000-0000-0000-0000-0000000000bb",
      });
      promoteToKnowledge(paths, a);
      promoteToKnowledge(paths, b);
      const aExists = (() => {
        try {
          Deno.statSync(join(paths.knowledgeDir, `${a.memoryId}.md`));
          return true;
        } catch {
          return false;
        }
      })();
      const bExists = (() => {
        try {
          Deno.statSync(join(paths.knowledgeDir, `${b.memoryId}.md`));
          return true;
        } catch {
          return false;
        }
      })();
      assertEquals(aExists, true);
      assertEquals(bExists, true);
    } finally {
      cleanup();
    }
  });
});
