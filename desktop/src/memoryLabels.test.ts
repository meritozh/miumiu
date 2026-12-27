import { setLocale } from "nsh/i18n";
import { expect, test } from "nsh/test";
import {
  formatMemoryTime,
  memoryClassLabel,
  memoryOriginLabel,
  memorySourceText,
} from "./memoryLabels";

// Sources as `MemorySourceView` serializes them.
test("a memory's source shows its excerpt, or what became of it", () => {
  const source = { sessionId: "s1", sequence: 3 };
  expect(memorySourceText({ ...source, state: "available", excerpt: "I live in Lyon" })).toBe("I live in Lyon");
  expect(memorySourceText({ ...source, state: "available" })).toBe("(The original is too long to excerpt.)");
  expect(memorySourceText({ ...source, state: "expired" })).toBe("Original expired");
  expect(memorySourceText({ ...source, state: "purged" })).toBe("Purged");
});

test("a memory's revision time is shown to the minute", () => {
  const ms = new Date(2026, 11, 3, 9, 5, 42).getTime();
  expect(formatMemoryTime(ms)).toBe("Dec 3, 2026, 9:05 AM");
});

// Last: the language stays Chinese until `setLocale(null)` takes effect.
test("in Chinese the labels and the time follow the language", () => {
  setLocale("zh");
  try {
    expect(memoryClassLabel("personal")).toBe("个人");
    expect(memoryOriginLabel("owner")).toBe("手写");
    expect(memorySourceText({ sessionId: "s1", sequence: 3, state: "expired" })).toBe("原文已过期");
    expect(formatMemoryTime(new Date(2026, 11, 3, 9, 5, 42).getTime())).toBe("2026年12月3日 09:05");
  } finally {
    setLocale(null);
  }
});
