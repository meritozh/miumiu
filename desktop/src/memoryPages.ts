import type { MemoryClass, MemoryPage, MemoryView } from "./types";

export type MemorySectionKey = "review" | MemoryClass;
export const MEMORY_SECTIONS: readonly MemorySectionKey[] = [
  "review", "personal", "feedback", "project", "knowledge",
];
export const MEMORY_PAGE_SIZE = 50;
export const pending = (m: MemoryView): boolean =>
  m.tier === "observed" || m.tier === "inferred";

export interface MemoryQuery {
  review: boolean;
  class: MemoryClass | null;
  after: string | null;
  limit: number;
}

export interface MemorySlice {
  items: MemoryView[];
  next: string | null;
  seen: string[];
  loading: boolean;
  error: string | null;
}

export function emptySlice(): MemorySlice {
  return { items: [], next: null, seen: [], loading: false, error: null };
}

export function emptySections(): Record<MemorySectionKey, MemorySlice> {
  return {
    review: emptySlice(), personal: emptySlice(), feedback: emptySlice(),
    project: emptySlice(), knowledge: emptySlice(),
  };
}

export function sectionQuery(key: MemorySectionKey, after: string | null): MemoryQuery {
  return { review: key === "review", class: key === "review" ? null : key, after, limit: MEMORY_PAGE_SIZE };
}

function mergePage(key: MemorySectionKey, slice: MemorySlice, page: MemoryPage): MemorySlice {
  const next = page.next ?? null;
  const items = slice.items.slice();
  const ids = new Set(items.map(m => m.id));
  for (const memory of page.memories) {
    if (key !== "review" && pending(memory)) continue;
    if (ids.has(memory.id)) continue;
    ids.add(memory.id);
    items.push(memory);
  }
  const seen = next === null ? slice.seen : [...slice.seen, next];
  return { items, next, seen, loading: false, error: null };
}

export function firstSlice(key: MemorySectionKey, page: MemoryPage): MemorySlice {
  return mergePage(key, emptySlice(), page);
}

export function appendPage(
  key: MemorySectionKey,
  slice: MemorySlice,
  page: MemoryPage,
  repeatedCursorMessage: string,
): MemorySlice {
  if (page.next != null && slice.seen.includes(page.next)) throw new Error(repeatedCursorMessage);
  return mergePage(key, slice, page);
}

export function sectionHeading(slice: MemorySlice): { count: number; more: boolean } {
  return { count: slice.items.length, more: slice.next !== null };
}
