// Test entry only. NSH's module stand-ins exchange JSON, so a native
// Callback cannot cross that seam. Drive the same listeners with host events.
import { MiuMiuNative as api } from "miumiu/native";
import { host } from "nsh";
import { bridge, type Listener } from "./src/bridge";
import type { InboxFrame, SessionFrame } from "./src/watch";
import "./App";

function subscription<T>(name: string, listener: Listener<T>, session?: string) {
  let active = true;
  const stop = host.on<T>(name, listener);
  const snapshot = session
    ? api.watchSession(session, null, () => {})
    : api.watchInbox(null, () => {});
  // In tests the stand-in returns a promise for the initial JSON snapshot.
  void (snapshot as unknown as Promise<T>).then(value => {
    if (active) void listener(value);
  });
  return () => {
    active = false;
    stop();
  };
}

bridge.watchInbox = listener => subscription<InboxFrame>("inbox", listener);
bridge.watchSession = (id, listener) => subscription<SessionFrame>(`watch-${id}`, listener, id);
