---
title: "ADR 0008: Remote Live Transcription over WebSocket Sessions"
description: "Adding provider-agnostic WebSocket live adapters (OpenAI Realtime, Deepgram, ElevenLabs Scribe, Soniox) with per-provider batch fallback, privacy distinction and local cost telemetry."
---

# ADR 0008: Remote Live Transcription over WebSocket Sessions

## Status

Accepted — 2026-12-20. Builds on [ADR 0007](./0007-transcribe-cpp-streaming-engine.md)
(embedded live engine) and the `LiveStream` port from issue #22.

## Context

`RemoteApiTranscriber` is one HTTP POST: FLAC + multipart to
`{base_url}/audio/transcriptions`. That is the OpenAI-compatible **batch**
shape; it cannot deliver text while the user speaks. The cloud providers that
matter for live dictation expose **WebSocket sessions** and bill per minute of
audio (Soniox, ElevenLabs Scribe, Deepgram Nova, OpenAI `gpt-live-transcribe`).
The core already speaks `LiveStream` (`feed` / `partial` / `finalize` /
`cancel`), so what was missing was the remote side of that contract.

There is no single winner across price, latency and accuracy: Soniox and
ElevenLabs are near/under 3 % meaning errors and ~0.3–0.4 s p95, Deepgram is
the fastest (~0.28 s) and noisier (~6 %), OpenAI Realtime sits at ~$1.02/h.
The choice belongs to the user, per provider, as configuration — not baked
into code.

## Decision

- **`ProviderConfig::live_format`** (optional: `open_ai_realtime`, `deepgram`,
  `elevenlabs`, `soniox`) selects the WebSocket adapter; absent keeps today's
  OpenAI-compatible batch adapter. Optional `batch_model` and `live_url`
  fields carry the provider-specific batch fallback model and a live endpoint
  override (Soniox's live host differs from its REST host; tests use it for
  local servers).
- **One adapter, `RemoteLiveTranscriber`** (`crates/wren-adapters/src/transcriber_live.rs`)
  implements both `Transcriber::transcribe` (provider batch endpoint) and
  `start_stream` (WebSocket session). Canonical 16 kHz mono i16 PCM flows
  through the same `AudioTap` queue as the embedded engine; OpenAI Realtime is
  resampled to its 24 kHz PCM requirement.
- **Four wire protocols**, each mapping provider events into
  `Partial { committed, tentative }` and its own final trigger:
  - `OpenAIRealtime` — `session.update` (transcription session, model, language,
    PCM 24 kHz, `turn_detection: null`), `input_audio_buffer.append` (base64
    PCM), `input_audio_buffer.commit` → `…transcription.delta` / `…completed`.
  - `Deepgram` — `wss://…/v1/listen?encoding=linear16&sample_rate=16000&
    interim_results=true&smart_format=true`, binary audio frames, `Results`
    (`is_final` / `from_finalize`), `Finalize` → `CloseStream`.
  - `ElevenLabs` — `/v1/speech-to-text/realtime?audio_format=pcm_16000&
    commit_strategy=manual`, JSON `input_audio_chunk`, `partial_transcript` /
    `committed_transcript`; manual commit on the final chunk.
  - `Soniox` — `stt-rt.soniox.com/transcribe-websocket`, JSON config then
    binary PCM, token stream (`is_final` tokens append-only; non-final tokens
    replace the tentative tail), empty text frame ends the stream (`finished`).
- **Non-blocking `start_stream`:** returns immediately after spawning the
  session thread; audio fed while the socket connects is queued in order (as
  with a cold embedded worker). Connection/config failures mark the session
  closed and answer any queued `finalize` with a typed error, so the core
  falls back to `transcribe` once. `cancel()` closes the socket promptly
  (including during connect) and never leaves a session billing.
- **Batch fallback is built in:** every protocol has its own file endpoint
  (OpenAI multipart, Deepgram `POST /v1/listen`, ElevenLabs
  `POST /v1/speech-to-text`, Soniox upload → async job poll → transcript). The
  core still owns the "finalize errored or empty → batch exactly once" rule.
- **Presets:** `openai-live` (`gpt-live-transcribe`, batch `gpt-4o-transcribe`),
  `deepgram` (`nova-3`), `elevenlabs` (`scribe_v2_realtime`, batch
  `scribe_v2`), `soniox` (`stt-rt-v6`, batch `stt-async-v5`) are added to the
  factory catalog. Existing providers (`groq`, `openai`, `local-server`,
  `custom`) stay batch-only.
- **Privacy is not equivalent:** a live provider streams the microphone while
  the user speaks; the UI shows a "live streaming" badge and explains that the
  provider bills per minute of audio. History entries and local telemetry
  record `live: true`; `estimated_cost_usd` (per-audio-minute list price) is
  computed locally from the audio duration and never leaves the machine.
- **Credentials** stay where they already are: the OS credential store via
  `SecretStore`; the WebSocket handshake sends them only in the provider's
  required header (`Authorization: Bearer`, `Token`, or `xi-api-key`), marked
  sensitive in the HTTP request.

## Consequences

- **Better:** cloud users get progressive text without downloading a model;
  the same `LiveStream` contract and core fallback/typing logic serve local and
  remote sources; cancellation closes the socket; per-minute cost is visible
  locally.
- **New dependency:** `tokio` (current-thread runtime) + `tokio-tungstenite`
  with rustls/webpki roots. The resident app process stays light (the webview
  and Tauri already pull async runtime infrastructure; the session thread only
  exists during a dictation).
- **Network coupling:** a live session needs a stable connection while the
  user speaks; if it drops, the batch floor covers the same audio once and the
  history records the failure when both fail.
- **Protocol drift:** each provider's event schema is covered by local mock
  WebSocket servers and protocol unit tests; live end-to-end validation needs
  a real API key.
- **Coverage now:** four providers; AssemblyAI, Google Chirp, Gemini Live,
  Speechmatics and Azure can be added behind the same enum/transport when
  needed.

## Related Documentation

- [ADR 0007](./0007-transcribe-cpp-streaming-engine.md) — embedded streaming engine
- [Provider Model](../architecture/provider-model.md) — `LiveStream` contract and config
- [Embedded Engine](../architecture/embedded-engine.md) — reference live implementation
