# MiuMiu TUI design contract

This document records the design choices behind MiuMiu's transcript-first terminal UI. It is a product contract, not a request to copy another product's visual brand.

## Research basis

The reference implementation is xAI's official [Grok Build repository](https://github.com/xai-org/grok-build), inspected at public mirror commit [`be713136`](https://github.com/xai-org/grok-build/commit/be713136d2a69080743a3f6b3c72077057e5948f) and extracted source revision [`5d08d7e`](https://github.com/xai-org/grok-build/blob/be713136d2a69080743a3f6b3c72077057e5948f/SOURCE_REV). xAI's [open-source announcement](https://x.ai/news/grok-build-open-source) specifically identifies the TUI renderer, prompt input, plan display, and inline diffs as reusable components.

The useful lessons are implementation contracts:

- one root view owns input routing and draw state;
- the transcript is made of stable typed blocks updated in place while streaming;
- theme colors have semantic roles instead of component-local meanings;
- the footer describes actions that are valid in the current state;
- overlays and blocking surfaces own keys before the content beneath them;
- terminal behavior is verified at narrow, normal, and wide sizes.

MiuMiu already has durable typed conversation records and stable timeline keys. Those remain the authority. The TUI projects them into a presentation and never replaces runtime, permission, tool, or persistence behavior.

## Visual thesis: quiet workshop

The canvas is neutral charcoal. Most text stays quiet. Warm coral identifies MiuMiu and the user's point of focus; cool jade identifies live work; green, amber, and red are reserved for outcomes. This is intentionally MiuMiu's palette, not Grok's.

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

## Landed and deferred

The first slice centralizes semantic chat colors, establishes the quiet-workshop shell, consolidates runtime details, adds state-derived action and work summaries, and implements the safe key ladder. It deliberately keeps durable conversation projection, commands, providers, tools, memory, and permissions unchanged.

Deferred work includes terminal color-capability quantization, shared action metadata for `/help`, full render goldens or PTY tests, a durable prompt queue, and typed approval or question cards. A prompt queue must be owned per session by the runtime and persisted; it must not be a TUI-local vector.
