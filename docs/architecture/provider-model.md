---
title: "Provider Model"
description: "The Transcriber contract and provider configuration model — how cloud, local-server, and embedded transcription stay interchangeable."
---

# Provider Model

## Central Idea

> **"Local is just a provider with a different endpoint."**

All transcription — whether it comes from the cloud, a server on `localhost`, or an embedded engine — flows through **a single port**: `Transcriber`. Switching the source means switching **configuration**, not code.

This idea is inspired by what Handy already does **well** — but only for *post-processing* text (OpenAI-compatible providers with `base_url` + key + model). Wren applies the **same pattern to transcription itself**, which is precisely where Handy refuses to go. See the [Handy research](../research/handy-case-study.md).

## The Transcriber Contract

```
port Transcriber:

    # The essential operation: audio in, transcription out.
    transcribe(audio: AudioClip, options: TranscriptionOptions) -> Result<Transcript, TranscriberError>

    # Metadata for the UI and core to decide what to offer.
    capabilities() -> Capabilities

    # Opens a live session when capabilities().live. Batch-only adapters answer
    # with a typed "unsupported" (PortError::LiveUnsupported) — never a panic.
    start_stream(options: TranscriptionOptions) -> Result<LiveStream, TranscriberError>

    # Stable identity of the provider (for config, logs, history).
    id() -> ProviderId

port LiveStream:            # one live session; audio is fed while the user speaks
    feed(samples: [i16])            # canonical 16 kHz mono PCM; no-op after cancel
    partial() -> Partial            # display-only preview (may be revised)
    finalize() -> Result<Transcript, TranscriberError>   # the tail only
    cancel()                        # abort the provider session (Escape too)

Partial:
    committed           # prefix the adapter promises not to rewrite
    tentative           # revisable tail
```

While recording, the capture tap hands canonical blocks to the stream through a
bounded channel (the audio thread never blocks). At the stop the core runs
`finalize()` for the tail; **if it errors or returns empty text, the core
transcribes the whole clip in batch once** — the batch path is the floor, not an
alternative reachable only by configuration.

### Contract Types

```
AudioClip:
    samples             # PCM (or file/stream reference) — normalized format
    sample_rate
    channels
    duration

TranscriptionOptions:
    language?           # e.g., "pt" — or null for auto-detection
    prompt?             # hint/glossary/terms (when provider supports it)
    model?              # overrides provider's default model
    translate_to_en?    # bool

Transcript:
    text
    segments?           # list of {start, end, text} when available
    words?              # word-level timestamps when available
    detected_language?
    confidence?
    meta                # provider_id, model, latency_ms, estimated_cost?

Capabilities:               # shipped: live, sends_audio_externally, requires_credential
    languages           # supported list (or "auto")   (design-only, not typed yet)
    live                # bool — adapter can decode live (replaces "streaming")
    word_timestamps     # bool                         (design-only, not typed yet)
    max_duration?       # provider's limit             (design-only, not typed yet)
    sends_audio_externally  # bool  ◀── privacy/egress flag
    requires_credential # bool

TranscriberError:
    kind                # network | authentication | rate_limit | invalid_audio | unavailable | cancelled | unknown
    message
    recoverable         # bool (guides retry/fallback)
```

> The **`sends_audio_externally`** flag is mandatory and exists to alert the user in the UI. It is the cornerstone of the "explicit egress" principle.

## Configuration Model (Data-Driven Registry)

Providers are declared as **data**, not scattered across code. A provider is:

```
ProviderConfig:
    id                  # "groq", "openai", "local-whisper", "my-server"...
    label               # friendly name in UI
    kind                # remote_api | local_server | embedded
    endpoint            # base_url (e.g., https://api.groq.com/openai/v1
                        #            or http://localhost:8080/v1)
    authentication      # none | api_key | bearer | custom-header
    credential_ref?     # reference to safely stored secret (NOT plaintext)
    default_model
    api_format          # openai_audio | custom_v1 | ...  (which adapter to use)
    live_format?        # open_ai_realtime | deepgram | elevenlabs | soniox
    batch_model?        # model used by the batch fallback when it differs
    live_url?           # optional WebSocket endpoint override
    capabilities_override?  # optional, when provider doesn't expose discovery
```
As shipped, `ProviderConfig` carries `live_format`, `batch_model` and
`live_url`: with `live_format` set, `RemoteLiveTranscriber` owns the WebSocket
session and the provider's batch fallback endpoint; without it, plain
`RemoteApiTranscriber` serves the OpenAI-compatible `POST /audio/transcriptions`.
See [ADR 0008](../decisions/0008-remote-live-websocket-adapters.md).

### Factory Presets (Initial Suggestion, User-Editable)

| id | kind | endpoint | notes |
|---|---|---|---|
| `groq` | remote_api | `https://api.groq.com/openai/v1` | Whisper large-v3-turbo, cheap/fast |
| `openai` | remote_api | `https://api.openai.com/v1` | Whisper / gpt-4o-transcribe |
| `local-server` | local_server | `http://localhost:PORT/v1` | whisper.cpp-server, faster-whisper, etc. |
| `custom` | remote_api | *(user-editable)* | any OpenAI-compatible endpoint |
| `openai-live` | remote_api (live) | `https://api.openai.com/v1` | OpenAI Realtime, `gpt-live-transcribe` (batch `gpt-4o-transcribe`) |
| `deepgram` | remote_api (live) | `https://api.deepgram.com` | Deepgram Nova-3, live + batch `/v1/listen` |
| `elevenlabs` | remote_api (live) | `https://api.elevenlabs.io` | Scribe realtime, `scribe_v2_realtime` (batch `scribe_v2`) |
| `soniox` | remote_api (live) | `https://api.soniox.com` | Soniox `stt-rt-v6` (batch `stt-async-v5`, files + poll) |

> The presets are just a starting point. Users can edit `endpoint`/`model` and create their own providers.

**Note:** The "embedded" provider kind (`ProviderKind::Embedded`) has since been added alongside `remote_api`. When `kind = Embedded`, `endpoint` is empty, there is no API key, and `model` holds the ID of a locally downloaded model. See the embedded engine reference documentation.

**Credential storage (as shipped):** `ProviderConfig` keeps the field `api_key`, but it is no longer persisted. `JsonSettingsStore` writes the secret to the OS credential store (service `wren`, account `provider:<id>`) and `settings.json` keeps `api_key: null` — the provider id *is* the `credential_ref`. On load the key is put back into memory, so adapters and the UI read the same field as before. Without a reachable credential store the key falls back to `secrets.json` (mode `0600`); the backend in use is logged at startup. See [`SecretStore`](../../crates/wren-adapters/src/secrets.rs).

## How Each Kind Implements the SAME Port

```
                         port Transcriber
                               │
      ┌────────────────────────┼─────────────────────────────┐
      ▼                        ▼                              ▼
 RemoteApiTranscriber   LocalServerTranscriber        EmbeddedTranscriber
 (cloud)                (third-party localhost,       (in-process engine,
  - HTTP to endpoint     same adapter as cloud)        no network)
  - sends_audio_externally=YES  - HTTP to localhost      - sends_audio_externally=NO
  - requires key         - sends_audio_externally=NO    - transcribe.cpp (ggml)
                         - usually no key               - disposable warm worker
```

Key point: **`RemoteApiTranscriber` and `LocalServerTranscriber` can be the same adapter** (`api_format = openai_audio`), differing only by `endpoint` and `authentication`. This is why a local server **fits in the MVP for free**.

## Discovery, Selection, and Fallback

- **Selection:** the user chooses an active provider per profile. The core knows only "the active `Transcriber`".
- **Fallback (optional, later phase):** declarative policy like "try local; if `unavailable` and the error is `recoverable`, fall back to cloud". Since every provider is the same port, fallback is an orchestration decision, not a tangle of special cases.
- **Model discovery:** when the provider exposes listing (e.g., `/models`), an optional `list_models()` method in the adapter feeds the UI. Without it, use `capabilities_override`.

## Credential Security (Principle, Not Yet Full Implementation)

- Keys **never** in plaintext in the settings file. Store via OS keyring / dedicated secret vault; the `ProviderConfig` carries only a **reference** (`credential_ref`).
- Keys **never** go into logs, LLM prompts, telemetry, or queries.
- Embedded/local-server provider without credentials is the lowest-exposure path — the UI should expose this as a privacy advantage.

> **Current Status:** this is a stated principle, not yet fully implemented. The current code stores the API key in plaintext in `settings.json`. This is tracked as known technical debt; see the [open questions](../reference/open-questions.md) reference.

## Test Contract (To Ensure Parity)

Every `Transcriber` adapter, regardless of kind, must pass the **same contract suite**:

1. Valid short audio → `Transcript` with non-empty text.
2. Silent/empty audio → empty text **without** fatal error.
3. Cancellation mid-flight → `TranscriberError{kind: cancelled}`.
4. Network failure/unavailability → `recoverable` error correctly marked.
5. `capabilities()` coherent with actual behavior (e.g., if it declares `word_timestamps`, it delivers them).
6. **Live:** `partial()` then `finalize()` for the same audio — partials while the user speaks, finalize returns the tail.
7. **Live:** `feed` after `cancel` is a no-op (no audio reaches the provider session).
8. **Live:** `finalize` with no audio is not fatal.
9. **Live fallback:** a stream that errors or yields empty text makes the core transcribe the whole clip in batch **exactly once**.
10. **Batch-only adapters:** `capabilities().live == false` ⇒ `start_stream` returns a typed unsupported error (`PortError::LiveUnsupported`), never a panic.
11. **Remote live:** a session authenticates with the provider's header, maps partials into `{ committed, tentative }`, and `finalize` returns the provider's final transcript; `cancel` closes the socket (no billing left open).
12. **Remote live fallback:** a stream that fails to connect/configure or closes before the final transcript makes the core call the adapter's batch path **exactly once** (the same audio, never both live and batch at the same time).
13. **Privacy/cost records:** a remote live transcript sets `live: true` in history and telemetry; the local `estimated_cost_usd` is derived from the audio duration and the provider's per-minute list price (never sent anywhere).

This ensures that switching providers is safe and predictable — the goal of decoupling.
