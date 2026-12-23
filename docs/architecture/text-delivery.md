---
title: "Text Delivery and Progressive Typing"
description: "How transcribed text reaches the focused app: TextSink methods, the append-only TextStream contract and progressive typing."
---

# Text Delivery and Progressive Typing

## Ports

```
port TextSink:
    deliver(text)                   # single delivery (paste/type)
    start_stream() -> TextStream    # progressive typing when available
                                    # else PortError::ProgressiveUnsupported

port TextStream:                    # append-only, captured focused window
    commit(delta)                   # type only the new committed suffix
    finish()                        # close cleanly; later commits are no-ops
    abort()                         # stop now (Escape / early discard)
```

`ClipboardPasteSink` (`crates/wren-adapters/src/textsink_paste.rs`) implements
both. `deliver` matches the configured `PasteMethod`:

| Method | How | Progressive typing |
|---|---|---|
| `Paste` (default) | clipboard + Ctrl+V | no |
| `CtrlShiftV` | clipboard + Ctrl+Shift+V (terminals) | no |
| `Type` | enigo synthetic key-by-key typing | yes, with a focus guard |
| `Wtype` | `wtype` binary (Wayland) | yes, when a focus token is observable |

Progressive typing also requires the `progressive_typing` setting (default ON).

## Progressive session flow

1. At session start, when a live `LiveStream` opens, the core calls
   `TextSink::start_stream()`. The adapter captures the focused-window token
   (X11: `_NET_ACTIVE_WINDOW`). Failure returns `ProgressiveUnsupported` and
   the session keeps the single delivery.
2. The live feeder feeds canonical PCM and, after each block, observes
   `LiveStream::partial().committed`. It types only the new suffix that extends
   the already-typed prefix — never `tentative`. A prefix that does not start
   with the typed text halts progressive mode.
3. Before every commit, the adapter re-checks the focused window. A moved
   focus or a typing error closes the stream (no backspace, no retry).
4. At the stop, after the live tail (or batch fallback) yields the final
   transcript, `Progressive::settle` types the committed remainder if the final
   text starts with the typed prefix. Otherwise the stop performs one
   `TextSink::deliver` with the untyped text (full text if nothing was typed or
   the prefix disagrees; only the remaining suffix if the typed prefix still
   matches).
5. Escape aborts the stream immediately; text already typed stays and the
   untyped remainder is discarded. VAD-discard/empty/failed sessions abort with
   no delivery.

## Telemetry

- One `Stage::Deliver` timing entry per progressive commit (including the final
  settle commit), plus one for a configured `deliver` fallback.
- `SessionMetrics::first_commit_ms`: session start → first typed character.
- `SessionMetrics::finish_deliver_ms`: stop request → end of final delivery.

See [ADR 0009](../decisions/0009-progressive-typing-focused-window.md) for the
decision and its limits (pure Wayland sessions without an observable focus token
keep progressive off and use the configured single delivery).
