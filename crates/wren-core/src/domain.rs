//! Domain entities (doc 02): AudioClip, Transcript, DictationSession,
//! Provider/ProviderConfig, Settings. No I/O, no OS, no concrete provider.

use serde::{Deserialize, Serialize};

/// Normalized audio, independent of how it was captured.
/// Phase 1 canonical form: PCM i16 **mono** (16 kHz in the standard pipeline).
#[derive(Clone)]
pub struct AudioClip {
    pub samples: Vec<i16>,
    pub sample_rate: u32,
    pub duration_ms: u64,
}

impl AudioClip {
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty() || self.duration_ms == 0
    }
}

impl std::fmt::Debug for AudioClip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioClip")
            .field("samples", &self.samples.len())
            .field("sample_rate", &self.sample_rate)
            .field("duration_ms", &self.duration_ms)
            .finish()
    }
}

/// The VAD's result over a clip (doc 08 §3).
pub enum VadOutcome {
    /// No speech detected — nothing to transcribe.
    NoSpeech,
    /// Speech detected: clip with the silence at the edges trimmed off.
    Speech { clip: AudioClip, speech_ms: u64 },
}

/// The result of a transcription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    pub provider_id: String,
    pub model: String,
    pub audio_duration_ms: u64,
    pub latency_ms: u64,
    /// Epoch millis (the core does not format dates; whoever displays decides).
    pub created_at_ms: u64,
    /// Duration actually dictated by the user, BEFORE the VAD's pause
    /// compression — `audio_duration_ms` is what was sent to the provider.
    /// `None` in old records (predating the compression).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_duration_ms: Option<u64>,
    /// True when the text came from a live session (decoded while the user
    /// spoke) rather than from the batch floor. Absent in old records ⇒ false.
    #[serde(default)]
    pub live: bool,
}

/// What a `Transcriber` adapter can do — checked by the core and the UI
/// before offering live transcription. Mirrors `docs/architecture/provider-model.md`
/// (`live` replaces the `streaming` flag the document used to list without a
/// type behind it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// True when the adapter can decode while the user speaks
    /// (`Transcriber::start_stream`).
    pub live: bool,
    /// Audio leaves the machine (doc 02, invariant 4).
    pub sends_audio_externally: bool,
    /// The adapter needs a credential to work (a remote endpoint does; a
    /// loopback server and the embedded engine generally do not).
    pub requires_credential: bool,
}

/// A live transcription preview — display-only: the `tentative` tail may be
/// revised, while `committed` is the prefix the adapter promises not to rewrite.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Partial {
    pub committed: String,
    pub tentative: String,
}

/// A stage of the dictation pipeline, for performance telemetry (100% local
/// diagnostics — never leaves the machine). The variants follow the real order
/// of the flow in `usecase::transcribe_and_deliver`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// `audio.stop()` — ends the capture and materializes the clip.
    CaptureStop,
    /// `vad.gate_and_trim()` — gate + trim + pause compression.
    Vad,
    /// `recordings.save()` — writes the WAV as a safety net before the network.
    PersistAudio,
    /// `transcriber.transcribe()` — the call to the provider (usually dominates).
    /// Absent on a live session that finalized cleanly (decoding ran during
    /// capture) and present on the batch floor that follows a failed/empty stream.
    Transcribe,
    /// `LiveStream::finalize()` — what the user waits after the stop when the
    /// transcription ran live (`live_tail_ms`).
    LiveTail,
    /// `sink.deliver()` — paste/type into the focused app.
    Deliver,
}

/// Duration (and data volume) of a stage. `audio_bytes` is the size of the clip
/// that entered the stage (`samples.len() * 2`, i16) — "honest" per-stage
/// memory, without faking the allocator's heap accounting. `None` when the
/// stage does not handle audio.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageTiming {
    pub stage: Stage,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_bytes: Option<u64>,
}

/// How a session ended, from the telemetry's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOutcome {
    /// Text transcribed and delivered to the focused app.
    Delivered,
    /// Discarded by the VAD gate (silence/short speech) — nothing sent.
    DiscardedNoSpeech,
    /// Provider refused/network dropped — audio preserved for retry.
    Failed,
    /// Cancelled by the user (Escape) during the session.
    Cancelled,
}

/// Metrics of a dictation session — how long each stage took and the process's
/// peak memory. Persisted locally (`telemetry.jsonl`) and shown in the
/// Diagnostics tab. They NEVER leave the machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetrics {
    /// Epoch millis of the session's end (whoever displays formats the date).
    pub created_at_ms: u64,
    pub outcome: SessionOutcome,
    pub provider_id: String,
    pub model: String,
    /// Duration actually dictated, before the VAD shortened it.
    pub recorded_duration_ms: u64,
    /// Duration sent to the provider (after trim/compression). 0 if nothing was sent.
    pub sent_audio_duration_ms: u64,
    /// Wall-clock sum of the measured stages.
    pub total_ms: u64,
    pub stages: Vec<StageTiming>,
    /// The process's resident RSS at the start of processing (baseline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_start_bytes: Option<u64>,
    /// Largest RSS observed during processing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_peak_bytes: Option<u64>,
    /// True when the session was decoded live while the user spoke.
    #[serde(default)]
    pub live: bool,
    /// Local estimate of what this dictation cost, when the provider bills
    /// per minute and the adapter knows the list price. Never leaves the machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    /// Shortcut press (session start) → first progressively typed character.
    /// `None` unless progressive typing actually typed something.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_commit_ms: Option<u64>,
    /// Stop request → end of the final progressive delivery (remaining
    /// committed text typed, or the single fallback delivery). `None` when no
    /// progressive stream was active for the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_deliver_ms: Option<u64>,
}

/// Outcome of a history entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    #[default]
    Done,
    Failed,
}

/// A history entry: a completed transcription **or** a failure with the audio
/// preserved for retry — the user's dictation is never lost to a
/// network/provider error. Old history lines (just `Transcript`) remain
/// readable: `status` defaults to `done` and the failure fields stay `None`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    #[serde(default)]
    pub status: EntryStatus,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub audio_duration_ms: u64,
    #[serde(default)]
    pub latency_ms: u64,
    pub created_at_ms: u64,
    /// Why the transcription failed (`status = failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Key of the audio preserved in the `RecordingStore` (`status = failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_path: Option<String>,
    /// Duration actually dictated, before the pause compression (see
    /// `Transcript::recorded_duration_ms`). `None` on old lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_duration_ms: Option<u64>,
    /// Whether the text came from a live session (decoded while speaking).
    #[serde(default)]
    pub live: bool,
}

impl HistoryEntry {
    pub fn done(transcript: &Transcript) -> Self {
        HistoryEntry {
            status: EntryStatus::Done,
            text: transcript.text.clone(),
            language: transcript.language.clone(),
            provider_id: transcript.provider_id.clone(),
            model: transcript.model.clone(),
            audio_duration_ms: transcript.audio_duration_ms,
            latency_ms: transcript.latency_ms,
            created_at_ms: transcript.created_at_ms,
            error: None,
            audio_path: None,
            recorded_duration_ms: transcript.recorded_duration_ms,
            live: transcript.live,
        }
    }

    pub fn failed(
        error: String,
        audio_path: Option<String>,
        audio_duration_ms: u64,
        created_at_ms: u64,
    ) -> Self {
        HistoryEntry {
            status: EntryStatus::Failed,
            text: String::new(),
            language: None,
            provider_id: String::new(),
            model: String::new(),
            audio_duration_ms,
            latency_ms: 0,
            created_at_ms,
            error: Some(error),
            audio_path,
            recorded_duration_ms: None,
            live: false,
        }
    }
}

/// Which kind of `Transcriber` adapter serves this provider (doc 03, doc 10).
/// `RemoteApi` covers cloud AND third-party local server (same HTTP adapter);
/// `Embedded` is Phase 2's embedded local engine (a disposable subprocess).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// OpenAI-compatible HTTP adapter (cloud or third-party `localhost`).
    #[default]
    RemoteApi,
    /// Embedded engine (Phase 2): `model` is the local model id; no `base_url`
    /// or credential; `sends_audio_externally=false`.
    Embedded,
}

/// Wire protocol of a remote **live** (WebSocket) provider. `RemoteApi` with
/// `live_format = None` keeps the OpenAI-compatible batch adapter; when set,
/// `RemoteLiveTranscriber` owns both the live session and the provider's batch
/// fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveFormat {
    /// OpenAI realtime transcription (`wss://…/realtime?intent=transcription`).
    OpenAiRealtime,
    /// Deepgram live streaming (`/v1/listen`).
    Deepgram,
    /// ElevenLabs Scribe realtime (`/v1/speech-to-text/realtime`).
    ElevenLabs,
    /// Soniox real-time (`stt-rt.soniox.com/transcribe-websocket`).
    Soniox,
}

/// Description of a transcription provider — data, not code (doc 03).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: String,
    pub label: String,
    /// Which adapter serves it. Absent in old settings.json ⇒ `RemoteApi`.
    #[serde(default)]
    pub kind: ProviderKind,
    /// E.g.: "https://api.groq.com/openai/v1" or "http://localhost:8555/v1".
    /// Empty when `kind = Embedded`.
    pub base_url: String,
    pub api_key: Option<String>,
    /// Endpoint URL (RemoteApi) or local model id (Embedded).
    pub model: String,
    /// Explicit egress (doc 02, invariant 4): the UI warns when the audio
    /// leaves the machine. `localhost` and `Embedded` ⇒ false.
    pub sends_audio_externally: bool,
    /// Remote live protocol; absent ⇒ OpenAI-compatible batch only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_format: Option<LiveFormat>,
    /// Model used by the batch fallback when it differs from the live model
    /// (e.g. `gpt-live-transcribe` live vs `gpt-4o-transcribe` batch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_model: Option<String>,
    /// Full WebSocket URL override for the live session (protocol-specific
    /// defaults derive it from `base_url`; Soniox's live host differs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_url: Option<String>,
}

/// Options for an individual transcription.
#[derive(Debug, Clone, Default)]
pub struct TranscriptionOptions {
    /// ISO 639-1 (e.g.: "pt"). None = auto-detect.
    pub language: Option<String>,
    /// Context/vocabulary hint, when the provider supports it.
    pub prompt: Option<String>,
}

/// How the global shortcut starts/ends a dictation session (doc 01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationMode {
    /// Press to start, press again to stop.
    #[default]
    Toggle,
    /// Records while the shortcut is held down (push-to-talk).
    PushToTalk,
}

/// How the transcribed text is delivered to the focused app (doc 05). The
/// default (`Paste`) preserves accents/ç — the well-known pain of synthetic
/// typing on X11 — by pasting via the clipboard. The others cover specific
/// cases: terminals (which intercept Ctrl+V), apps without paste and Wayland
/// sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasteMethod {
    /// Clipboard + Ctrl+V. Universal and with no accent problem.
    #[default]
    Paste,
    /// Clipboard + Ctrl+Shift+V. For terminals (GNOME Terminal, etc.), where
    /// Ctrl+V does not paste.
    CtrlShiftV,
    /// Synthetic key-by-key typing (does not use the clipboard). Works where
    /// there is no paste, but suffers with accents/layout on X11 (doc 05).
    Type,
    /// Types the text via the `wtype` binary — the path for Wayland sessions,
    /// where X11's synthetic injection (enigo) does not reach. Requires `wtype`
    /// installed.
    Wtype,
}

/// Verbosity of the local diagnostics logger (file + ring buffer + stderr).
/// Ships defaulting to `Info` so a production install doesn't accumulate
/// DEBUG/TRACE noise on disk; the user can raise it from Settings › System
/// when troubleshooting (doc: Diagnostics tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

/// The user's persisted preferences.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub active_provider_id: String,
    pub providers: Vec<ProviderConfig>,
    /// Global shortcut in the trigger adapter's format (e.g.: "ctrl+shift+space").
    pub shortcut: String,
    /// How the shortcut operates. Absent in old settings.json ⇒ Toggle.
    #[serde(default)]
    pub activation_mode: ActivationMode,
    /// Shortcut that cancels the ongoing session, discarding the audio. It is
    /// only registered WHILE a session is active — outside it the key stays
    /// free for other apps. Absent in old settings.json ⇒ "Escape".
    #[serde(default = "default_cancel_shortcut")]
    pub cancel_shortcut: String,
    pub language: Option<String>,
    /// Internal silence pauses longer than this (ms) are compressed by the VAD
    /// to a short residue before sending (doc 08 §3).
    /// `None` = off. Absent in old settings.json ⇒ default 2000.
    #[serde(default = "default_compress_pauses_over_ms")]
    pub compress_pauses_over_ms: Option<u64>,
    /// Name of the input device (microphone) chosen by the user.
    /// `None` = the OS's default microphone. Absent in old settings.json ⇒
    /// loads as `None` (keeps using the default microphone).
    #[serde(default)]
    pub input_device: Option<String>,
    /// Plays synthesized feedback tones (start/end/error) as a complement to
    /// the visual overlay — also covers the cases where the overlay/GPU fails.
    /// Absent in old settings.json ⇒ loads ON (sound by default).
    #[serde(default = "default_play_sounds")]
    pub play_sounds: bool,
    /// How the text is delivered to the focused app (paste, Ctrl+Shift+V, type,
    /// wtype). Absent in old settings.json ⇒ `Paste` (the long-standing
    /// behavior).
    #[serde(default)]
    pub paste_method: PasteMethod,
    /// Restore the clipboard's previous content after pasting? The Phase 0
    /// decision was NOT to restore (the dictation stays on the clipboard as a
    /// safety net); this makes the restore optional. Only applies to methods
    /// that use the clipboard (paste / Ctrl+Shift+V). Absent in old
    /// settings.json ⇒ `false` (keeps the previous behavior).
    #[serde(default)]
    pub restore_clipboard: bool,
    /// Type the committed text into the focused window while the user speaks
    /// (append-only synthetic typing). Only takes effect with a typing method
    /// (`Type` / `Wtype`); paste methods keep the single delivery. Absent in
    /// old settings.json ⇒ ON (the default).
    #[serde(default = "default_progressive_typing")]
    pub progressive_typing: bool,
    /// Start Wren together with the system (autostart). Absent in old
    /// settings.json ⇒ `false`. The composition layer reconciles the OS's state
    /// with this value at boot and on save (the autostart plugin is the
    /// authority).
    #[serde(default)]
    pub launch_at_login: bool,
    /// Minimum severity captured by the local logger. Absent in old
    /// settings.json ⇒ `Info`.
    #[serde(default)]
    pub log_level: LogLevel,
    /// Has the first-run onboarding wizard been completed (or skipped)?
    /// Absent in old settings.json ⇒ `true` — an existing install already
    /// configured everything the wizard would ask, so it must not resurface
    /// for upgrading users. Only `Settings::default()` (no settings.json at
    /// all yet, i.e. a genuinely new install) sets this to `false`.
    #[serde(default = "default_onboarding_completed")]
    pub onboarding_completed: bool,
    /// Learned whether the native overlay's GL backend probe is worth trying
    /// on this machine at cold start (see `GpuBackendLearning`). Absent in old
    /// settings.json ⇒ starts unlearned (probes GL like before).
    #[serde(default)]
    pub gpu_backend_learning: GpuBackendLearning,
}

/// Learned, per-install, whether the native overlay's cold-start GL backend
/// probe (`overlay_native.rs`'s `init_gpu`) is worth attempting. On some
/// Linux/X11 setups (confirmed live: NVIDIA proprietary driver), the PRIMARY
/// backend (Vulkan) only ever exposes an opaque compositing alpha, so the
/// code also tries GL — but GL's `request_adapter` can fail outright there,
/// wasting ~300ms every session for nothing. Rather than hardcoding that as a
/// platform special-case (risking breaking setups where GL *is* needed, e.g.
/// it's the one that provides real alpha), this samples a handful of real
/// cold starts and only skips the GL attempt once it's proven wasteful on
/// this specific machine. Self-heals: if skipping GL later causes the overlay
/// to fail to open at all (e.g. a GPU/driver change), the caller resets this
/// and retries with GL included again.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct GpuBackendLearning {
    #[serde(default)]
    pub sessions_observed: u32,
    #[serde(default)]
    pub gl_failures: u32,
    #[serde(default)]
    pub skip_gl_probe: bool,
}

/// How many cold starts to sample before deciding.
const GPU_LEARNING_SAMPLE_TARGET: u32 = 6;
/// Out of `GPU_LEARNING_SAMPLE_TARGET` samples, how many wasted GL attempts
/// it takes to conclude GL isn't worth it here — tolerates one outlier sample
/// either way instead of requiring a unanimous run.
const GPU_LEARNING_FAILURE_THRESHOLD: u32 = 5;

impl GpuBackendLearning {
    /// Records whether this session's GL attempt was wasted (it errored, or
    /// it succeeded but didn't end up being the chosen alpha-providing
    /// candidate). Once converged (`skip_gl_probe == true`) this is a no-op —
    /// there's nothing left to sample, since the next session won't attempt
    /// GL at all.
    pub fn record_sample(mut self, gl_wasted: bool) -> Self {
        if self.skip_gl_probe {
            return self;
        }
        self.sessions_observed += 1;
        if gl_wasted {
            self.gl_failures += 1;
        }
        if self.sessions_observed >= GPU_LEARNING_SAMPLE_TARGET {
            self.skip_gl_probe = self.gl_failures >= GPU_LEARNING_FAILURE_THRESHOLD;
        }
        self
    }
}

fn default_compress_pauses_over_ms() -> Option<u64> {
    Some(2000)
}

fn default_play_sounds() -> bool {
    true
}

fn default_progressive_typing() -> bool {
    true
}

fn default_cancel_shortcut() -> String {
    "Escape".into()
}

fn default_onboarding_completed() -> bool {
    true
}

/// Catalog of presets the UI offers on "add provider". The single source of
/// the configuration literals — `Settings`'s `Default` derives from here, so as
/// not to duplicate base_url/model. `custom` is the blank template for the user
/// to point at their own provider.
pub fn factory_presets() -> Vec<ProviderConfig> {
    vec![
        ProviderConfig {
            id: "groq".into(),
            label: "Groq Whisper".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "https://api.groq.com/openai/v1".into(),
            api_key: None,
            model: "whisper-large-v3-turbo".into(),
            sends_audio_externally: true,
            live_format: None,
            batch_model: None,
            live_url: None,
        },
        ProviderConfig {
            id: "openai".into(),
            label: "OpenAI".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "https://api.openai.com/v1".into(),
            api_key: None,
            model: "whisper-1".into(),
            sends_audio_externally: true,
            live_format: None,
            batch_model: None,
            live_url: None,
        },
        ProviderConfig {
            id: "local-server".into(),
            label: "Local server".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "http://localhost:8555/v1".into(),
            api_key: None,
            model: "whisper-1".into(),
            sends_audio_externally: false,
            live_format: None,
            batch_model: None,
            live_url: None,
        },
        ProviderConfig {
            id: "custom".into(),
            label: "Custom".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "".into(),
            api_key: None,
            model: "".into(),
            sends_audio_externally: true,
            live_format: None,
            batch_model: None,
            live_url: None,
        },
        ProviderConfig {
            id: "openai-live".into(),
            label: "OpenAI Realtime (live)".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "https://api.openai.com/v1".into(),
            api_key: None,
            model: "gpt-live-transcribe".into(),
            sends_audio_externally: true,
            live_format: Some(LiveFormat::OpenAiRealtime),
            batch_model: Some("gpt-4o-transcribe".into()),
            live_url: None,
        },
        ProviderConfig {
            id: "deepgram".into(),
            label: "Deepgram Nova (live)".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "https://api.deepgram.com".into(),
            api_key: None,
            model: "nova-3".into(),
            sends_audio_externally: true,
            live_format: Some(LiveFormat::Deepgram),
            batch_model: None,
            live_url: None,
        },
        ProviderConfig {
            id: "elevenlabs".into(),
            label: "ElevenLabs Scribe (live)".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "https://api.elevenlabs.io".into(),
            api_key: None,
            model: "scribe_v2_realtime".into(),
            sends_audio_externally: true,
            live_format: Some(LiveFormat::ElevenLabs),
            batch_model: Some("scribe_v2".into()),
            live_url: None,
        },
        ProviderConfig {
            id: "soniox".into(),
            label: "Soniox (live)".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "https://api.soniox.com".into(),
            api_key: None,
            model: "stt-rt-v6".into(),
            sends_audio_externally: true,
            live_format: Some(LiveFormat::Soniox),
            batch_model: Some("stt-async-v5".into()),
            live_url: None,
        },
    ]
}

/// Is the `base_url`'s host external (does the audio leave the machine)?
/// Returns `false` for loopback (localhost, 127.0.0.1, ::1, [::1]) and `true`
/// for any other destination. It is the backend's authority over egress (doc
/// 02, invariant 4): the UI only reflects what this decides.
pub fn egress_is_external(base_url: &str) -> bool {
    match extract_host(base_url) {
        Some(host) => !is_local_host(&host),
        // No recognizable host (e.g.: empty base_url): assume external out of
        // caution — better to warn needlessly than to leak audio silently.
        None => true,
    }
}

/// Extracts the host from a URL without depending on a parsing crate: discards
/// the scheme (`http://`), cuts at `/`, `?` or `#`, removes credentials before
/// `@` and the port after `:`. Preserves the IPv6 brackets (`[::1]`).
fn extract_host(url: &str) -> Option<String> {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    // Authority = everything before the first path/query/fragment delimiter.
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    // Discards "user:password@" if present.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host_port = host_port.trim();
    if host_port.is_empty() {
        return None;
    }
    // IPv6 comes in brackets: "[::1]:8555" ⇒ keeps "[::1]".
    if let Some(end) = host_port
        .strip_prefix('[')
        .and_then(|_| host_port.find(']'))
    {
        return Some(host_port[..=end].to_string());
    }
    // Common case: cut the port at ":".
    let host = host_port.split(':').next().unwrap_or(host_port);
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

fn is_local_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    )
}

impl Settings {
    pub fn active_provider(&self) -> Option<&ProviderConfig> {
        self.providers
            .iter()
            .find(|p| p.id == self.active_provider_id)
    }
}

impl Default for Settings {
    fn default() -> Self {
        // Reuses the catalog as the single source: the factory default is the
        // groq + local-server subset (active = groq), without repeating literals.
        let providers = factory_presets()
            .into_iter()
            .filter(|p| p.id == "groq" || p.id == "local-server")
            .collect();
        Settings {
            active_provider_id: "groq".into(),
            providers,
            shortcut: "ctrl+shift+space".into(),
            activation_mode: ActivationMode::default(),
            cancel_shortcut: default_cancel_shortcut(),
            language: Some("pt".into()),
            compress_pauses_over_ms: default_compress_pauses_over_ms(),
            input_device: None,
            play_sounds: default_play_sounds(),
            paste_method: PasteMethod::default(),
            restore_clipboard: false,
            progressive_typing: default_progressive_typing(),
            launch_at_login: false,
            log_level: LogLevel::default(),
            onboarding_completed: false,
            gpu_backend_learning: GpuBackendLearning::default(),
        }
    }
}

/// States of a dictation session (doc 02: DictationSession).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Recording,
    Transcribing,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Backward compatibility: settings.json predating the pause compression
    /// (without `compress_pauses_over_ms`) loads with the default on (2000 ms).
    #[test]
    fn settings_missing_compress_pauses_loads_default() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": "pt"
        }"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(settings.compress_pauses_over_ms, Some(2000));
    }

    /// An explicit `null` in the JSON means off — it does not become the default.
    #[test]
    fn settings_with_compress_pauses_null_stays_off() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": null,
            "compress_pauses_over_ms": null
        }"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(settings.compress_pauses_over_ms, None);
    }

    /// Backward compatibility: settings.json predating onboarding (without
    /// `onboarding_completed`) loads as already completed — an existing
    /// install must not be sent back through the first-run wizard.
    #[test]
    fn settings_missing_onboarding_completed_loads_true() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": "pt"
        }"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert!(settings.onboarding_completed);
    }

    /// A genuinely new install (no settings.json at all) gets the wizard.
    #[test]
    fn default_settings_have_onboarding_incomplete() {
        assert!(!Settings::default().onboarding_completed);
    }

    /// Backward compatibility: settings.json predating push-to-talk (without
    /// `activation_mode` or `cancel_shortcut`) loads with the defaults —
    /// Toggle and "Escape".
    #[test]
    fn settings_missing_activation_loads_toggle_and_escape() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": "pt"
        }"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(settings.activation_mode, ActivationMode::Toggle);
        assert_eq!(settings.cancel_shortcut, "Escape");
    }

    /// Remote live provider config: `live_format` round-trips as snake_case and
    /// old settings (no live fields) still load with `live_format = None`.
    #[test]
    fn provider_live_format_round_trips_and_defaults_to_none() {
        let old = r#"{
            "id": "groq",
            "label": "Groq",
            "base_url": "https://api.groq.com/openai/v1",
            "api_key": null,
            "model": "whisper-large-v3-turbo",
            "sends_audio_externally": true
        }"#;
        let parsed: ProviderConfig = serde_json::from_str(old).unwrap();
        assert_eq!(parsed.live_format, None);
        assert_eq!(parsed.batch_model, None);
        assert_eq!(parsed.live_url, None);

        let live = ProviderConfig {
            id: "deepgram".into(),
            label: "Deepgram".into(),
            kind: ProviderKind::RemoteApi,
            base_url: "https://api.deepgram.com".into(),
            api_key: None,
            model: "nova-3".into(),
            sends_audio_externally: true,
            live_format: Some(LiveFormat::Deepgram),
            batch_model: None,
            live_url: None,
        };
        let json = serde_json::to_string(&live).unwrap();
        assert!(json.contains(r#""live_format":"deepgram""#), "json: {json}");
        let parsed: ProviderConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.live_format, Some(LiveFormat::Deepgram));
        let parsed: LiveFormat =
            serde_json::from_str(&serde_json::to_string(&LiveFormat::OpenAiRealtime).unwrap())
                .unwrap();
        assert_eq!(parsed, LiveFormat::OpenAiRealtime);
    }

    /// The mode's serde values are snake_case ("toggle" / "push_to_talk").
    #[test]
    fn activation_mode_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&ActivationMode::PushToTalk).unwrap(),
            r#""push_to_talk""#
        );
        let parsed: ActivationMode = serde_json::from_str(r#""toggle""#).unwrap();
        assert_eq!(parsed, ActivationMode::Toggle);
    }

    /// Backward compatibility: settings.json predating the selectable microphone
    /// (without `input_device`) loads with the field `None` — stays on the OS's
    /// default microphone. Mirrors the `compress_pauses_over_ms` test.
    #[test]
    fn settings_missing_input_device_loads_as_none() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": "pt"
        }"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(settings.input_device, None);
    }

    /// Backward compatibility: settings.json predating the audible feedback
    /// (without `play_sounds`) loads with the sound ON — the default is `true`.
    #[test]
    fn settings_missing_play_sounds_loads_enabled() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": "pt"
        }"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert!(settings.play_sounds);
    }

    /// An explicit `false` in the JSON turns the sound off — it does not become the default.
    #[test]
    fn settings_with_play_sounds_false_stays_off() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": "pt",
            "play_sounds": false
        }"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert!(!settings.play_sounds);
    }

    /// Backward compatibility: settings.json predating the configurable
    /// injection (without `paste_method`, `restore_clipboard`,
    /// `launch_at_login`) loads with the defaults — paste via clipboard, no
    /// clipboard restore, no autostart.
    #[test]
    fn settings_missing_delivery_config_loads_defaults() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": "pt"
        }"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(settings.paste_method, PasteMethod::Paste);
        assert!(!settings.restore_clipboard);
        assert!(!settings.launch_at_login);
    }

    /// The paste method's serde values are snake_case, with `CtrlShiftV`
    /// becoming "ctrl_shift_v".
    #[test]
    fn paste_method_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&PasteMethod::CtrlShiftV).unwrap(),
            r#""ctrl_shift_v""#
        );
        assert_eq!(
            serde_json::to_string(&PasteMethod::Wtype).unwrap(),
            r#""wtype""#
        );
        let parsed: PasteMethod = serde_json::from_str(r#""type""#).unwrap();
        assert_eq!(parsed, PasteMethod::Type);
    }

    /// The `Default` derives from the catalog: groq + local-server, active = groq.
    #[test]
    fn default_derives_from_catalog_groq_and_local() {
        let settings = Settings::default();
        assert_eq!(settings.active_provider_id, "groq");
        let ids: Vec<&str> = settings.providers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["groq", "local-server"]);
    }

    /// `egress_is_external`: loopback is internal; any other host is external.
    #[test]
    fn egress_distinguishes_local_from_remote() {
        // Local ⇒ false.
        assert!(!egress_is_external("http://localhost:8555/v1"));
        assert!(!egress_is_external("http://127.0.0.1:8555/v1"));
        assert!(!egress_is_external("http://[::1]:8555/v1"));
        assert!(!egress_is_external("http://LocalHost/v1"));
        // Remote ⇒ true.
        assert!(egress_is_external("https://api.groq.com/openai/v1"));
        assert!(egress_is_external("https://api.openai.com/v1"));
        assert!(egress_is_external("http://192.168.0.10:8555/v1"));
        assert!(egress_is_external("https://user:pass@example.com/v1"));
        // No recognizable host ⇒ external out of caution.
        assert!(egress_is_external(""));
    }

    /// History backward compatibility: an old JSONL line (without
    /// `recorded_duration_ms`) remains readable, with the field `None`.
    #[test]
    fn old_history_line_missing_recorded_duration_loads() {
        let old_line = r#"{"text":"old","language":"pt","provider_id":"groq","model":"m","audio_duration_ms":1000,"latency_ms":50,"created_at_ms":111}"#;
        let entry: HistoryEntry = serde_json::from_str(old_line).unwrap();
        assert_eq!(entry.recorded_duration_ms, None);
        assert_eq!(entry.audio_duration_ms, 1000);
        assert_eq!(entry.status, EntryStatus::Done);
    }

    #[test]
    fn gpu_backend_learning_converges_to_skip_when_gl_wastes_every_sample() {
        let mut learning = GpuBackendLearning::default();
        for _ in 0..GPU_LEARNING_SAMPLE_TARGET {
            learning = learning.record_sample(true);
        }
        assert_eq!(learning.sessions_observed, GPU_LEARNING_SAMPLE_TARGET);
        assert_eq!(learning.gl_failures, GPU_LEARNING_SAMPLE_TARGET);
        assert!(learning.skip_gl_probe);
    }

    #[test]
    fn gpu_backend_learning_tolerates_a_single_outlier_sample() {
        let mut learning = GpuBackendLearning::default();
        learning = learning.record_sample(false); // one non-wasted sample
        for _ in 1..GPU_LEARNING_SAMPLE_TARGET {
            learning = learning.record_sample(true);
        }
        assert!(learning.skip_gl_probe);
    }

    #[test]
    fn gpu_backend_learning_keeps_gl_when_it_is_actually_useful() {
        let mut learning = GpuBackendLearning::default();
        for _ in 0..GPU_LEARNING_SAMPLE_TARGET {
            learning = learning.record_sample(false); // GL kept winning
        }
        assert!(!learning.skip_gl_probe);
    }

    #[test]
    fn gpu_backend_learning_stops_sampling_once_converged() {
        let mut learning = GpuBackendLearning::default();
        for _ in 0..GPU_LEARNING_SAMPLE_TARGET {
            learning = learning.record_sample(true);
        }
        assert!(learning.skip_gl_probe);
        let converged = learning;
        // Further samples are no-ops — there's nothing left to observe once
        // future sessions stop attempting GL at all.
        learning = learning.record_sample(false);
        assert_eq!(learning, converged);
    }

    #[test]
    fn gpu_backend_learning_default_is_unlearned() {
        let learning = GpuBackendLearning::default();
        assert_eq!(learning.sessions_observed, 0);
        assert_eq!(learning.gl_failures, 0);
        assert!(!learning.skip_gl_probe);
    }

    /// Progressive typing defaults to ON for old settings.json files and for a
    /// fresh install; an explicit false survives the round-trip.
    #[test]
    fn settings_progressive_typing_defaults_on_and_keeps_explicit_false() {
        let raw = r#"{
            "active_provider_id": "groq",
            "providers": [],
            "shortcut": "ctrl+shift+space",
            "language": "pt"
        }"#;
        let old: Settings = serde_json::from_str(raw).unwrap();
        assert!(old.progressive_typing);
        assert!(Settings::default().progressive_typing);

        let explicit: Settings =
            serde_json::from_str(&raw.replace('}', r#", "progressive_typing": false }"#)).unwrap();
        assert!(!explicit.progressive_typing);
    }
}
