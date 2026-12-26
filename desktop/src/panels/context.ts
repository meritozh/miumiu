import type { t } from "nsh/i18n";

export interface PanelContext {
  readonly t: typeof t;
  readonly memoriesEnabled: () => boolean;
  readonly toggleMemories: () => void;
  readonly showChat: () => void;
}
