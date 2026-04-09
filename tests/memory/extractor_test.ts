import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import {
  createLlmExtractor,
  fallbackExtract,
} from "../../src/memory/extractor.ts";

describe("fallbackExtract", () => {
  it("wraps raw text as a single candidate", () => {
    const candidates = fallbackExtract("User prefers dark mode");
    assertEquals(candidates.length, 1);
    assertEquals(candidates[0]!.content, "User prefers dark mode");
    assertEquals(candidates[0]!.kind, "user");
    assertEquals(candidates[0]!.summary, null);
  });
});

describe("createLlmExtractor", () => {
  it("falls back when router is null", async () => {
    const extractor = createLlmExtractor(null);
    const candidates = await extractor("User likes coffee");
    assertEquals(candidates.length, 1);
    assertEquals(candidates[0]!.content, "User likes coffee");
  });
});
