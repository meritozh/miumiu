import { expect, test } from "nsh/test";
import { PANELS, registerPanels } from "./registry";

test("a duplicate cannot replace a compiled panel", () => {
  let message = "";
  try {
    registerPanels([...Object.values(PANELS), PANELS.chat]);
  } catch (error) {
    message = String(error);
  }
  expect(message.includes("Duplicate panel: chat")).toBe(true);
});
