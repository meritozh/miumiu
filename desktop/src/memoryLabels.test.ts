import { setLocale } from "nsh/i18n";
import { expect, test } from "nsh/test";
import {
  distillationErrorLabel,
  formatMemoryTime,
  memoryClassLabel,
  memoryTierLabel,
  memorySourceText,
} from "./memoryLabels";

import { excerpt } from "./watch";

test("only a decline with a reason has a verdict excerpt", () => {
  const row = { kind: "verdict", gate: "g", seq: 4, turn: 1, atMs: 1004, byOwner: true } as const;
  expect(excerpt({ ...row, verdict: { answer: { declineWithReason: "Read only" } } })).toBe("Read only");
  expect(excerpt({ ...row, verdict: { answer: "decline" } })).toBe("");
});

// Sources as `MemorySourceView` serializes them.
test("a memory's source shows its excerpt, or what became of it", () => {
  const source = { sessionId: "s1", sequence: 3 };
  expect(memorySourceText({ ...source, state: "available", excerpt: "I live in Lyon" })).toBe("I live in Lyon");
  expect(memorySourceText({ ...source, state: "available" })).toBe("(The original is too long to excerpt.)");
  expect(memorySourceText({ ...source, state: "expired" })).toBe("Original expired");
});

test("a memory's revision time is shown to the minute", () => {
  const ms = new Date(2026, 11, 3, 9, 5, 42).getTime();
  expect(formatMemoryTime(ms)).toBe("Dec 3, 2026, 9:05 AM");
});

test("each distillation failure has a content-free explanation", () => {
  expect(distillationErrorLabel("service")).toBe("The memory model service is temporarily unavailable.");
  expect(distillationErrorLabel("rejected")).toBe("The memory model rejected the distillation request.");
  expect(distillationErrorLabel("reply")).toBe("The memory model returned an unusable distillation reply.");
  expect(distillationErrorLabel("route")).toBe("The memory model route is unavailable or untrusted.");
  expect(distillationErrorLabel("storage")).toBe("Could not read or save conversation state for distillation.");
});

// Last: the language stays Chinese until `setLocale(null)` takes effect.
test("in Chinese the labels and the time follow the language", () => {
  setLocale("zh");
  try {
    expect(memoryClassLabel("personal")).toBe("个人");
    expect(memoryTierLabel("owner_stated")).toBe("手写");
    expect(memorySourceText({ sessionId: "s1", sequence: 3, state: "expired" })).toBe("原文已过期");
    expect(formatMemoryTime(new Date(2026, 11, 3, 9, 5, 42).getTime())).toBe("2026年12月3日 09:05");
  } finally {
    setLocale(null);
  }
});
