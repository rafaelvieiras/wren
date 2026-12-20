---
title: "Embedded Engine"
description: "How Wren's offline embedded transcription engine works: the keep-warm worker subprocess, the framed IPC protocol, the live streaming path, model management, and the public module contracts."
---

# Embedded Engine

## Overview

Wren's embedded transcription engine enables offline dictation without a remote
API or a local server. It implements the core [`Transcriber` port](./provider-model.md)
through a **worker subprocess** that links [`transcribe-cpp`](https://crates.io/crates/transcribe-cpp)
0.6.0 (ggml) and loads GGUF models — see
[ADR 0007](../decisions/0007-transcribe-cpp-streaming-engine.md).

For end users: select a model, download it with one click, dictate offline.
The embedded engine is one of the `ProviderKind` options available at runtime —
no separate app edition, no extra flags. The resident Wren process never links
the engine; the worker takes the ~0.7–0.9 GB of model memory with it.

Two engine paths exist behind the same worker:

- **Batch** (`parakeet-v3` default, also the floor for any live failure): one
  `run()` over the whole clip at the stop.
- **Live** (`nemotron-3.5-asr-streaming-0.6b`): cache-aware streaming — the
  worker decodes while the user speaks (`feed`), and the stop pays only
  `finalize`. The parent exposes `LiveStream::partial()` for display/delivery.

## Module Layout

```
crates/wren-embedded/
├─ Cargo.toml
├─ examples/worker_cli.rs # Smoke-test binary for the worker protocol
└─ src/
   ├─ lib.rs         # Module declarations and public API re-exports
   ├─ protocol.rs    # JSONL IPC frames (commands, events, WorkerResult, PCM base64)
   ├─ worker.rs      # Worker: links transcribe-cpp, loads the GGUF, serves sessions
   ├─ transcriber.rs # EmbeddedTranscriber + EmbeddedLiveStream + keep-warm pool
   └─ models.rs      # Catalog (pinned GGUF models), download, cache, lifecycle
```

## Parent/Worker Architecture

Both processes are instances of the same executable, differentiated by the
hidden subcommand `__wren-transcribe-worker` (`WORKER_SUBCOMMAND`).

**Parent** (`transcriber.rs`):
- Spawns the worker (`current_exe __wren-transcribe-worker <MODEL_DIR>`) and
  waits for `{"type":"ready","load_ms":N}`.
- Talks newline-delimited JSON; a reader thread dispatches events into shared
  state; `stderr` is drained into a bounded buffer for error messages.
- Never links `transcribe-cpp`.

**Worker** (`worker.rs`):
- Launched early in `main`, before Tauri initialization.
- Loads the single `.gguf` in `<MODEL_DIR>` and emits `ready`.
- Serves one session at a time until stdin closes: `begin` creates a batch
  session (accumulates PCM) or a stream session (feeds the engine while
  emitting `progress`), `finalize` returns `result`, `cancel` answers
  `cancelled`. Session errors become `error` frames; the worker stays warm.

## Keep-Warm Pool

Measured model load is 0.4–0.7 s (mmap, warm cache). The pool keeps **one**
loaded worker idle for 60 s (`WORKER_IDLE_TIMEOUT`) after the last session, then
terminates it so its memory is released. The app pre-warms a worker when the
embedded provider is built (`EmbeddedTranscriber::warm()`), so the first
dictation — and a live stream's first word — does not wait for the load.
Capture starts before `start_stream` is called; the live tap buffers blocks in a
bounded queue (256 blocks) while a cold worker loads, and the batch floor still
sees the whole clip.

## IPC Protocol

Transport: **one JSON object per line**, both directions. PCM is base64-encoded
raw **i16 LE mono 16 kHz** (32 KB/s of audio → ~43 KB/s on the pipe; the
envelope is negligible and the channel stays inspectable). Diagnostics go to
stderr; stdout carries only protocol frames. Out of scope: version negotiation
(both ends ship together) and concurrent sessions on one worker.

### Handshake

```json
{"type":"ready","load_ms":410}
```

### Batch session

```json
→ {"type":"begin","mode":"batch","language":"pt","prompt":null}
← {"type":"started"}
→ {"type":"feed","pcm":"<base64>"}        (chunked; 1 s per frame in the adapter)
→ {"type":"finalize"}
← {"type":"result","text":"…","language":"pt-BR","load_ms":410,"infer_ms":891}
```

### Stream session

```json
→ {"type":"begin","mode":"stream","language":"pt"}
← {"type":"started"}
→ {"type":"feed","pcm":"<base64>"}        (100 ms = 1600 samples per frame)
← {"type":"progress","full":"…","committed":"","tentative":"…","audio_committed_ms":8300}
→ {"type":"finalize"}
← {"type":"result","text":"…","language":"pt-BR","load_ms":392,"infer_ms":1315}
```

- `stream` sessions require a model whose engine capabilities report
  streaming; otherwise the worker answers `{"type":"error", …}`.
- Engine options: lookahead `att_context_right = 6` (~480 ms; measured RTF
  0.14–0.16 with batch-level WER), `commit_policy = Auto`,
  `stable_prefix_agreement_n = 3`. Language hints are mapped to the model's
  advertised codes (`pt` → `pt-BR` on Nemotron).
- **`committed` from the engine is not trusted for the port:** it stays empty
  for Nemotron 3.5 (the extra space token breaks the engine's prefix). The
  parent computes the committed prefix itself — longest common prefix of the
  last 3 `full` hypotheses, cut at the last whitespace so partial words never
  commit, append-only (see `CommittedTracker` in `transcriber.rs`). Measured:
  0 violations in 48 stream runs.

### Control / errors

- `{"type":"cancel"}` → `{"type":"cancelled"}`. The parent's `LiveStream::cancel()`
  does **not** rely on the frame: it terminates the worker immediately (Escape
  must return at once even mid-compute, and the disposable worker takes its
  memory with it). The frame exists for a host that wants to keep the worker.
- `{"type":"error","message":"…"}` — a failed `begin` or a failed session. After
  a session error the worker stays warm; the parent's `finalize` surfaces the
  error, which makes the core fall back to batch once.
- Parent `feed` is a no-op after `cancel`/`finalize` (port contract).

## Public API Contracts

### `worker.rs`

```rust
/// Executes the worker when args carry the hidden subcommand.
pub fn run_if_worker(args: &[String]) -> Option<std::process::ExitCode>;
```

### `transcriber.rs`

```rust
pub struct EmbeddedTranscriber { /* model_dir, worker_exe, live, pool */ }

impl EmbeddedTranscriber {
    /// Model id = directory name; `live` comes from the catalog.
    pub fn new(model_dir: std::path::PathBuf) -> Self;
    /// Starts loading a warm worker in the background (no-op if already warm).
    pub fn warm(&self);
}

impl wren_core::Transcriber for EmbeddedTranscriber {
    fn capabilities(&self) -> Capabilities; // live = catalog live model; never sends audio out; no credential
    fn transcribe(&self, clip: &AudioClip, options: &TranscriptionOptions) -> Result<Transcript, PortError>;
    fn start_stream(&self, options: &TranscriptionOptions) -> Result<Arc<dyn LiveStream>, PortError>;
}
```

`start_stream` returns `PortError::LiveUnsupported` for batch-only models;
`finalize` returns the tail transcript (the core falls back to `transcribe`
once when it errors or is empty).

### `models.rs`

```rust
pub struct ModelFile { pub name: String, pub url: String, pub sha256: Option<String> }
pub struct ModelInfo {
    pub id: String, pub label: String, pub language: String,
    pub size_bytes: u64, pub live: bool, pub files: Vec<ModelFile>,
}
pub struct DownloadProgress { pub downloaded: u64, pub total: u64 }

pub fn catalog() -> Vec<ModelInfo>;
pub fn is_live(id: &str) -> bool;
pub fn model_dir(cache_root: &Path, id: &str) -> PathBuf;
pub fn local_models(cache_root: &Path) -> Vec<String>;
pub fn download_model(cache_root: &Path, id: &str, progress: &dyn Fn(DownloadProgress)) -> Result<(), PortError>;
pub fn delete_model(cache_root: &Path, id: &str) -> Result<(), PortError>;
```

## Model Catalog

Pinned GGUF Q8_0 files from `handy-computer` on Hugging Face (revision + SHA-256
from the `@handy-computer/models` 0.5.0 catalog):

| ID | Source (repo @ revision) | File | Size | Live | Languages |
|---|---|---|---|---|---|
| `parakeet-v3` | `handy-computer/parakeet-tdt-0.6b-v3-gguf` @ `85ac09ea` | `parakeet-tdt-0.6b-v3-Q8_0.gguf` | 739.5 MB | no (batch default) | 25 (incl. pt) |
| `nemotron-3.5-asr-streaming-0.6b` | `handy-computer/nemotron-3.5-asr-streaming-0.6b-gguf` @ `6d44e540` | `nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf` | 751.1 MB | **yes** | 32 locales (incl. pt-BR, pt-PT) |

- `local_models` lists a model when its directory exists and every catalog file
  is present with size > 0.
- `download_model` fetches each file to `<file>.part`, verifies SHA-256, then
  renames; idempotent (intact files are skipped); emits aggregate progress.
  The old `parakeet-v3-int8` ONNX directory is not in the catalog and is ignored.
- `delete_model` removes the model directory (idempotent).
- Adding a model means adding one `ModelInfo` with a pinned revision and
  SHA-256; the worker requires exactly one `.gguf` file in the model directory.

## Integration with `ProviderConfig`

For `kind: "embedded"`: `base_url` is empty, `api_key` is `None`, `model` is
the model ID (also the cache directory name), `sends_audio_externally` is
`false`. The `kind` field defaults to `RemoteApi` for old settings.

## Tauri Commands

- **`embedded_catalog() -> Vec<ModelInfoDto>`** — `{ id, label, language,
  sizeBytes, live }` per catalog model.
- **`embedded_local_models() -> Vec<String>`** — downloaded IDs.
- **`embedded_download_model(id)` (async)** — emits progress on
  `embedded://download-progress`: `{ id, downloaded, total, done, error }`.
- **`embedded_delete_model(id)`** — removes a cached model.
- Model selection uses `save_settings`; `build_embedded_transcriber` constructs
  `EmbeddedTranscriber::new(model_dir)` and calls `warm()`.

## Build and Cache Locations

The `wren-embedded` crate is a normal dependency of the app with
`features = ["inference"]` enabled. That feature links `transcribe-cpp` 0.6.0
(`default-features = false`, CPU-only: no Vulkan/CUDA/Metal SDK needed) and
compiles its C++ core from source — the build needs **CMake** and a **C++
toolchain** (CI runners and standard dev machines have both).

```bash
cargo build                      # builds the C++ engine once per profile
cargo build -p wren-embedded --examples --features inference   # worker_cli
```

Model cache (`models_cache_root`):

- **Linux:** `~/.local/share/wren/models/<id>/`
- **macOS:** `~/Library/Application Support/wren/models/<id>/`
- **Windows:** `%APPDATA%\wren\models\<id>\`

Tests in this crate run without the engine (`cargo test -p wren-embedded`
compiles no C++): the IPC and adapter tests use fake worker scripts.

## Testing and Measurement

- **Port contract:** `crates/wren-core` tests cover the live path through a
  fake transcriber (feed while recording, tail at stop, fallback once, cancel
  in both states, batch-only provider). `crates/wren-embedded` tests cover the
  JSONL frames, the parent-side agreement tracker, keep-warm reuse, the idle
  reaper, cancel and the worker errors via shell fake workers.
- **Engine gate (`wren-bench`):** `wren-bench --embedded <MODEL_DIR>` runs the
  batch pipeline over the golden set; `--live` runs the live contract on a live
  model (unpaced pass for effective RTF, real-time paced pass for stop → final
  tail and time to first committed text) and prints WER/PER/capitalization.
  Measured 2026-12-20 (Ryzen 6C/12T, Nemotron 3.5 Q8_0, CPU): RTF 0.140–0.150,
  tail median 87 ms (p95 94 ms), first commit 1.3–2.4 s; WER matched batch on
  3 of 4 public clips.

## Resource Budget

The resident process never links the engine. The worker's memory (mmap'd
weights and buffers, ~0.7–0.9 GB with Nemotron Q8_0) is the cost of the
embedded provider; it stays for the keep-warm window (up to 60 s after a
session) and is released when the worker is terminated. See
[Resource Budget](../reference/resource-budget.md) and
[ADR 0007](../decisions/0007-transcribe-cpp-streaming-engine.md).

## Future Work

- Upstream the Nemotron `committed` prefix fix; drop the parent-side agreement
  when the engine's `committed` is trustworthy.
- More live models in the catalog (Voxtral Realtime, Moonshine Streaming) behind
  the same measured RTF gate.
- GPU backends as opt-in builds (Vulkan/Metal/CUDA features of
  `transcribe-cpp`); CPU is the default until the measured spikes are resolved.
- Configurable cache location and keep-warm timeout.
