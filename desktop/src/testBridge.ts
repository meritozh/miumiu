// Test entry only. NSH's module stand-ins exchange JSON, so a native
// Callback cannot cross that seam. Drive the same listeners with host events.
import { MiuMiuNative as api } from "miumiu/native";
import { host } from "nsh";
import { bridge, type CoreStatus, type Listener } from "./bridge";
import type { InboxFrame, SessionFrame } from "./watch";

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

bridge.notifications = {
  permission: () => host.call("notify.permission"),
  requestPermission: () => host.call("notify.requestPermission"),
  show: async options => {
    host.post("notify.show", options);
    return true;
  },
  close: async id => host.post("notify.close", { id }),
  setBadge: async count => host.post("notify.setBadge", { count }),
  onPress: listener => host.on("notification-press", listener),
};

bridge.watchCore = listener => host.on<CoreStatus>("core", listener);
bridge.watchInbox = listener => subscription<InboxFrame>("inbox", listener);
bridge.watchSession = (id, listener) => subscription<SessionFrame>(`watch-${id}`, listener, id);

// Module stand-ins send only an error message. Restore the structured fields
// that the real JsError carries, without parsing server text in production.
for (const name of ["readLayout", "putLayout", "deleteLayout", "submitGate", "purgeSession",
  "editMemory", "confirmMemory", "forgetMemory"] as const) {
  const call = bridge[name] as (...args: unknown[]) => Promise<unknown>;
  Object.assign(bridge, {
    [name]: async (...args: unknown[]) => {
      try {
        return await call(...args);
      } catch (err) {
        if (!(err instanceof Error) || !err.message.startsWith("{")) throw err;
        const { message, code } = JSON.parse(err.message);
        throw Object.assign(new Error(message), { code });
      }
    },
  });
}
