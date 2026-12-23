---
title: "ADR 0009: Progressive Typing into the Focused Window"
description: "Type the committed live transcript into the focused window while the user speaks — append-only TextStream contract, focus guard, fallback rules and telemetry."
---

# ADR 0009: Progressive Typing into the Focused Window

## Status

Accepted — 2026-12-23. Builds on the live path from issue #22, the embedded
streaming engine ([ADR 0007](./0007-transcribe-cpp-streaming-engine.md)) and the
remote live adapters ([ADR 0008](./0008-remote-live-websocket-adapters.md)).

## Context

Live decoding only shortens the wait after the stop unless the text reaches the
window the user is typing in while they speak. The delivery port was one-shot:
`TextSink::deliver(&text)` ran once at the end, and the only incremental-capable
method (`Type` / `Wtype`) had no contract that its input was append-only. The
native wgpu overlay does not render text, and it is not where the user types.

## Decision

- **Setting `progressive_typing`**, default **ON** (including old
  `settings.json` without the field). It only takes effect with a typing method
  (`Type` or `Wtype`); with `Paste` / `Ctrl+Shift+V` progressive mode is off,
  never silently switched to a different method.
- **Append-only `TextStream` port** (`crates/wren-core/src/ports.rs`):
  `TextSink::start_stream() -> Result<Arc<dyn TextStream>, PortError>` opens a
  stream when the configured method/platform/setting allows it, capturing the
  focused window at session start; otherwise it returns the typed
  `PortError::ProgressiveUnsupported` (the default) and the session uses the
  single delivery. `TextStream` has `commit(delta)`, `finish()` and `abort()`.
  A `commit` after `finish`/`abort` (or after a failure) is a no-op.
- **Committed only, never tentative.** The live feeder observes
  `LiveStream::partial().committed` after each fed block. Only the growth over
  what was already typed is sent to `commit`; `tentative` is never shown or
  typed. Providers that commit nothing until finalize simply produce no
  progressive text.
- **Append-only validation.** The core checks the engine's committed prefix
  starts with what was already typed. A shrinking or revising prefix halts
  progressive mode (the stream is aborted; nothing is backspaced or retyped).
- **Focus guard.** Before every `commit`, the adapter compares the current
  focused-window token with the one captured at open. On X11 the token is
  `_NET_ACTIVE_WINDOW` via `x11rb`; a mismatch returns a delivery error and
  closes the stream, so the session falls back at the stop. On platforms /
  Wayland sessions without an observable active window the guard is
  unavailable and `start_stream` returns `ProgressiveUnsupported` (normal
  delivery still works, including `Wtype`). Compositor-specific focus probes
  can be added behind the same guard later.
- **Stop and fallback.** After finalize (or the batch fallback) produces the
  final transcript:
  - If the stream is active and the final text starts with the typed prefix,
    only the remaining suffix is committed, then `finish()`.
  - Otherwise progressive mode stops and the stop makes **one** configured
    `TextSink::deliver` call with the untyped text: the full transcript when
    nothing was typed or the final text does not start with the typed prefix,
    or the remaining suffix when a previously typed prefix still matches — so
    the prefix is never duplicated.
  - A live failure that falls back to batch keeps the typed prefix and
    continues with the batch text when it agrees.
- **Escape (`cancel`)** aborts the text stream at once, including if the stop
  path already took the progressive state or is finalizing; text already
  typed stays (it cannot be untyped) and the untyped remainder is discarded.
  VAD-discarded, empty and failed sessions abort the stream with no final
  delivery.
- **Telemetry.** Each progressive commit is one `Stage::Deliver` timing entry
  (the per-commit split). `SessionMetrics` gains `first_commit_ms` (session
  start → first typed character) and `finish_deliver_ms` (stop request → end of
  final progressive delivery), shown in Diagnostics and in the local telemetry
  log. History still saves the final transcript once.

## Consequences

- Text appears in the user's field while they speak with both live sources
  (embedded Nemotron and remote live providers); paste users and non-live
  providers behave exactly as before.
- The adapter, not the engine, owns the safety rules: no backspace, no
  tentative text, no typing into a window focused elsewhere. A mid-typing
  failure can leave a partial delta; the core then delivers only the untyped
  remainder once.
- X11 is the fully guarded platform today; pure Wayland without an observable
  focus token keeps progressive off and uses the configured single delivery.
  The setting UI disables the switch for paste methods and explains why.
- Each progressive commit has the overhead of the typing call (X11 enigo or a
  `wtype` process per delta). Deltas are word/phrase sized because committed
  text only grows per engine commit; feed decoding runs on the same feeder
  thread, and the bounded audio queue absorbs short typing pauses.

## Alternatives considered

- **Preview in the overlay bubble** — natural surface, but requires a text
  renderer in the native wgpu overlay and is not where the user is typing.
  Out of scope; can come later as a separate nicety.
- **Type tentative text and correct it with backspace** — destructive and
  unreliable across apps/focus/cursor; rejected.
- **Progressive paste** — each commit would rewrite the clipboard and re-paste
  duplicates unless the previous paste was undone; rejected.
- **Silently switching paste methods to synthetic typing** — violates the
  user's configured delivery method; rejected.

## Out of scope

Text rendering in the overlay bubble, tentative/preview display, and
per-provider format changes.
