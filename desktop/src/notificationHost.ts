import { effect } from "nsh";
import { t } from "nsh/i18n";
import { bridge } from "./bridge";
import { noticeId, pressTarget, stepNotifications, type Notice, type NotifyLedger } from "./desktopNotifications";
import { badgeCount, notifySnapshot, routeNotificationPress } from "./store";

function bodyFor(notice: Notice): string {
  switch (notice) {
    case "approval": return t("notifications.approval");
    case "question": return t("notifications.question");
    case "confirmEffect": return t("notifications.confirmEffect");
    case "turnFailed": return t("notifications.turnFailed");
    case "replyReady": return t("notifications.replyReady");
  }
}

export function startNotifications(): () => void {
  let ledger: NotifyLedger | null = null;
  let lastBadge: number | null = null;
  effect(() => {
    const snap = notifySnapshot();
    const next = stepNotifications(ledger, snap);
    ledger = next.ledger;
    for (const action of next.actions) {
      const id = noticeId(action.root);
      if (action.kind === "close") {
        void bridge.notifications.close(id);
        continue;
      }
      const session = snap.sessions.find(s => s.head.id === action.root);
      const title = session?.title || t("session.untitled");
      void bridge.notifications.show({ id, title, body: bodyFor(action.notice), silent: action.silent });
    }
  });
  effect(() => {
    const count = badgeCount();
    if (count === lastBadge) return;
    lastBadge = count;
    void bridge.notifications.setBadge(count);
  });
  const stopPress = bridge.notifications.onPress(({ id }) => {
    const target = pressTarget(ledger, id);
    if (target) routeNotificationPress(target);
  });
  return () => {
    stopPress();
    if (ledger) {
      for (const root of Object.keys(ledger.shown)) void bridge.notifications.close(noticeId(root));
      ledger = null;
    }
    void bridge.notifications.setBadge(0);
  };
}
