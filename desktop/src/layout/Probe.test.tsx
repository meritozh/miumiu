import { open, test } from "nsh/test";

test("controlled DockArea keeps input through composition and isolates a failed panel", async () => {
  const app = await open("./Probe.tsx", { width: 1100 });
  await app.waitFor("panel one");
  await app.type("editor-input", "A");
  await app.compose("editor-input", "ni");
  await app.waitFor("panel extra");
  await app.compose("editor-input", "");
  await app.type("editor-input", "你");
  await app.press("two");
  await app.waitFor("caught");
  await app.waitFor("host 1 A你");
});
