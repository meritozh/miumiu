import type { bridge as daemon } from "../bridge";
import { rpcCode } from "../daemonError";
import { defaultLayout, sanitize, type LayoutDoc } from "./doc";

export function layoutPersistence(
  bridge: Pick<typeof daemon, "readLayout" | "putLayout" | "deleteLayout">,
  features: () => readonly string[],
  adopt: (doc: LayoutDoc) => void,
  report: (error: unknown) => void,
) {
  let readiness: "loading" | "ready" | "failed" = "loading";
  let generation = 0;
  let revision = 0;
  // A delete has an event revision, but the next PUT must expect absence.
  let tombstone = 0;
  let saved: string | null = null;
  let timer: number | null = null;
  let writing = false;
  let deleting = false;
  let pending: LayoutDoc | null = null;

  function cancelPending() {
    if (timer !== null) clearTimeout(timer);
    timer = null;
    pending = null;
    deleting = false;
  }

  async function read(eventRevision?: number) {
    if (writing || pending) return;
    if (readiness === "ready" && eventRevision !== undefined &&
        eventRevision <= Math.max(revision, tombstone)) return;
    // A background refresh leaves the last confirmed revision usable.
    const current = ++generation;
    let doc: LayoutDoc;
    try {
      const record = await bridge.readLayout();
      if (current !== generation) return;
      if (!Number.isSafeInteger(record.revision) || record.revision <= 0)
        throw new Error("Invalid desktop layout revision");
      doc = sanitize(record, features());
      revision = record.revision;
      tombstone = 0;
      readiness = "ready";
    } catch (error) {
      if (current !== generation) return;
      readiness = rpcCode(error) === "NotFound" ? "ready" : "failed";
      if (readiness === "failed") {
        report(error);
        // Only startup needs a fallback. A refresh must preserve local edits.
        if (saved !== null) return;
      }
      revision = 0;
      doc = defaultLayout(features());
    }
    if (deleting) {
      if (readiness === "failed") return;
      if (revision !== 0) return flush();
      deleting = false;
    }
    saved = JSON.stringify(doc);
    adopt(doc);
  }

  // Serialize mutations so an edit during a PUT uses its returned revision.
  async function flush() {
    if (writing || readiness !== "ready" || timer !== null) return;
    const reset = deleting;
    const doc = reset ? defaultLayout(features()) : pending;
    if (!doc) return;
    deleting = false;
    if (!reset) pending = null;
    const serialized = JSON.stringify(doc);
    if (!reset && serialized === saved) return;

    const current = generation;
    writing = true;
    try {
      if (reset) {
        const removed = await bridge.deleteLayout(revision);
        if (current !== generation) return;
        tombstone = removed.revision;
        revision = 0; // After a tombstone, creation again requires absence.
      } else {
        const updated = await bridge.putLayout(revision, doc);
        if (current !== generation) return;
        revision = updated.revision;
        tombstone = 0;
      }
      saved = serialized;
    } catch (error) {
      if (current !== generation) return;
      writing = false;
      cancelPending();
      const status = rpcCode(error);
      if (status !== "Conflict" && !(reset && status === "NotFound")) report(error);
      // A timeout may have committed. Never replay against an uncertain revision.
      readiness = "loading";
      await read();
      return;
    }
    writing = false;
    if (current === generation) void flush();
  }

  return {
    read,
    edit(doc: LayoutDoc) {
      if (readiness !== "ready") return;
      if (!writing) generation++; // Discard any refresh, even after this edit commits.
      pending = doc;
      if (timer !== null) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = null;
        void flush();
      }, 500);
    },
    reset() {
      cancelPending();
      deleting = true;
      // An explicit reset can wait for a safe CAS revision across reconnects.
      if (readiness !== "ready") {
        void read();
        return;
      }
      if (!writing) generation++;
      void flush();
    },
    dispose() {
      generation++;
      readiness = "loading";
      writing = false;
      tombstone = revision = 0;
      saved = null;
      cancelPending();
    },
  };
}
