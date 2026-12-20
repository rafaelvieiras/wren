---
title: "ADR 0007: Streaming Engine — transcribe-cpp with a keep-warm worker"
description: "Replacing transcribe-rs/ONNX with transcribe-cpp (GGUF, cache-aware streaming), framed worker IPC, a keep-warm pool and the live model catalog."
---

# ADR 0007: Streaming Engine — transcribe-cpp with a keep-warm worker

## Status

Accepted — 2026-12-20. Supersedes [ADR 0004](./0004-inference-engine-selection.md)
(transcribe-rs/ONNX + Parakeet V3 int8). Refines [ADR 0005](./0005-disposable-worker-subprocess.md):
the worker is still a disposable subprocess, now kept warm for an idle timeout.

## Context

The embedded engine could not decode while the user speaks, for two reasons:

1. **No streaming API.** `transcribe-rs` 0.3.11 exposed only batch
   `transcribe()` over ONNX; it also pinned `ort = "=2.0.0-rc.12"`, whose
   `ort-sys` build script caused the Windows release workarounds (#16–#19) and
   blocked newer `ort` releases.
2. **One-shot IPC.** The worker spoke "PCM until EOF → one JSON result". No
   partials, no session boundaries, no keep-warm.

A spike (2026-12-20, Ryzen 6C/12T, GTX 1050 Ti) measured `transcribe-cpp`
0.6.0 (ggml, MIT, crates.io) with the Nemotron 3.5 Streaming 0.6B Q8_0 GGUF on
the golden set: batch RTF 0.10–0.11; cache-aware streaming at lookahead R=6
(~480 ms) RTF 0.14–0.16 (4–6 threads; 0.23 with 2), feed p95 ~80 ms, stop →
final 64–101 ms, batch-level WER. Vulkan was faster in batch but showed
0.5–1.1 s spikes on the 1050 Ti, so CPU is the default. The engine's own
`committed` text stayed empty for Nemotron 3.5 (an extra space token breaks the
shared prefix); the spike's parent-side agreement tracker (longest common prefix
of the last 3 full hypotheses, append-only) had 0 violations in 48 runs.

## Decision

- **Engine:** the worker links `transcribe-cpp` 0.6.0 (`default-features =
  false`: CPU only — no Vulkan/CUDA/Metal SDK required to build or run).
  `ort`, `transcribe-rs` and the Windows symlink workarounds are gone.
- **Protocol:** newline-delimited JSON frames in both directions (the length
  delimiter is the newline; PCM travels as base64 i16 LE mono 16 kHz inside
  `feed` frames): `begin(mode, language, prompt)` → `started` → `feed`* →
  `progress`* → `finalize` → `result`, plus `cancel`/`cancelled` and `error`.
  Sessions are sequential on one warm worker; all diagnostics stay on stderr.
- **Keep-warm pool:** the parent keeps one loaded worker for 60 s after the
  last session, then terminates it (memory budget). The app pre-warms a worker
  when the embedded provider is built (`EmbeddedTranscriber::warm`), so the
  first word of a dictation does not wait for the model load (0.4–0.7 s
  measured). Capture starts before the stream opens; the tap buffers blocks
  while a cold worker loads.
- **Live path:** `EmbeddedTranscriber::capabilities().live` is true only for
  catalog models marked `live`. A live session opens a worker stream session at
  the shortcut press and feeds 100 ms chunks; the parent computes the committed
  prefix itself (agreement over the last 3 `full` hypotheses, cut at a word
  boundary, append-only) and exposes `Partial { committed, tentative }`.
  `finalize` pays the tail only. The batch path remains the floor (the core
  falls back once when a stream errors or is empty).
- **Catalog:** two pinned GGUF Q8_0 models from `handy-computer` on Hugging
  Face (revision + SHA-256 from `@handy-computer/models` 0.5.0):
  - `parakeet-v3` — Parakeet TDT 0.6B V3, 739 MB, batch default (same
    multilingual model as the old ONNX int8 default, 25 languages incl. pt);
  - `nemotron-3.5-asr-streaming-0.6b` — 751 MB, `live: true`, 32 locales incl.
    pt-BR/pt-PT.
- **Gate:** enable live only for models whose measured RTF is ≥ ~1.3× with
  headroom. `wren-bench --embedded <dir> --live` (unpaced RTF pass + real-time
  paced pass for first-commit and tail) is the gate: measured 2026-12-20 on the
  golden set, Nemotron 3.5 Q8_0 CPU: RTF 0.140–0.150, tail median 87 ms (p95
  94 ms), first committed text 1.3–2.4 s; WER matches batch on 3 of 4 clips
  (`cpf-numerico` is not comparable — digits vs spelled-out numbers).

## Consequences

- **Better:** live decoding works offline in Portuguese; the dependency that
  caused the Windows release workarounds is gone; the worker loads in ~0.4–0.7 s
  instead of ~1.6 s; the resident app still never links the engine.
- **Build cost:** `transcribe-cpp` compiles its C++ core from source, so
  building the app needs CMake and a C++ toolchain (present on CI runners and
  standard dev machines). The `inference` feature still lets `wren-embedded`
  unit tests skip the engine.
- **Memory trade-off:** the warm worker (mmap'd weights, ~0.7–0.9 GB RSS) stays
  resident for up to 60 s after the last dictation. After the idle timeout it is
  terminated and the memory is released; the resident app process stays at
  ~3 MB.
- **Silent-engine quirks:** the parent-side committed agreement exists because
  the engine's `committed` is empty for Nemotron 3.5; revisit when upstream
  fixes the space-token prefix.
- **Catalog migration:** the old `parakeet-v3-int8` ONNX cache directory is no
  longer listed; users download the GGUF model once.

## Related Documentation

- [ADR 0004](./0004-inference-engine-selection.md) — superseded engine decision
- [ADR 0005](./0005-disposable-worker-subprocess.md) — disposable worker (keep-warm refines it)
- [Embedded Engine Architecture](../architecture/embedded-engine.md)
- [Provider Model](../architecture/provider-model.md) — live port contract
- [Resource Budget](../reference/resource-budget.md)
