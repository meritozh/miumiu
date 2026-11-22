# Terminal chat

Status: shipped

The terminal client presents the durable session transcript as typed, foldable blocks. The focused composer or the innermost overlay owns keyboard input.

The canvas is neutral charcoal. Most text stays quiet. Warm coral identifies MiuMiu and the user's point of focus; cool jade identifies live work; green, amber, and red are reserved for outcomes.

The hierarchy has four parts:

1. A slim identity line names the session state and current route.
2. A contextual action line exposes only valid keys.
3. An unboxed timeline gives durable conversation the largest area.
4. A single rounded composer is the primary interactive surface.

Runtime details are one consolidated outline shown on demand. Tool calls and thinking stay typed, grouped, foldable, and inspectable in the timeline.

## Interaction ladder

Keys are resolved from the innermost state outward.

`Esc`:

1. Close a detail, session, command, or file surface.
2. Abort active work while preserving the draft.
3. Return focus to the composer.
4. On an idle nonempty draft, require an unmodified `Enter` within 5 seconds to clear.

`Ctrl+C`:

1. Close an overlay or session picker.
2. Abort active work without quitting and preserve the draft.
3. On an idle nonempty draft, require an unmodified `Enter` within 5 seconds to clear.
4. On an idle empty composer, require an unmodified `Enter` within 5 seconds to quit.

Confirmation hints expire through the event loop even when no input arrives. Confirmation deliberately uses a different key so terminal auto-repeat cannot satisfy it. Modified-Enter reporting varies by terminal, so the confirmation window is long enough to release the initiating chord before pressing Enter. One gesture must never both cancel work and exit the application.

Persistent work management and delivery review are available in the [desktop client](desktop-client.md). The [TUI input handler](../../src/transport/tui/app.rs) implements the confirmation ladder.
