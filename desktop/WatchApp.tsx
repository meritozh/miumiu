// Install the headless callback adapters before the root registers listeners.
import "./src/testBridge";
import "./App";

import { host } from "nsh";
import type { GateLocator } from "./src/inboxTriage";
import { openGate, routeNotificationPress } from "./src/store";

// Replay a selection that was captured before the inbox changed.
host.on<GateLocator>("open-gate", locator => { openGate(locator); });
host.on<GateLocator>("captured-gate-press", locator => routeNotificationPress({ kind: "gate", locator }));
