import { assert, assertEquals } from "jsr:@std/assert";
import { afterEach, describe, it } from "jsr:@std/testing/bdd";
import {
  listKnowledge,
  readKnowledge,
  writeKnowledge,
} from "../../src/memory/knowledge.ts";

describe("knowledge base", () => {
  const testDir = `/tmp/miumiu-kb-test-${Date.now()}`;

  afterEach(() => {
    try {
      Deno.removeSync(testDir, { recursive: true });
    } catch { /* ignore */ }
  });

  it("writes and reads a knowledge file", () => {
    writeKnowledge(testDir, "preferences.md", "# Preferences\n\n- Dark mode");
    const content = readKnowledge(testDir, "preferences.md");
    assertEquals(content, "# Preferences\n\n- Dark mode");
  });

  it("lists knowledge files", () => {
    writeKnowledge(testDir, "a.md", "content a");
    writeKnowledge(testDir, "b.md", "content b");
    const files = listKnowledge(testDir);
    assert(files.includes("a.md"));
    assert(files.includes("b.md"));
    assertEquals(files.length, 2);
  });

  it("returns null for non-existent file", () => {
    const content = readKnowledge(testDir, "nonexistent.md");
    assertEquals(content, null);
  });
});
