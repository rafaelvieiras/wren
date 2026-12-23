//! The ports (doc 02): contracts the core defines and the adapters implement.
//! Synchronous traits — concurrency is the composition layer's responsibility
//! (the app runs the use case on its own thread).

use std::sync::Arc;

use crate::domain::{
    AudioClip, Capabilities, HistoryEntry, Partial, SessionMetrics, Settings, Transcript,
    TranscriptionOptions, VadOutcome,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PortError {
    #[error("audio device unavailable: {0}")]
    AudioUnavailable(String),
    #[error("provider rejected the request ({status}): {message}")]
    ProviderRejected { status: u16, message: String },
    #[error("network failure talking to the provider: {0}")]
    Network(String),
    #[error("could not deliver the text: {0}")]
    DeliveryFailed(String),
    #[error("persistence failure: {0}")]
    Storage(String),
    /// The active adapter cannot decode live (`Capabilities::live == false`).
    /// Returned by `Transcriber::start_stream` — typed, never a panic.
    #[error("the active provider does not support live transcription")]
    LiveUnsupported,
    /// The sink cannot type progressively with the current delivery method
    /// (paste/Ctrl+Shift+V, or no observable focused window). Returned by
    /// `TextSink::start_stream` — typed, never a panic.
    #[error("progressive typing is not available for this delivery method")]
    ProgressiveUnsupported,
    #[error("{0}")]
    Other(String),
}

/// The project's central port (doc 03): audio → transcription.
/// Cloud, local server and embedded all implement THIS contract.
pub trait Transcriber: Send + Sync {
    fn transcribe(
        &self,
        clip: &AudioClip,
        options: &TranscriptionOptions,
    ) -> Result<Transcript, PortError>;

    /// What this adapter can do. The core checks `live` before opening a live
    /// session; the UI shows a live capability from the same source.
    fn capabilities(&self) -> Capabilities;

    /// Opens a live session (audio in while the user speaks; only the tail
    /// remains at the stop). Adapters without live support return
    /// `PortError::LiveUnsupported` — the default below, never a panic.
    fn start_stream(
        &self,
        _options: &TranscriptionOptions,
    ) -> Result<Arc<dyn LiveStream>, PortError> {
        Err(PortError::LiveUnsupported)
    }
    /// Local estimate (USD) for transcribing `audio_ms` of audio with the
    /// active provider/model. `None` when the adapter has no per-minute list
    /// price. Used only for local telemetry; never sent anywhere.
    fn estimated_cost_usd(&self, _audio_ms: u64) -> Option<f64> {
        None
    }
}

/// One live transcription session. Methods may be called from different
/// threads (`feed` from the capture consumer, `cancel` from the shortcut
/// handler); implementations synchronize internally.
pub trait LiveStream: Send + Sync {
    /// Canonical PCM (i16, 16 kHz mono — the same form as `AudioClip`). Must
    /// be a no-op after `cancel`.
    fn feed(&self, samples: &[i16]);
    /// Latest preview (display-only): committed prefix + revisable tentative.
    fn partial(&self) -> Partial;
    /// Ends the session and returns the transcript for the tail; the batch
    /// path stays the floor when this errors or comes back empty.
    fn finalize(&self) -> Result<Transcript, PortError>;
    /// Aborts the provider session and releases its resources (Escape must end
    /// the provider session too, not just discard the result). Safe to call
    /// from another thread and more than once.
    fn cancel(&self);
}

/// Tap for the live path: receives canonical PCM blocks (i16, 16 kHz mono)
/// from the capture as they arrive. Called on the audio thread — an
/// implementation MUST NOT block.
pub trait AudioTap: Send + Sync {
    fn push(&self, samples: &[i16]);
}

/// Audio capture from the microphone.
pub trait AudioSource: Send + Sync {
    fn start(&self) -> Result<(), PortError>;
    /// Like `start`, and hands every canonical block (16 kHz mono) to `tap` as
    /// it is captured (the live path). `tap` runs on the audio thread and must
    /// not block.
    fn start_with_tap(&self, tap: Arc<dyn AudioTap>) -> Result<(), PortError>;
    fn stop(&self) -> Result<AudioClip, PortError>;
    /// Discards the ongoing capture without producing a clip.
    fn abort(&self);
}

/// Speech detection (doc 02, doc 08 §3): gate (don't send silence) and
/// trim (cut the edges). Must not fail the flow — when in doubt, the
/// adapter returns the whole clip as speech.
pub trait Vad: Send + Sync {
    fn gate_and_trim(&self, clip: &AudioClip) -> VadOutcome;
}

/// Delivers the text to the focused app (paste/type).
pub trait TextSink: Send + Sync {
    fn deliver(&self, text: &str) -> Result<(), PortError>;

    /// Opens an append-only progressive typing stream when the configured
    /// method allows it (`Type` / `Wtype` and the setting enabled). The focused
    /// window is captured at session start; the default answers with a typed
    /// `PortError::ProgressiveUnsupported`, so paste methods keep the single
    /// `deliver` path.
    fn start_stream(&self) -> Result<Arc<dyn TextStream>, PortError> {
        Err(PortError::ProgressiveUnsupported)
    }
}

/// An append-only typing session into the window focused at `begin`. The core
/// calls `commit` with the growth of the engine's `committed` prefix only —
/// never with `tentative` text and never with an already-typed prefix.
pub trait TextStream: Send + Sync {
    /// Types `delta` (the suffix not yet typed). A sink that lost the captured
    /// focus or failed mid-typing returns an error and types nothing further;
    /// it never backspaces or retypes.
    fn commit(&self, delta: &str) -> Result<(), PortError>;
    /// Closes the stream cleanly. Idempotent; a `commit` after `finish` or
    /// `abort` is a no-op.
    fn finish(&self);
    /// Stops progressive typing immediately (Escape). Idempotent; a `commit`
    /// after `finish` or `abort` is a no-op.
    fn abort(&self);
}

/// History persistence (transcriptions and failures with preserved audio).
pub trait HistoryStore: Send + Sync {
    fn save(&self, entry: &HistoryEntry) -> Result<(), PortError>;
    fn recent(&self, limit: usize) -> Result<Vec<HistoryEntry>, PortError>;
    /// Replaces the failed entry identified by `created_at_ms` with the
    /// transcription obtained on retry.
    fn resolve(&self, created_at_ms: u64, transcript: &Transcript) -> Result<(), PortError>;
}

/// Recordings preserved when transcription fails — the dictation's safety net.
/// The clip goes to the store BEFORE being sent to the API and is deleted after
/// success; only failures leave audio on disk (awaiting retry).
pub trait RecordingStore: Send + Sync {
    /// Persists the clip and returns the key (e.g. path) to retrieve it.
    fn save(&self, clip: &AudioClip) -> Result<String, PortError>;
    fn load(&self, key: &str) -> Result<AudioClip, PortError>;
    /// Best-effort: a failure to delete does not interrupt the flow.
    fn delete(&self, key: &str);
}

/// Settings persistence.
pub trait SettingsStore: Send + Sync {
    fn load(&self) -> Result<Settings, PortError>;
    fn save(&self, settings: &Settings) -> Result<(), PortError>;
}

/// Feedback to the user (sound/overlay/tray). The waveform bubble is an adapter
/// of this port (docs 01 and 07). No method may block the audio flow.
pub trait Feedback: Send + Sync {
    fn recording_started(&self);
    /// Microphone level in [0.0, 1.0] — feeds the wave animation.
    fn audio_level(&self, level: f32);
    fn transcribing(&self);
    fn finished(&self, transcript: &Transcript);
    fn failed(&self, message: &str);
    fn cancelled(&self);
}

/// Clock — a port so the core stays testable without depending on real time.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Performance telemetry — **100% local** diagnostics (never leaves the
/// machine). The use case measures each stage's duration via `Clock` and
/// reports here at the end of each session; the adapter persists/displays it.
/// Like the VAD and feedback, it must not fail the flow — implementations
/// swallow their own errors.
pub trait Telemetry: Send + Sync {
    fn record(&self, metrics: &SessionMetrics);

    /// The process's resident RSS in bytes, if the OS exposes it. The default
    /// `None` keeps the core OS-agnostic and the tests free of any time/OS
    /// dependency; the production adapter reads `/proc/self/statm` on Linux.
    fn sample_rss(&self) -> Option<u64> {
        None
    }
}
