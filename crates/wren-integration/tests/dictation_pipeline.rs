//! Integration tests over the public crates: the real `DictationService` and
//! `CompositeFeedback` with fake I/O ports. These guard the contracts the
//! desktop composition relies on (feedback fan-out and ordering, batch fallback
//! exactly once, persistence round-trips) without microphones or network.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use wren_adapters::{JsonSettingsStore, JsonlHistoryStore, SecretStore, WavRecordingStore};
use wren_core::{
    AudioClip, AudioSource, AudioTap, Capabilities, Clock, CompositeFeedback, DictationService,
    EntryStatus, Feedback, HistoryEntry, HistoryStore, LiveStream, PortError, RecordingStore,
    SessionMetrics, Settings, SettingsStore, Telemetry, TextSink, TextStream, Transcriber,
    Transcript, TranscriptionOptions, Vad, VadOutcome,
};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("wren-it-{tag}-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_clip() -> AudioClip {
    AudioClip {
        samples: vec![0; 16_000],
        sample_rate: 16_000,
        duration_ms: 1_000,
    }
}

struct FakeAudio;
impl AudioSource for FakeAudio {
    fn start(&self) -> Result<(), PortError> {
        Ok(())
    }
    fn start_with_tap(&self, _tap: Arc<dyn AudioTap>) -> Result<(), PortError> {
        Ok(())
    }
    fn stop(&self) -> Result<AudioClip, PortError> {
        Ok(sample_clip())
    }
    fn abort(&self) {}
}

struct FakeVad;
impl Vad for FakeVad {
    fn gate_and_trim(&self, clip: &AudioClip) -> VadOutcome {
        VadOutcome::Speech {
            clip: clip.clone(),
            speech_ms: clip.duration_ms,
        }
    }
}

struct FakeTranscriber {
    live: bool,
    batch_calls: AtomicUsize,
    stream_attempts: AtomicUsize,
}
impl FakeTranscriber {
    fn new(live: bool) -> Self {
        Self {
            live,
            batch_calls: AtomicUsize::new(0),
            stream_attempts: AtomicUsize::new(0),
        }
    }
}
impl Transcriber for FakeTranscriber {
    fn transcribe(
        &self,
        _clip: &AudioClip,
        _options: &TranscriptionOptions,
    ) -> Result<Transcript, PortError> {
        self.batch_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Transcript {
            text: "hello world".into(),
            language: Some("en".into()),
            provider_id: "fake".into(),
            model: "fake-model".into(),
            audio_duration_ms: 1_000,
            latency_ms: 5,
            created_at_ms: 1_000,
            recorded_duration_ms: None,
            live: false,
        })
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            live: self.live,
            sends_audio_externally: false,
            requires_credential: false,
        }
    }
    fn start_stream(
        &self,
        _options: &TranscriptionOptions,
    ) -> Result<Arc<dyn LiveStream>, PortError> {
        self.stream_attempts.fetch_add(1, Ordering::SeqCst);
        // Simulate a provider that advertises live but whose stream cannot open:
        // the core must fall back to batch exactly once.
        Err(PortError::LiveUnsupported)
    }
}

#[derive(Default)]
struct FakeSink {
    delivered: Mutex<Vec<String>>,
}
impl TextSink for FakeSink {
    fn deliver(&self, text: &str) -> Result<(), PortError> {
        self.delivered.lock().unwrap().push(text.to_string());
        Ok(())
    }
    fn start_stream(&self) -> Result<Arc<dyn TextStream>, PortError> {
        Err(PortError::ProgressiveUnsupported)
    }
}

#[derive(Default)]
struct FakeHistory {
    entries: Mutex<Vec<HistoryEntry>>,
}
impl HistoryStore for FakeHistory {
    fn save(&self, entry: &HistoryEntry) -> Result<(), PortError> {
        self.entries.lock().unwrap().push(entry.clone());
        Ok(())
    }
    fn recent(&self, limit: usize) -> Result<Vec<HistoryEntry>, PortError> {
        let mut entries = self.entries.lock().unwrap().clone();
        entries.reverse();
        entries.truncate(limit);
        Ok(entries)
    }
    fn resolve(&self, _created_at_ms: u64, _transcript: &Transcript) -> Result<(), PortError> {
        Ok(())
    }
}

#[derive(Default)]
struct FakeRecordings {
    saved: AtomicUsize,
}
impl RecordingStore for FakeRecordings {
    fn save(&self, _clip: &AudioClip) -> Result<String, PortError> {
        self.saved.fetch_add(1, Ordering::SeqCst);
        Ok("recording.wav".into())
    }
    fn load(&self, _key: &str) -> Result<AudioClip, PortError> {
        Ok(sample_clip())
    }
    fn delete(&self, _key: &str) {}
}

#[derive(Default)]
struct RecordingFeedback {
    events: Mutex<Vec<String>>,
    levels: Mutex<Vec<f32>>,
}
impl Feedback for RecordingFeedback {
    fn recording_started(&self) {
        self.events.lock().unwrap().push("started".into());
    }
    fn audio_level(&self, level: f32) {
        self.levels.lock().unwrap().push(level);
    }
    fn transcribing(&self) {
        self.events.lock().unwrap().push("transcribing".into());
    }
    fn finished(&self, _t: &Transcript) {
        self.events.lock().unwrap().push("finished".into());
    }
    fn failed(&self, _message: &str) {
        self.events.lock().unwrap().push("failed".into());
    }
    fn cancelled(&self) {
        self.events.lock().unwrap().push("cancelled".into());
    }
}

#[derive(Default)]
struct FakeTelemetry {
    records: Mutex<Vec<SessionMetrics>>,
}
impl Telemetry for FakeTelemetry {
    fn record(&self, metrics: &SessionMetrics) {
        self.records.lock().unwrap().push(metrics.clone());
    }
}

struct FakeClock(AtomicU64);
impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.0.fetch_add(10, Ordering::SeqCst)
    }
}

struct Harness {
    service: Arc<DictationService>,
    sink: Arc<FakeSink>,
    history: Arc<FakeHistory>,
    telemetry: Arc<FakeTelemetry>,
    visual: Arc<RecordingFeedback>,
    audio_feedback: Arc<RecordingFeedback>,
    transcriber: Arc<FakeTranscriber>,
}

fn harness(live: bool) -> Harness {
    let visual = Arc::new(RecordingFeedback::default());
    let audio_feedback = Arc::new(RecordingFeedback::default());
    let feedback = Arc::new(CompositeFeedback::new(vec![
        visual.clone(),
        audio_feedback.clone(),
    ]));
    let sink = Arc::new(FakeSink::default());
    let history = Arc::new(FakeHistory::default());
    let telemetry = Arc::new(FakeTelemetry::default());
    let transcriber = Arc::new(FakeTranscriber::new(live));
    let service = Arc::new(DictationService::new(
        Arc::new(FakeAudio),
        Arc::new(FakeVad),
        transcriber.clone(),
        sink.clone(),
        history.clone(),
        Arc::new(FakeRecordings::default()),
        feedback.clone(),
        Arc::new(FakeClock(AtomicU64::new(1_000))),
        telemetry.clone(),
    ));
    Harness {
        service,
        sink,
        history,
        telemetry,
        visual,
        audio_feedback,
        transcriber,
    }
}

#[test]
fn composite_feedback_reaches_both_inners_in_order() {
    let h = harness(false);
    let composite = CompositeFeedback::new(vec![
        h.visual.clone() as Arc<dyn Feedback>,
        h.audio_feedback.clone() as Arc<dyn Feedback>,
    ]);
    composite.recording_started();
    composite.audio_level(0.75);
    composite.transcribing();
    composite.finished(&Transcript {
        text: "ok".into(),
        language: None,
        provider_id: "fake".into(),
        model: "fake".into(),
        audio_duration_ms: 0,
        latency_ms: 0,
        created_at_ms: 0,
        recorded_duration_ms: None,
        live: false,
    });
    for inner in [&h.visual, &h.audio_feedback] {
        assert_eq!(
            inner.events.lock().unwrap().as_slice(),
            ["started", "transcribing", "finished"]
        );
        assert_eq!(inner.levels.lock().unwrap().as_slice(), [0.75]);
    }
}

#[test]
fn dictation_pipeline_delivers_once_and_notifies_visual_and_audio_feedback() {
    let h = harness(false);
    let opts = TranscriptionOptions::default();

    h.service.toggle(&opts).unwrap();
    h.service.toggle(&opts).unwrap();

    assert_eq!(h.transcriber.batch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.transcriber.stream_attempts.load(Ordering::SeqCst), 0);
    assert_eq!(h.sink.delivered.lock().unwrap().as_slice(), ["hello world"]);
    let entries = h.history.recent(10).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].status, EntryStatus::Done);
    assert_eq!(entries[0].text, "hello world");
    assert_eq!(h.telemetry.records.lock().unwrap().len(), 1);
    for inner in [&h.visual, &h.audio_feedback] {
        assert_eq!(
            inner.events.lock().unwrap().as_slice(),
            ["started", "transcribing", "finished"]
        );
    }
}

#[test]
fn live_open_failure_falls_back_to_batch_once_with_full_feedback_sequence() {
    let h = harness(true);
    let opts = TranscriptionOptions::default();

    h.service.toggle(&opts).unwrap();
    h.service.toggle(&opts).unwrap();

    assert_eq!(h.transcriber.stream_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(h.transcriber.batch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.sink.delivered.lock().unwrap().as_slice(), ["hello world"]);
    for inner in [&h.visual, &h.audio_feedback] {
        assert_eq!(
            inner.events.lock().unwrap().as_slice(),
            ["started", "transcribing", "finished"]
        );
    }
}

#[test]
fn cancel_during_recording_notifies_feedback_and_never_calls_provider() {
    let h = harness(false);
    let opts = TranscriptionOptions::default();

    h.service.toggle(&opts).unwrap();
    h.service.cancel();
    h.service.toggle(&opts).unwrap();

    assert_eq!(h.transcriber.batch_calls.load(Ordering::SeqCst), 0);
    assert!(h.sink.delivered.lock().unwrap().is_empty());
    for inner in [&h.visual, &h.audio_feedback] {
        assert_eq!(
            inner.events.lock().unwrap().as_slice(),
            ["started", "cancelled", "started"]
        );
    }
}

#[test]
fn settings_roundtrip_persists_live_fields_and_keeps_api_key_out_of_settings_file() {
    let dir = temp_dir("settings");
    let settings_path = dir.join("settings.json");
    let secrets_path = dir.join("secrets.json");
    let store = JsonSettingsStore::with_secrets(
        settings_path.clone(),
        SecretStore::file_only(secrets_path.clone()),
    );

    let mut settings = Settings::default();
    let provider = settings.providers.first_mut().unwrap();
    provider.api_key = Some("super-secret-key".into());
    provider.live_format = Some(wren_core::LiveFormat::Deepgram);
    provider.batch_model = Some("whisper-large-v3-turbo".into());
    provider.live_url = Some("wss://example.test/live".into());
    settings.progressive_typing = false;
    settings.paste_method = wren_core::PasteMethod::Type;
    settings.gpu_backend_learning = settings.gpu_backend_learning.record_sample(true);

    store.save(&settings).unwrap();

    let raw = std::fs::read_to_string(&settings_path).unwrap();
    assert!(
        !raw.contains("super-secret-key"),
        "settings.json leaked key"
    );
    assert!(raw.contains("\"api_key\": null"));

    let loaded = store.load().unwrap();
    let loaded_provider = loaded.providers.first().unwrap();
    assert_eq!(loaded_provider.api_key.as_deref(), Some("super-secret-key"));
    assert_eq!(
        loaded_provider.live_format,
        Some(wren_core::LiveFormat::Deepgram)
    );
    assert_eq!(
        loaded_provider.batch_model.as_deref(),
        Some("whisper-large-v3-turbo")
    );
    assert_eq!(
        loaded_provider.live_url.as_deref(),
        Some("wss://example.test/live")
    );
    assert!(!loaded.progressive_typing);
    assert_eq!(loaded.paste_method, wren_core::PasteMethod::Type);
    assert_eq!(loaded.gpu_backend_learning, settings.gpu_backend_learning);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn history_and_recording_roundtrip_on_disk() {
    let dir = temp_dir("history");
    let history = JsonlHistoryStore::new(dir.join("history.jsonl"));
    let recordings = WavRecordingStore::new(dir.join("recordings"));
    let clip = sample_clip();

    let key = recordings.save(&clip).unwrap();
    let loaded_clip = recordings.load(&key).unwrap();
    assert_eq!(loaded_clip.samples.len(), clip.samples.len());
    assert_eq!(loaded_clip.sample_rate, clip.sample_rate);

    let transcript = Transcript {
        text: "roundtrip".into(),
        language: Some("pt".into()),
        provider_id: "fake".into(),
        model: "fake".into(),
        audio_duration_ms: 1_000,
        latency_ms: 42,
        created_at_ms: 5_000,
        recorded_duration_ms: None,
        live: true,
    };
    let failed = HistoryEntry {
        status: EntryStatus::Failed,
        text: String::new(),
        language: None,
        provider_id: "fake".into(),
        model: "fake".into(),
        audio_duration_ms: 1_000,
        latency_ms: 0,
        created_at_ms: 5_000,
        error: Some("network failure".into()),
        audio_path: Some(key.clone()),
        recorded_duration_ms: None,
        live: false,
    };
    history.save(&failed).unwrap();
    assert_eq!(history.recent(10).unwrap()[0].status, EntryStatus::Failed);

    history.resolve(5_000, &transcript).unwrap();
    let recent = history.recent(10).unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].status, EntryStatus::Done);
    assert_eq!(recent[0].text, "roundtrip");
    assert!(recent[0].live);

    recordings.delete(&key);
    assert!(!std::path::Path::new(&key).exists());
    let _ = std::fs::remove_dir_all(dir);
}
