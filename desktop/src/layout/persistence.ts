import type { bridge as daemon } from "../bridge";
import { httpStatus } from "../daemonError";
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

  async function read() {
    if (writing || pending || deleting) return;
    const current = ++generation;
    readiness = "loading";
    let doc: LayoutDoc;
    try {
      const record = await bridge.readLayout();
      if (current !== generation) return;
      if (!Number.isSafeInteger(record.revision) || record.revision <= 0)
        throw new Error("Invalid desktop layout revision");
      doc = sanitize(record, features());
      revision = record.revision;
      readiness = "ready";
    } catch (error) {
      if (current !== generation) return;
      readiness = httpStatus(error) === 404 ? "ready" : "failed";
      if (readiness === "failed") {
        report(error);
        // Only startup needs a fallback. A refresh must preserve local edits.
        if (saved !== null) return;
      }
      revision = 0;
      doc = defaultLayout(features());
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
        await bridge.deleteLayout(revision);
        revision = 0; // After a tombstone, creation again requires absence.
      } else {
        revision = (await bridge.putLayout(revision, doc)).revision;
      }
      saved = serialized;
    } catch (error) {
      if (current !== generation) return;
      writing = false;
      cancelPending();
      const status = httpStatus(error);
      if (status !== 409 && !(reset && status === 404)) report(error);
      // A timeout may have committed. Never replay against an uncertain revision.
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
      pending = doc;
      if (timer !== null) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = null;
        void flush();
      }, 500);
    },
    reset() {
      cancelPending();
      if (readiness !== "ready") return;
      deleting = true;
      void flush();
    },
    dispose() {
      generation++;
      readiness = "loading";
      cancelPending();
    },
  };
}
