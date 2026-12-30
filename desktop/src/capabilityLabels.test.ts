import { expect, test } from "nsh/test";
import fixture from "../../crates/miumiu-client/fixtures/desktop.json";
import { featureLabel, needsNewSession } from "./capabilityLabels";
import type { SessionCapabilities } from "./types";

test("unknown features retain their identifier", () => {
  expect(featureLabel("custom/archive")).toBe("custom/archive");
});

test("new session hints cover all tool sources and stale profiles independently", () => {
  const caps: SessionCapabilities = JSON.parse(JSON.stringify(fixture.capabilities));
  if (!("builtin" in caps.agent)) throw new Error("expected builtin");
  const { tools, skills, mcp, ontology } = caps.agent.builtin;
  if (typeof ontology !== "object" || !("ready" in ontology)) throw new Error("expected ready ontology");
  const script = skills.skills[0].scripts[0];
  const rows = [tools[0], mcp[0].tools[0], ontology.ready[0]];
  for (const row of rows) row.state = "unavailable";
  expect(needsNewSession(caps)).toBe(false);
  for (const row of rows) {
    row.state = "changed";
    expect(needsNewSession(caps)).toBe(true);
    row.state = "hiddenByMode";
  }
  skills.instructions = "nextSession";
  expect(needsNewSession(caps)).toBe(true);
  skills.instructions = "ungranted";
  script.state = { tool: "changed" };
  expect(needsNewSession(caps)).toBe(true);
  script.state = "unconfined";
  expect(needsNewSession(caps)).toBe(false);
  caps.profile.current = false;
  expect(needsNewSession(caps)).toBe(true);
});
