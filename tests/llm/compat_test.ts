import { assertEquals, assertNotEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { getEnvApiKey, getModel } from "npm:@mariozechner/pi-ai";

describe("pi-ai Deno compatibility", () => {
  it("imports getModel without error", () => {
    assertEquals(typeof getModel, "function");
  });

  it("imports getEnvApiKey without error", () => {
    assertEquals(typeof getEnvApiKey, "function");
  });

  it("creates a model object for a known provider", () => {
    const model = getModel(
      "openrouter" as any,
      "anthropic/claude-sonnet-4" as any,
    );
    assertNotEquals(model, null);
    assertNotEquals(model, undefined);
  });
});
