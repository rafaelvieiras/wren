//! The `PerformDictation` use case (doc 02). Orchestrates the flow by calling
//! only ports — it does not know whether the Transcriber is Groq, localhost or
//! embedded.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crate::domain::{
    HistoryEntry, Partial, SessionMetrics, SessionOutcome, SessionState, Stage, StageTiming,
    Transcript, TranscriptionOptions, VadOutcome,
};
use crate::ports::{
    AudioSource, AudioTap, Clock, Feedback, HistoryStore, LiveStream, PortError, RecordingStore,
    Telemetry, TextSink, TextStream, Transcriber, Vad,
};

/// Minimum speech to be worth sending (doc 08 §3): below this it is almost
/// always a shortcut pressed by mistake.
const MIN_SPEECH_MS: u64 = 300;

/// Bound on the live feed queue (blocks of canonical PCM). Generous enough to
/// absorb a cold worker spawning and loading its model (0.4–0.7 s) while the
/// capture is already running, while a wedged consumer cannot grow memory
/// without bound (~a few seconds of 16 kHz mono i16 per 256 blocks).
const LIVE_FEED_QUEUE: usize = 256;

/// Tap handed to the audio adapter: forwards canonical PCM blocks into the
/// bounded channel. Runs on the capture thread and NEVER blocks: when the
/// queue is full (consumer far behind or wedged) the block is dropped — the
/// batch floor at the stop still sees the whole clip.
struct ChannelTap(mpsc::SyncSender<Vec<i16>>);

impl AudioTap for ChannelTap {
    fn push(&self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        // Full or disconnected: drop. Blocking here would stall capture.
        let _ = self.0.try_send(samples.to_vec());
    }
}

/// Append-only progressive typing state, shared by the live feeder (which
/// types committed growth while the user speaks) and the stop path (which
/// finishes the remainder or falls back to a single delivery).
struct Progressive {
    stream: Arc<dyn TextStream>,
    state: Mutex<ProgressiveState>,
    /// Set on Escape, on a failed/shrinking prefix, focus loss, or a typing
    /// error — no commit is attempted after this, even if one races.
    halted: AtomicBool,
    session_start_ms: u64,
    clock: Arc<dyn Clock>,
}

struct ProgressiveState {
    active: bool,
    typed: String,
    first_commit_ms: Option<u64>,
    commit_timings: Vec<StageTiming>,
}

/// What `Progressive::settle` hands back to the delivery stage at the stop.
struct ProgressiveSettle {
    /// One `Stage::Deliver` entry per progressive commit (the per-commit split).
    commit_timings: Vec<StageTiming>,
    first_commit_ms: Option<u64>,
    /// Non-empty text still to deliver through `TextSink::deliver` (fallback
    /// remainder, or the full text when nothing progressive was typed).
    fallback: Option<String>,
}

impl Progressive {
    fn new(stream: Arc<dyn TextStream>, clock: Arc<dyn Clock>, session_start_ms: u64) -> Self {
        Progressive {
            stream,
            state: Mutex::new(ProgressiveState {
                active: true,
                typed: String::new(),
                first_commit_ms: None,
                commit_timings: Vec::new(),
            }),
            halted: AtomicBool::new(false),
            session_start_ms,
            clock,
        }
    }

    /// Feeds the engine's committed prefix: types only the new suffix, never
    /// the tentative tail. A prefix that does not start with what was already
    /// typed halts progressive mode (the stop path falls back).
    fn observe_committed(&self, committed: &str) {
        if self.halted.load(Ordering::SeqCst) {
            return;
        }
        let delta = {
            let mut state = self.state.lock().unwrap();
            if !state.active || self.halted.load(Ordering::SeqCst) {
                return;
            }
            if !committed.starts_with(&state.typed) {
                state.active = false;
                drop(state);
                self.halted.store(true, Ordering::SeqCst);
                self.stream.abort();
                return;
            }
            if committed.len() <= state.typed.len() {
                return;
            }
            committed[state.typed.len()..].to_string()
        };
        let _ = self.commit_delta(&delta);
    }

    fn commit_delta(&self, delta: &str) -> Result<(), PortError> {
        if self.halted.load(Ordering::SeqCst) {
            return Err(PortError::Other("progressive typing halted".into()));
        }
        let started = self.clock.now_ms();
        let result = self.stream.commit(delta);
        let elapsed = self.clock.now_ms().saturating_sub(started);
        match result {
            Ok(()) => {
                let mut state = self.state.lock().unwrap();
                if !state.active || self.halted.load(Ordering::SeqCst) {
                    return Ok(());
                }
                state.typed.push_str(delta);
                if state.first_commit_ms.is_none() {
                    state.first_commit_ms =
                        Some(self.clock.now_ms().saturating_sub(self.session_start_ms));
                }
                state.commit_timings.push(StageTiming {
                    stage: Stage::Deliver,
                    duration_ms: elapsed,
                    audio_bytes: None,
                });
                Ok(())
            }
            Err(e) => {
                self.state.lock().unwrap().active = false;
                self.halted.store(true, Ordering::SeqCst);
                self.stream.abort();
                Err(e)
            }
        }
    }

    /// Stop progressive typing now (Escape or early discard). The text already
    /// typed cannot be removed; no later commit types anything.
    fn abort(&self) {
        self.halted.store(true, Ordering::SeqCst);
        self.state.lock().unwrap().active = false;
        self.stream.abort();
    }

    /// At the stop, after the final transcript is known: type the committed
    /// remainder through the stream if the prefix still agrees; otherwise
    /// return the untyped text for a single `TextSink::deliver`. Never types
    /// tentative text, never backspaces and never retypes a typed prefix.
    fn settle(&self, final_text: &str) -> ProgressiveSettle {
        let active = {
            let state = self.state.lock().unwrap();
            state.active && !self.halted.load(Ordering::SeqCst)
        };
        let mut progressive_ok = false;
        if active {
            let typed = self.state.lock().unwrap().typed.clone();
            if final_text.starts_with(&typed) {
                let delta = final_text[typed.len()..].to_string();
                let committed = if delta.is_empty() {
                    true
                } else {
                    self.commit_delta(&delta).is_ok()
                };
                if committed {
                    let still_active = {
                        let state = self.state.lock().unwrap();
                        state.active && !self.halted.load(Ordering::SeqCst)
                    };
                    if still_active {
                        self.stream.finish();
                        progressive_ok = true;
                    } else {
                        self.stream.abort();
                    }
                }
            } else {
                self.state.lock().unwrap().active = false;
                self.halted.store(true, Ordering::SeqCst);
                self.stream.abort();
            }
        }

        let (typed, first_commit_ms, commit_timings) = {
            let state = self.state.lock().unwrap();
            (
                state.typed.clone(),
                state.first_commit_ms,
                state.commit_timings.clone(),
            )
        };
        let fallback = if progressive_ok {
            None
        } else {
            if active {
                self.stream.abort();
            }
            let rest = if typed.is_empty() || !final_text.starts_with(&typed) {
                final_text.to_string()
            } else {
                final_text[typed.len()..].to_string()
            };
            (!rest.is_empty()).then_some(rest)
        };
        ProgressiveSettle {
            commit_timings,
            first_commit_ms,
            fallback,
        }
    }
}

/// Feeder of a recording's live session: drains the tap channel into the
/// stream on its own thread, so `feed()` (which decodes) never runs on the
/// capture thread. Dropping it stops the thread without waiting (Escape must
/// return immediately); `finish_feeding` joins at the stop instead.
struct LiveFeeder {
    stream: Arc<dyn LiveStream>,
    sender: Option<mpsc::SyncSender<Vec<i16>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LiveFeeder {
    fn spawn(
        stream: Arc<dyn LiveStream>,
        rx: mpsc::Receiver<Vec<i16>>,
        sender: mpsc::SyncSender<Vec<i16>>,
        progressive: Option<Arc<Progressive>>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let stream_thread = stream.clone();
        let handle = std::thread::Builder::new()
            .name("wren-live-feed".into())
            .spawn(move || feed_loop(rx, stream_thread, stop_thread, progressive))
            .ok();
        LiveFeeder {
            stream,
            sender: Some(sender),
            stop,
            handle,
        }
    }

    /// At the stop: stops accepting new blocks, feeds whatever is already
    /// queued and joins the feeder so the stream has all audio up to the stop
    /// BEFORE `finalize` runs.
    fn finish_feeding(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.sender.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveFeeder {
    fn drop(&mut self) {
        // Detach without waiting; the stop flag ends the loop within one tick.
        self.stop.store(true, Ordering::SeqCst);
        self.sender.take();
    }
}

fn feed_loop(
    rx: mpsc::Receiver<Vec<i16>>,
    stream: Arc<dyn LiveStream>,
    stop: Arc<AtomicBool>,
    progressive: Option<Arc<Progressive>>,
) {
    let feed_and_observe = |block: &[i16]| {
        stream.feed(block);
        if let Some(progressive) = &progressive {
            progressive.observe_committed(&stream.partial().committed);
        }
    };
    loop {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(block) => feed_and_observe(&block),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::SeqCst) {
                    // Drain what is still queued so the tail loses nothing.
                    while let Ok(block) = rx.try_recv() {
                        feed_and_observe(&block);
                    }
                    break;
                }
            }
        }
    }
}

pub struct DictationService {
    audio: Arc<dyn AudioSource>,
    vad: Arc<dyn Vad>,
    transcriber: Arc<dyn Transcriber>,
    sink: Arc<dyn TextSink>,
    history: Arc<dyn HistoryStore>,
    recordings: Arc<dyn RecordingStore>,
    feedback: Arc<dyn Feedback>,
    clock: Arc<dyn Clock>,
    telemetry: Arc<dyn Telemetry>,
    state: Mutex<SessionState>,
    /// Live stream of the current session (when the provider can stream),
    /// shared with `cancel()` so Escape ends the provider session too, not just
    /// the local state.
    live_stream: Mutex<Option<Arc<dyn LiveStream>>>,
    /// Feeder of the recording's tap (present only while recording live).
    live_feeder: Mutex<Option<LiveFeeder>>,
    /// Append-only progressive typing stream of the current session (present
    /// when the live path is open and the sink supports progressive typing).
    progressive: Mutex<Option<Arc<Progressive>>>,
    /// The same text stream, kept directly so `cancel()` can abort it even if
    /// the stop path already took the `Progressive` state to settle.
    text_stream: Mutex<Option<Arc<dyn TextStream>>>,
    /// The session's epoch. Increments when a cancellation happens during
    /// transcription: the thread hung on the network compares the epoch it
    /// captured when it returns and, if it diverged, discards the result (see
    /// `finish`/`cancel`). This is what makes Escape return to Idle immediately,
    /// without waiting for the network timeout.
    epoch: AtomicU64,
}

/// What happened in a `toggle()` — the caller (global shortcut) does not need
/// to know about the internal state.
#[derive(Debug, PartialEq, Eq)]
pub enum ToggleOutcome {
    Started,
    Finished,
    /// Toggle received while transcribing — ignored.
    Busy,
}

impl DictationService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        audio: Arc<dyn AudioSource>,
        vad: Arc<dyn Vad>,
        transcriber: Arc<dyn Transcriber>,
        sink: Arc<dyn TextSink>,
        history: Arc<dyn HistoryStore>,
        recordings: Arc<dyn RecordingStore>,
        feedback: Arc<dyn Feedback>,
        clock: Arc<dyn Clock>,
        telemetry: Arc<dyn Telemetry>,
    ) -> Self {
        DictationService {
            audio,
            vad,
            transcriber,
            sink,
            history,
            recordings,
            feedback,
            clock,
            telemetry,
            state: Mutex::new(SessionState::Idle),
            live_stream: Mutex::new(None),
            live_feeder: Mutex::new(None),
            progressive: Mutex::new(None),
            text_stream: Mutex::new(None),
            epoch: AtomicU64::new(0),
        }
    }

    pub fn state(&self) -> SessionState {
        *self.state.lock().unwrap()
    }

    /// A single press of the global shortcut: starts recording if idle,
    /// finishes (transcribes and delivers) if recording.
    pub fn toggle(&self, options: &TranscriptionOptions) -> Result<ToggleOutcome, PortError> {
        let current = self.state();
        match current {
            SessionState::Idle => {
                self.start_recording(options).inspect_err(|e| {
                    self.feedback.failed(&e.to_string());
                })?;
                Ok(ToggleOutcome::Started)
            }
            SessionState::Recording => {
                self.finish(options)?;
                Ok(ToggleOutcome::Finished)
            }
            SessionState::Transcribing => Ok(ToggleOutcome::Busy),
        }
    }

    /// Cancels the ongoing session, discarding the audio. Works both during
    /// recording and during transcription: in the latter case the transcription
    /// may be hung on a slow/dead network call — the cancellation increments the
    /// epoch (the transcription thread discards the result when it returns) and
    /// returns to Idle IMMEDIATELY, without waiting for the timeout. It is
    /// Escape's emergency exit.
    pub fn cancel(&self) {
        // Transition to Idle under the lock, then do the (possibly slow)
        // teardown work AFTER releasing it — same discipline as `finish`:
        // never hold `state` across a blocking call into the audio adapter,
        // or a wedged device teardown (e.g. cpal stream drop stuck on a
        // sleep/resume or a yanked USB mic) would deadlock every future
        // `state()`/`toggle()`/`cancel()` call, including the one driving the
        // global shortcut handler itself.
        let previous = {
            let mut state = self.state.lock().unwrap();
            let previous = *state;
            match previous {
                SessionState::Recording => *state = SessionState::Idle,
                SessionState::Transcribing => {
                    self.epoch.fetch_add(1, Ordering::SeqCst);
                    *state = SessionState::Idle;
                }
                SessionState::Idle => {}
            }
            previous
        };
        // End the live provider session in BOTH states: while recording, stop
        // feeding and cancel; while finalizing (Transcribing), a live socket
        // must not keep the microphone streaming after the user aborted.
        if previous != SessionState::Idle {
            // Escape stops progressive typing at once: text already typed
            // stays, the untyped remainder is discarded (no final delivery).
            if let Some(progressive) = self.progressive.lock().unwrap().take() {
                progressive.abort();
            }
            if let Some(text_stream) = self.text_stream.lock().unwrap().take() {
                text_stream.abort();
            }
            if let Some(mut feeder) = self.live_feeder.lock().unwrap().take() {
                feeder.stop.store(true, Ordering::SeqCst);
                feeder.sender.take();
                feeder.handle.take();
            }
            if let Some(stream) = self.live_stream.lock().unwrap().take() {
                stream.cancel();
            }
        }
        match previous {
            SessionState::Recording => {
                self.audio.abort();
                self.feedback.cancelled();
            }
            SessionState::Transcribing => self.feedback.cancelled(),
            SessionState::Idle => {}
        }
    }

    /// Latest live preview of the current session (committed prefix + tentative
    /// tail), when a live stream is open. Display-only; `None` outside a live
    /// session. Whoever displays it (overlay, incremental typing) decides.
    pub fn live_partial(&self) -> Option<Partial> {
        self.live_stream
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.partial())
    }

    fn start_recording(&self, options: &TranscriptionOptions) -> Result<(), PortError> {
        // Capture starts BEFORE the live stream opens: the microphone is on
        // from the shortcut press. The tap buffers canonical blocks in a
        // bounded queue while the worker spawns/loads (0.4–0.7 s), so the first
        // word is not lost; the batch floor still sees the whole clip.
        if self.transcriber.capabilities().live {
            let session_started_ms = self.clock.now_ms();
            let (tx, rx) = mpsc::sync_channel::<Vec<i16>>(LIVE_FEED_QUEUE);
            let tap: Arc<dyn AudioTap> = Arc::new(ChannelTap(tx.clone()));
            self.audio.start_with_tap(tap)?;
            // Opening the live session is best-effort: any failure keeps the
            // batch flow (the tap's channel is simply dropped).
            let live = self.transcriber.start_stream(options).ok().map(|stream| {
                // Progressive typing is opt-in per method/platform: the sink
                // answers `ProgressiveUnsupported` for paste methods, the
                // setting off, or a missing focus guard — the session then
                // delivers once at the end, exactly as before.
                let progressive = self.sink.start_stream().ok().map(|text_stream| {
                    (
                        Arc::new(Progressive::new(
                            text_stream.clone(),
                            self.clock.clone(),
                            session_started_ms,
                        )),
                        text_stream,
                    )
                });
                (
                    LiveFeeder::spawn(stream, rx, tx, progressive.as_ref().map(|(p, _)| p.clone())),
                    progressive,
                )
            });
            // Publish the live session and the Recording state together, under
            // the state lock, so a late-finishing previous session cannot clear
            // this one's stream (see `finish`).
            let mut state = self.state.lock().unwrap();
            if let Some((feeder, progressive)) = live {
                *self.live_stream.lock().unwrap() = Some(feeder.stream.clone());
                *self.live_feeder.lock().unwrap() = Some(feeder);
                *self.progressive.lock().unwrap() = progressive.as_ref().map(|(p, _)| p.clone());
                *self.text_stream.lock().unwrap() = progressive.map(|(_, ts)| ts);
            }
            *state = SessionState::Recording;
        } else {
            self.audio.start()?;
            *self.state.lock().unwrap() = SessionState::Recording;
        }
        self.feedback.recording_started();
        Ok(())
    }

    fn finish(&self, options: &TranscriptionOptions) -> Result<(), PortError> {
        // Capture the epoch under the same lock as the transition to
        // Transcribing: if a cancellation races during the network call, it
        // increments the epoch and this thread detects the divergence when it
        // returns (see `transcribe_and_deliver` and the state resumption below).
        // Capturing it here closes the race between toggle and finish (cancelled
        // midway ⇒ nothing to finish).
        let my_epoch = {
            let mut state = self.state.lock().unwrap();
            if *state != SessionState::Recording {
                return Ok(());
            }
            *state = SessionState::Transcribing;
            self.epoch.load(Ordering::SeqCst)
        };
        // The overlay enters "processing" RIGHT at the stop — before stop() and
        // the VAD, which on long audio take perceptible wall-clock time. Without
        // this the bubble stays stuck on the recording waveform (frozen, since
        // no more levels arrive) until the VAD finishes, and only then shows the
        // processing. Covers the whole end-of-recording → delivery span.
        self.feedback.transcribing();
        // Stop timestamp for `finish_deliver_ms`, only when progressive typing
        // is actually open (non-progressive sessions pay no extra clock read).
        let stop_ms = if self.progressive.lock().unwrap().is_some() {
            Some(self.clock.now_ms())
        } else {
            None
        };

        let result = self.transcribe_and_deliver(options, my_epoch, stop_ms);

        // Only resume the state if nobody cancelled/restarted midway: a cancel
        // during transcription already returned to Idle and emitted the feedback
        // — this thread must not overwrite that (nor a new session started
        // afterwards). The epoch divergence is the signal.
        let mut state = self.state.lock().unwrap();
        if self.epoch.load(Ordering::SeqCst) == my_epoch {
            *state = SessionState::Idle;
            // Release our reference to the live stream (`cancel()` already
            // took it if it ran). Holding the state lock keeps a new session
            // from publishing its own stream between the Idle reset and here.
            *self.live_stream.lock().unwrap() = None;
            // Also release the feeder on early returns (VAD discard, empty
            // clip): dropping it stops the feed thread — the tap is already
            // gone after `audio.stop()`.
            *self.live_feeder.lock().unwrap() = None;
            // Close any progressive stream left open by an early return
            // (discard, failure, empty clip) — no text may be typed later.
            if let Some(progressive) = self.progressive.lock().unwrap().take() {
                progressive.abort();
            }
            if let Some(text_stream) = self.text_stream.lock().unwrap().take() {
                text_stream.abort();
            }
            if let Err(err) = &result {
                // A provider error does not crash the app: it becomes feedback (doc 02, inv. 7).
                self.feedback.failed(&err.to_string());
            }
        }
        result
    }

    fn transcribe_and_deliver(
        &self,
        options: &TranscriptionOptions,
        my_epoch: u64,
        stop_ms: Option<u64>,
    ) -> Result<(), PortError> {
        // Local telemetry: measures each stage's wall-clock (via Clock) and
        // samples the process's RSS at the heavy points. Never leaves the machine.
        let rss_start = self.telemetry.sample_rss();
        let mut rss_peak = rss_start;
        let mut stages: Vec<StageTiming> = Vec::new();

        // Stage: end the capture and materialize the clip.
        let t = self.clock.now_ms();
        let clip = self.audio.stop()?;
        let clip_bytes = (clip.samples.len() * 2) as u64;
        stages.push(StageTiming {
            stage: Stage::CaptureStop,
            duration_ms: self.clock.now_ms().saturating_sub(t),
            audio_bytes: Some(clip_bytes),
        });
        if clip.is_empty() {
            return Err(PortError::Other("empty recording".into()));
        }
        // Duration actually dictated, before the VAD shortened it (trim + pause
        // compression) — the history records both so as not to lie to the user.
        let recorded_duration_ms = clip.duration_ms;

        // Stage: VAD gate (doc 08 §3). Silence/an accident does not pay the
        // provider's 10 s minimum nor turn into a hallucination. A discard is
        // not a session error — the feedback explains and the flow ends cleanly.
        let t = self.clock.now_ms();
        let vad_outcome = self.vad.gate_and_trim(&clip);
        let vad_ms = self.clock.now_ms().saturating_sub(t);
        let clip = match vad_outcome {
            VadOutcome::Speech { clip, speech_ms } if speech_ms >= MIN_SPEECH_MS => clip,
            _ => {
                stages.push(StageTiming {
                    stage: Stage::Vad,
                    duration_ms: vad_ms,
                    audio_bytes: Some(clip_bytes),
                });
                self.emit_metrics(
                    SessionOutcome::DiscardedNoSpeech,
                    String::new(),
                    String::new(),
                    recorded_duration_ms,
                    0,
                    stages,
                    rss_start,
                    rss_peak,
                    false,
                    None,
                    None,
                    None,
                );
                self.feedback.failed("no speech detected — nothing sent");
                return Ok(());
            }
        };
        let sent_bytes = (clip.samples.len() * 2) as u64;
        stages.push(StageTiming {
            stage: Stage::Vad,
            duration_ms: vad_ms,
            audio_bytes: Some(sent_bytes),
        });

        // Stage: safety net — the audio goes to disk BEFORE the API. If the
        // transcription fails, the recording survives in the history for retry.
        let t = self.clock.now_ms();
        let preserved = self.recordings.save(&clip).ok();
        stages.push(StageTiming {
            stage: Stage::PersistAudio,
            duration_ms: self.clock.now_ms().saturating_sub(t),
            audio_bytes: Some(sent_bytes),
        });

        // Stage: the transcription tail. A live session already decoded the
        // audio while the user spoke: only `finalize` remains at the stop
        // (`LiveTail`). If the stream errors or yields empty text, the batch
        // transcribes the whole clip ONCE — the batch path stays the floor,
        // never an alternative reachable only by configuration.
        let mut feeder = self.live_feeder.lock().unwrap().take();
        let mut latency_ms = 0u64;
        let mut live_used = false;
        let result = if let Some(feeder) = feeder.as_mut() {
            let started = self.clock.now_ms();
            feeder.finish_feeding();
            let finalized = feeder.stream.finalize();
            let tail_ms = self.clock.now_ms().saturating_sub(started);
            stages.push(StageTiming {
                stage: Stage::LiveTail,
                duration_ms: tail_ms,
                audio_bytes: Some(sent_bytes),
            });
            latency_ms += tail_ms;
            match finalized {
                Ok(mut t) if !t.text.trim().is_empty() => {
                    t.live = true;
                    live_used = true;
                    Ok(t)
                }
                _ if self.epoch.load(Ordering::SeqCst) != my_epoch => {
                    // Escape cancelled the session while finalize was in
                    // flight: do not pay a batch fallback for a result that is
                    // going to be discarded below.
                    Err(PortError::Other("cancelled".into()))
                }
                _ => {
                    let started = self.clock.now_ms();
                    let batch = self
                        .transcriber
                        .transcribe(&clip, options)
                        .and_then(non_empty);
                    let batch_ms = self.clock.now_ms().saturating_sub(started);
                    stages.push(StageTiming {
                        stage: Stage::Transcribe,
                        duration_ms: batch_ms,
                        audio_bytes: Some(sent_bytes),
                    });
                    latency_ms += batch_ms;
                    batch
                }
            }
        } else {
            let started = self.clock.now_ms();
            let batch = self
                .transcriber
                .transcribe(&clip, options)
                .and_then(non_empty);
            let batch_ms = self.clock.now_ms().saturating_sub(started);
            stages.push(StageTiming {
                stage: Stage::Transcribe,
                duration_ms: batch_ms,
                audio_bytes: Some(sent_bytes),
            });
            latency_ms += batch_ms;
            batch
        };
        drop(feeder);
        rss_peak = max_rss(rss_peak, self.telemetry.sample_rss());

        // Cancellation point: if the user aborted (Escape) during the network
        // call, the epoch diverged. Discard everything — no delivery, no history
        // record — and clean up the preserved audio. `cancel()` already returned
        // the session to Idle and emitted the feedback; delivering here would
        // paste a text the user already gave up on receiving.
        if self.epoch.load(Ordering::SeqCst) != my_epoch {
            if let Some(path) = preserved {
                self.recordings.delete(&path);
            }
            self.emit_metrics(
                SessionOutcome::Cancelled,
                String::new(),
                String::new(),
                recorded_duration_ms,
                clip.duration_ms,
                stages,
                rss_start,
                rss_peak,
                false,
                self.transcriber.estimated_cost_usd(clip.duration_ms),
                None,
                None,
            );
            return Ok(());
        }

        let mut transcript = match result {
            Ok(t) => t,
            Err(err) => {
                let mut entry = HistoryEntry::failed(
                    err.to_string(),
                    preserved,
                    clip.duration_ms,
                    self.clock.now_ms(),
                );
                entry.recorded_duration_ms = Some(recorded_duration_ms);
                // Even without history the audio is already on disk; propagate
                // the original error, which is what the user needs to see.
                let _ = self.history.save(&entry);
                self.emit_metrics(
                    SessionOutcome::Failed,
                    String::new(),
                    String::new(),
                    recorded_duration_ms,
                    clip.duration_ms,
                    stages,
                    rss_start,
                    rss_peak,
                    false,
                    None,
                    None,
                    None,
                );
                return Err(err);
            }
        };

        // The tail + batch spans ARE the provider's latency (same measurement).
        transcript.latency_ms = latency_ms;
        transcript.audio_duration_ms = clip.duration_ms;
        transcript.recorded_duration_ms = Some(recorded_duration_ms);
        transcript.created_at_ms = self.clock.now_ms();

        // History BEFORE delivery: if the paste fails, the text is already saved.
        if let Err(err) = self.history.save(&HistoryEntry::done(&transcript)) {
            self.feedback.failed(&format!("history not saved: {err}"));
        }
        if let Some(path) = preserved {
            self.recordings.delete(&path);
        }

        // Stage: delivery to the focused app. With a progressive stream open,
        // `settle` types the committed remainder (or leaves a fallback text):
        // the per-commit `Stage::Deliver` entries were already collected, and
        // only a remaining fallback runs the configured `sink.deliver` once.
        let progressive = self.progressive.lock().unwrap().take();
        let progressive_was_open = progressive.is_some();
        let mut first_commit_ms = None;
        let deliver_result = if let Some(progressive) = progressive {
            let settle = progressive.settle(&transcript.text);
            // Settled: drop the direct abort handle (cancel lost its window to
            // stop typing; it has already marked the epoch if it raced).
            let direct_stream = self.text_stream.lock().unwrap().take();
            if self.epoch.load(Ordering::SeqCst) != my_epoch {
                if let Some(text_stream) = direct_stream {
                    text_stream.abort();
                }
                self.emit_metrics(
                    SessionOutcome::Cancelled,
                    String::new(),
                    String::new(),
                    recorded_duration_ms,
                    clip.duration_ms,
                    stages,
                    rss_start,
                    rss_peak,
                    live_used,
                    self.transcriber.estimated_cost_usd(clip.duration_ms),
                    None,
                    None,
                );
                return Ok(());
            }
            first_commit_ms = settle.first_commit_ms;
            stages.extend(settle.commit_timings);
            match settle.fallback {
                Some(text) => {
                    let t = self.clock.now_ms();
                    let result = self.sink.deliver(&text);
                    stages.push(StageTiming {
                        stage: Stage::Deliver,
                        duration_ms: self.clock.now_ms().saturating_sub(t),
                        audio_bytes: None,
                    });
                    result
                }
                None => Ok(()),
            }
        } else {
            let t = self.clock.now_ms();
            let result = self.sink.deliver(&transcript.text);
            stages.push(StageTiming {
                stage: Stage::Deliver,
                duration_ms: self.clock.now_ms().saturating_sub(t),
                audio_bytes: None,
            });
            result
        };
        let finish_deliver_ms = if progressive_was_open {
            stop_ms.map(|start| self.clock.now_ms().saturating_sub(start))
        } else {
            None
        };
        rss_peak = max_rss(rss_peak, self.telemetry.sample_rss());

        // Record BEFORE propagating a delivery error: it already transcribed and
        // saved; the metric must not be lost just because the paste failed.
        let outcome = if deliver_result.is_ok() {
            SessionOutcome::Delivered
        } else {
            SessionOutcome::Failed
        };
        self.emit_metrics(
            outcome,
            transcript.provider_id.clone(),
            transcript.model.clone(),
            recorded_duration_ms,
            clip.duration_ms,
            stages,
            rss_start,
            rss_peak,
            live_used,
            self.transcriber.estimated_cost_usd(clip.duration_ms),
            first_commit_ms,
            finish_deliver_ms,
        );

        deliver_result?;
        self.feedback.finished(&transcript);
        Ok(())
    }

    /// Builds and reports the session's metrics to the telemetry port.
    /// `total_ms` is the wall-clock sum of the measured stages.
    #[allow(clippy::too_many_arguments)]
    fn emit_metrics(
        &self,
        outcome: SessionOutcome,
        provider_id: String,
        model: String,
        recorded_duration_ms: u64,
        sent_audio_duration_ms: u64,
        stages: Vec<StageTiming>,
        rss_start: Option<u64>,
        rss_peak: Option<u64>,
        live: bool,
        estimated_cost_usd: Option<f64>,
        first_commit_ms: Option<u64>,
        finish_deliver_ms: Option<u64>,
    ) {
        let total_ms = stages.iter().map(|s| s.duration_ms).sum();
        self.telemetry.record(&SessionMetrics {
            created_at_ms: self.clock.now_ms(),
            outcome,
            provider_id,
            model,
            recorded_duration_ms,
            sent_audio_duration_ms,
            total_ms,
            stages,
            rss_start_bytes: rss_start,
            rss_peak_bytes: rss_peak,
            live,
            estimated_cost_usd,
            first_commit_ms,
            finish_deliver_ms,
        });
    }

    /// Resends a failed entry to the active provider. It does not inject the
    /// text — the focused app is no longer the original destination; the caller
    /// decides what to do (e.g.: clipboard). On success the entry becomes `done`
    /// (keeping the original instant) and the preserved audio is deleted.
    pub fn retry(
        &self,
        entry: &HistoryEntry,
        options: &TranscriptionOptions,
    ) -> Result<Transcript, PortError> {
        let path = entry
            .audio_path
            .as_deref()
            .ok_or_else(|| PortError::Other("entry with no preserved audio".into()))?;
        let clip = self.recordings.load(path)?;

        let rss_start = self.telemetry.sample_rss();
        let sent_bytes = (clip.samples.len() * 2) as u64;
        let recorded_ms = entry.recorded_duration_ms.unwrap_or(clip.duration_ms);

        let started = self.clock.now_ms();
        let result = self
            .transcriber
            .transcribe(&clip, options)
            .and_then(non_empty);
        let transcribe_ms = self.clock.now_ms().saturating_sub(started);
        let rss_peak = max_rss(rss_start, self.telemetry.sample_rss());
        let stages = vec![StageTiming {
            stage: Stage::Transcribe,
            duration_ms: transcribe_ms,
            audio_bytes: Some(sent_bytes),
        }];

        let mut transcript = match result {
            Ok(t) => t,
            Err(err) => {
                self.emit_metrics(
                    SessionOutcome::Failed,
                    String::new(),
                    String::new(),
                    recorded_ms,
                    clip.duration_ms,
                    stages,
                    rss_start,
                    rss_peak,
                    false,
                    None,
                    None,
                    None,
                );
                return Err(err);
            }
        };
        transcript.latency_ms = transcribe_ms;
        transcript.audio_duration_ms = clip.duration_ms;
        // The retry uses the clip already processed by the VAD; the original
        // duration only exists in the failure record — propagate it so as not
        // to lose the honesty.
        transcript.recorded_duration_ms = entry.recorded_duration_ms;
        transcript.created_at_ms = entry.created_at_ms;

        self.history.resolve(entry.created_at_ms, &transcript)?;
        self.recordings.delete(path);
        self.emit_metrics(
            SessionOutcome::Delivered,
            transcript.provider_id.clone(),
            transcript.model.clone(),
            recorded_ms,
            clip.duration_ms,
            stages,
            rss_start,
            rss_peak,
            false,
            self.transcriber.estimated_cost_usd(clip.duration_ms),
            None,
            None,
        );
        Ok(transcript)
    }
}

/// Rejects an empty transcription as an error (an empty answer is not a result).
fn non_empty(t: Transcript) -> Result<Transcript, PortError> {
    if t.text.trim().is_empty() {
        Err(PortError::Other("empty transcription".into()))
    } else {
        Ok(t)
    }
}

/// The larger of two RSS samples, tolerating `None` (an OS that does not expose memory).
fn max_rss(current: Option<u64>, sample: Option<u64>) -> Option<u64> {
    match (current, sample) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Builds a partial `Transcript` — a helper for adapters to fill in only what
/// they know (text/language/provider); the use case completes the rest.
pub fn partial_transcript(
    text: String,
    language: Option<String>,
    provider_id: &str,
    model: &str,
) -> Transcript {
    Transcript {
        text,
        language,
        provider_id: provider_id.to_string(),
        model: model.to_string(),
        audio_duration_ms: 0,
        latency_ms: 0,
        created_at_ms: 0,
        recorded_duration_ms: None,
        live: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AudioClip, Capabilities, EntryStatus, Partial};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    struct FakeAudio {
        aborted: AtomicBool,
        fail_on_start: bool,
        /// Tap captured by the live path in `start_with_tap`.
        tap: Mutex<Option<Arc<dyn AudioTap>>>,
    }
    impl FakeAudio {
        fn new() -> Self {
            FakeAudio {
                aborted: AtomicBool::new(false),
                fail_on_start: false,
                tap: Mutex::new(None),
            }
        }
        /// Pushes canonical samples through the tap the capture received —
        /// what cpal's callback does during a live recording.
        fn push_tap(&self, samples: &[i16]) {
            let tap = self
                .tap
                .lock()
                .unwrap()
                .clone()
                .expect("start_with_tap did not receive a tap");
            tap.push(samples);
        }
    }
    impl AudioSource for FakeAudio {
        fn start(&self) -> Result<(), PortError> {
            if self.fail_on_start {
                return Err(PortError::AudioUnavailable("no mic".into()));
            }
            Ok(())
        }
        fn start_with_tap(&self, tap: Arc<dyn AudioTap>) -> Result<(), PortError> {
            *self.tap.lock().unwrap() = Some(tap);
            self.start()
        }
        fn stop(&self) -> Result<AudioClip, PortError> {
            // 24000 samples @ 16 kHz = 1500 ms.
            Ok(AudioClip {
                samples: vec![0i16; 24_000],
                sample_rate: 16_000,
                duration_ms: 1500,
            })
        }
        fn abort(&self) {
            self.aborted.store(true, Ordering::SeqCst);
        }
    }

    /// Configurable VAD: in passthrough it returns the whole clip as speech;
    /// otherwise it simulates the gate (NoSpeech or short speech).
    struct FakeVad {
        mode: VadMode,
    }
    enum VadMode {
        Passthrough,
        NoSpeech,
        ShortSpeech(u64),
        /// Simulates trim + pause compression: returns the clip halved.
        Halved,
    }
    impl Vad for FakeVad {
        fn gate_and_trim(&self, clip: &AudioClip) -> VadOutcome {
            match self.mode {
                VadMode::Passthrough => VadOutcome::Speech {
                    clip: clip.clone(),
                    speech_ms: clip.duration_ms,
                },
                VadMode::NoSpeech => VadOutcome::NoSpeech,
                VadMode::ShortSpeech(ms) => VadOutcome::Speech {
                    clip: clip.clone(),
                    speech_ms: ms,
                },
                VadMode::Halved => {
                    let samples = clip.samples[..clip.samples.len() / 2].to_vec();
                    let duration_ms = clip.duration_ms / 2;
                    VadOutcome::Speech {
                        clip: AudioClip {
                            samples,
                            sample_rate: clip.sample_rate,
                            duration_ms,
                        },
                        speech_ms: duration_ms,
                    }
                }
            }
        }
    }

    /// Probe VAD: at the moment it runs, it records whether the feedback has
    /// already emitted "transcribing". Proves that the overlay enters processing
    /// BEFORE the VAD's heavy work — the frozen-bubble regression on long audio.
    struct ProbeVad {
        feedback: Arc<FakeFeedback>,
        transcribing_before_vad: Arc<AtomicBool>,
    }
    impl Vad for ProbeVad {
        fn gate_and_trim(&self, clip: &AudioClip) -> VadOutcome {
            let seen = self
                .feedback
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e == "transcribing");
            self.transcribing_before_vad.store(seen, Ordering::SeqCst);
            VadOutcome::Speech {
                clip: clip.clone(),
                speech_ms: clip.duration_ms,
            }
        }
    }

    /// What `FakeLiveStream::finalize` answers.
    #[derive(Clone)]
    enum FinalizeOutcome {
        Text(String),
        Empty,
        Fail,
    }

    /// A finalize gate: `FakeLiveStream::finalize` blocks until `cancel()` opens it.
    type FinalizeGate = Arc<(Mutex<bool>, std::sync::Condvar)>;

    struct FakeLiveStream {
        outcome: Mutex<FinalizeOutcome>,
        /// When set, `partial()` returns this committed prefix (and a fixed
        /// tentative tail) instead of deriving text from fed samples.
        partial_committed: Mutex<Option<String>>,
        fed_samples: AtomicUsize,
        /// Set when `feed` is called after `cancel` (the contract says it must
        /// be a no-op; the fake records the violation instead of feeding).
        fed_after_cancel: AtomicBool,
        cancelled: AtomicBool,
        finalize_calls: AtomicUsize,
        /// Optional gate: `finalize` blocks until `cancel()` opens it — models
        /// a provider session hung on the tail while Escape arrives.
        gate: Mutex<Option<FinalizeGate>>,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }
    impl FakeLiveStream {
        fn set_committed(&self, committed: &str) {
            *self.partial_committed.lock().unwrap() = Some(committed.to_string());
        }
        fn new(outcome: FinalizeOutcome) -> Self {
            FakeLiveStream {
                outcome: Mutex::new(outcome),
                partial_committed: Mutex::new(None),
                fed_samples: AtomicUsize::new(0),
                fed_after_cancel: AtomicBool::new(false),
                cancelled: AtomicBool::new(false),
                finalize_calls: AtomicUsize::new(0),
                gate: Mutex::new(None),
                entered: Mutex::new(None),
            }
        }
    }
    impl LiveStream for FakeLiveStream {
        fn feed(&self, samples: &[i16]) {
            if self.cancelled.load(Ordering::SeqCst) {
                self.fed_after_cancel.store(true, Ordering::SeqCst);
                return;
            }
            self.fed_samples.fetch_add(samples.len(), Ordering::SeqCst);
        }
        fn partial(&self) -> Partial {
            if let Some(committed) = self.partial_committed.lock().unwrap().clone() {
                return Partial {
                    committed,
                    tentative: "tentative".into(),
                };
            }
            let n = self.fed_samples.load(Ordering::SeqCst);
            if n == 0 {
                Partial::default()
            } else {
                Partial {
                    committed: format!("committed {n}"),
                    tentative: "tentative".into(),
                }
            }
        }
        fn finalize(&self) -> Result<Transcript, PortError> {
            self.finalize_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let gate = self.gate.lock().unwrap().clone();
            if let Some(gate) = &gate {
                let (lock, cv) = &**gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
            }
            if self.cancelled.load(Ordering::SeqCst) {
                return Err(PortError::Other("stream cancelled".into()));
            }
            match self.outcome.lock().unwrap().clone() {
                FinalizeOutcome::Text(t) => Ok(partial_transcript(
                    t,
                    Some("pt".into()),
                    "fake",
                    "fake-live",
                )),
                FinalizeOutcome::Empty => {
                    Ok(partial_transcript(String::new(), None, "fake", "fake-live"))
                }
                FinalizeOutcome::Fail => Err(PortError::Other("stream failed".into())),
            }
        }
        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().clone();
            if let Some(gate) = &gate {
                let (lock, cv) = &**gate;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
        }
    }

    struct FakeTranscriber {
        text: String,
        fail: AtomicBool,
        live: bool,
        batch_calls: AtomicUsize,
        start_stream_calls: AtomicUsize,
        outcome: Mutex<FinalizeOutcome>,
        last_stream: Mutex<Option<Arc<FakeLiveStream>>>,
        start_fails: AtomicBool,
    }
    impl FakeTranscriber {
        fn new(text: &str, fail: bool, live: bool) -> Self {
            FakeTranscriber {
                text: text.into(),
                fail: AtomicBool::new(fail),
                live,
                batch_calls: AtomicUsize::new(0),
                start_stream_calls: AtomicUsize::new(0),
                outcome: Mutex::new(FinalizeOutcome::Text(text.into())),
                last_stream: Mutex::new(None),
                start_fails: AtomicBool::new(false),
            }
        }
        fn set_start_fails(&self) {
            self.start_fails.store(true, Ordering::SeqCst);
        }
        fn set_outcome(&self, outcome: FinalizeOutcome) {
            *self.outcome.lock().unwrap() = outcome;
        }
        fn last_stream(&self) -> Arc<FakeLiveStream> {
            self.last_stream
                .lock()
                .unwrap()
                .clone()
                .expect("start_stream was not called")
        }
    }
    impl Transcriber for FakeTranscriber {
        fn transcribe(
            &self,
            _clip: &AudioClip,
            _options: &TranscriptionOptions,
        ) -> Result<Transcript, PortError> {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err(PortError::ProviderRejected {
                    status: 401,
                    message: "bad key".into(),
                });
            }
            Ok(partial_transcript(
                self.text.clone(),
                Some("pt".into()),
                "fake",
                "fake-1",
            ))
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
            self.start_stream_calls.fetch_add(1, Ordering::SeqCst);
            if !self.live {
                return Err(PortError::LiveUnsupported);
            }
            if self.start_fails.load(Ordering::SeqCst) {
                return Err(PortError::Other("worker failed to start".into()));
            }
            let stream = Arc::new(FakeLiveStream::new(self.outcome.lock().unwrap().clone()));
            *self.last_stream.lock().unwrap() = Some(stream.clone());
            Ok(stream)
        }
    }

    /// Transcriber that blocks inside `transcribe` until the test releases it —
    /// simulates the hung network call, to exercise cancellation in the middle
    /// of the transcription. Signals its entry through one channel and waits on
    /// another.
    struct GatedTranscriber {
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        text: String,
    }
    impl Transcriber for GatedTranscriber {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                live: false,
                sends_audio_externally: false,
                requires_credential: false,
            }
        }
        fn transcribe(
            &self,
            _clip: &AudioClip,
            _options: &TranscriptionOptions,
        ) -> Result<Transcript, PortError> {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = self.release.lock().unwrap().recv();
            Ok(partial_transcript(
                self.text.clone(),
                Some("pt".into()),
                "fake",
                "fake-1",
            ))
        }
    }

    #[derive(Default)]
    struct FakeSink {
        delivered: Mutex<Vec<String>>,
        progressive: AtomicBool,
        streams: Mutex<Vec<Arc<FakeTextStream>>>,
    }
    impl FakeSink {
        fn enable_progressive(&self) {
            self.progressive.store(true, Ordering::SeqCst);
        }
        fn last_stream(&self) -> Arc<FakeTextStream> {
            self.streams
                .lock()
                .unwrap()
                .last()
                .cloned()
                .expect("start_stream was not called on the sink")
        }
    }
    impl TextSink for FakeSink {
        fn deliver(&self, text: &str) -> Result<(), PortError> {
            self.delivered.lock().unwrap().push(text.to_string());
            Ok(())
        }
        fn start_stream(&self) -> Result<Arc<dyn TextStream>, PortError> {
            if !self.progressive.load(Ordering::SeqCst) {
                return Err(PortError::ProgressiveUnsupported);
            }
            let stream = Arc::new(FakeTextStream::default());
            self.streams.lock().unwrap().push(stream.clone());
            Ok(stream)
        }
    }

    #[derive(Default)]
    struct FakeTextStream {
        committed: Mutex<Vec<String>>,
        typed: Mutex<String>,
        finished: AtomicBool,
        aborted: AtomicBool,
        fail_commits: AtomicBool,
        commits_after_close: AtomicUsize,
    }
    impl FakeTextStream {
        fn set_fail_commits(&self) {
            self.fail_commits.store(true, Ordering::SeqCst);
        }
        fn typed(&self) -> String {
            self.typed.lock().unwrap().clone()
        }
        fn committed(&self) -> Vec<String> {
            self.committed.lock().unwrap().clone()
        }
    }
    impl TextStream for FakeTextStream {
        fn commit(&self, delta: &str) -> Result<(), PortError> {
            if self.finished.load(Ordering::SeqCst) || self.aborted.load(Ordering::SeqCst) {
                self.commits_after_close.fetch_add(1, Ordering::SeqCst);
                return Ok(());
            }
            if self.fail_commits.load(Ordering::SeqCst) {
                return Err(PortError::DeliveryFailed(
                    "focused window changed; progressive typing stopped".into(),
                ));
            }
            self.committed.lock().unwrap().push(delta.to_string());
            self.typed.lock().unwrap().push_str(delta);
            Ok(())
        }
        fn finish(&self) {
            self.finished.store(true, Ordering::SeqCst);
        }
        fn abort(&self) {
            self.aborted.store(true, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct FakeHistory {
        saved: Mutex<Vec<HistoryEntry>>,
    }
    impl HistoryStore for FakeHistory {
        fn save(&self, entry: &HistoryEntry) -> Result<(), PortError> {
            self.saved.lock().unwrap().push(entry.clone());
            Ok(())
        }
        fn recent(&self, _limit: usize) -> Result<Vec<HistoryEntry>, PortError> {
            Ok(self.saved.lock().unwrap().clone())
        }
        fn resolve(&self, created_at_ms: u64, transcript: &Transcript) -> Result<(), PortError> {
            let mut saved = self.saved.lock().unwrap();
            let entry = saved
                .iter_mut()
                .find(|e| e.created_at_ms == created_at_ms)
                .ok_or_else(|| PortError::Storage("entry not found".into()))?;
            *entry = HistoryEntry::done(transcript);
            Ok(())
        }
    }

    /// Keeps clips in memory, indexed by a sequential key.
    #[derive(Default)]
    struct FakeRecordings {
        clips: Mutex<Vec<(String, AudioClip)>>,
        next: AtomicU64,
    }
    impl RecordingStore for FakeRecordings {
        fn save(&self, clip: &AudioClip) -> Result<String, PortError> {
            let key = format!("rec-{}", self.next.fetch_add(1, Ordering::SeqCst));
            self.clips.lock().unwrap().push((key.clone(), clip.clone()));
            Ok(key)
        }
        fn load(&self, key: &str) -> Result<AudioClip, PortError> {
            self.clips
                .lock()
                .unwrap()
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, c)| c.clone())
                .ok_or_else(|| PortError::Storage("recording not found".into()))
        }
        fn delete(&self, key: &str) {
            self.clips.lock().unwrap().retain(|(k, _)| k != key);
        }
    }

    #[derive(Default)]
    struct FakeFeedback {
        events: Mutex<Vec<String>>,
    }
    impl Feedback for FakeFeedback {
        fn recording_started(&self) {
            self.events.lock().unwrap().push("recording".into());
        }
        fn audio_level(&self, _level: f32) {}
        fn transcribing(&self) {
            self.events.lock().unwrap().push("transcribing".into());
        }
        fn finished(&self, _t: &Transcript) {
            self.events.lock().unwrap().push("finished".into());
        }
        fn failed(&self, msg: &str) {
            self.events.lock().unwrap().push(format!("failed: {msg}"));
        }
        fn cancelled(&self) {
            self.events.lock().unwrap().push("cancelled".into());
        }
    }

    struct FakeClock(AtomicU64);
    impl Clock for FakeClock {
        fn now_ms(&self) -> u64 {
            // Advances 100ms on each query, so latency_ms is observable.
            self.0.fetch_add(100, Ordering::SeqCst)
        }
    }

    /// Captures the reported metrics, so the tests can inspect stages and
    /// outcome. `sample_rss` stays `None` (the core does not depend on the OS).
    #[derive(Default)]
    struct FakeTelemetry {
        records: Mutex<Vec<SessionMetrics>>,
    }
    impl Telemetry for FakeTelemetry {
        fn record(&self, metrics: &SessionMetrics) {
            self.records.lock().unwrap().push(metrics.clone());
        }
    }

    struct Harness {
        svc: Arc<DictationService>,
        audio: Arc<FakeAudio>,
        transcriber: Arc<FakeTranscriber>,
        sink: Arc<FakeSink>,
        history: Arc<FakeHistory>,
        recordings: Arc<FakeRecordings>,
        feedback: Arc<FakeFeedback>,
        telemetry: Arc<FakeTelemetry>,
    }

    fn service(text: &str, fail: bool) -> Harness {
        service_with_vad(text, fail, VadMode::Passthrough)
    }

    fn service_with_vad(text: &str, fail: bool, vad: VadMode) -> Harness {
        service_with(text, fail, vad, false)
    }

    fn service_with(text: &str, fail: bool, vad: VadMode, live: bool) -> Harness {
        let transcriber = Arc::new(FakeTranscriber::new(text, fail, live));
        let sink = Arc::new(FakeSink::default());
        let history = Arc::new(FakeHistory::default());
        let recordings = Arc::new(FakeRecordings::default());
        let feedback = Arc::new(FakeFeedback::default());
        let telemetry = Arc::new(FakeTelemetry::default());
        let audio = Arc::new(FakeAudio::new());
        let svc = Arc::new(DictationService::new(
            audio.clone(),
            Arc::new(FakeVad { mode: vad }),
            transcriber.clone(),
            sink.clone(),
            history.clone(),
            recordings.clone(),
            feedback.clone(),
            Arc::new(FakeClock(AtomicU64::new(1_000))),
            telemetry.clone(),
        ));
        Harness {
            svc,
            audio,
            transcriber,
            sink,
            history,
            recordings,
            feedback,
            telemetry,
        }
    }

    #[test]
    fn overlay_enters_processing_before_vad() {
        // Regression: feedback.transcribing() must be emitted at the moment of
        // the stop, BEFORE audio.stop()/vad.gate_and_trim(). On long audio the
        // VAD takes real wall-clock time; if the "transcribing" came afterwards
        // (as in the bug), the bubble would be stuck on the recording waveform,
        // frozen during that interval, with no sign that something is happening.
        let feedback = Arc::new(FakeFeedback::default());
        let transcribing_before_vad = Arc::new(AtomicBool::new(false));
        let svc = Arc::new(DictationService::new(
            Arc::new(FakeAudio::new()),
            Arc::new(ProbeVad {
                feedback: feedback.clone(),
                transcribing_before_vad: transcribing_before_vad.clone(),
            }),
            Arc::new(FakeTranscriber::new("hi", false, false)),
            Arc::new(FakeSink::default()),
            Arc::new(FakeHistory::default()),
            Arc::new(FakeRecordings::default()),
            feedback.clone(),
            Arc::new(FakeClock(AtomicU64::new(1_000))),
            Arc::new(FakeTelemetry::default()),
        ));
        let opts = TranscriptionOptions::default();

        svc.toggle(&opts).unwrap(); // starts recording
        svc.toggle(&opts).unwrap(); // finishes → triggers the processing

        assert!(
            transcribing_before_vad.load(Ordering::SeqCst),
            "feedback.transcribing() should precede the VAD's gate_and_trim",
        );
    }

    #[test]
    fn full_flow_delivers_text_and_saves_history() {
        let h = service("hello world", false);
        let opts = TranscriptionOptions::default();

        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Started);
        assert_eq!(h.svc.state(), SessionState::Recording);

        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Finished);
        assert_eq!(h.svc.state(), SessionState::Idle);

        assert_eq!(h.sink.delivered.lock().unwrap().as_slice(), ["hello world"]);
        let saved = h.history.saved.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].status, EntryStatus::Done);
        assert_eq!(saved[0].latency_ms, 100);
        assert_eq!(saved[0].audio_duration_ms, 1500);
        // Success leaves no audio behind.
        assert!(h.recordings.clips.lock().unwrap().is_empty());
        assert_eq!(
            h.feedback.events.lock().unwrap().as_slice(),
            ["recording", "transcribing", "finished"]
        );
    }

    #[test]
    fn vad_that_shortens_clip_records_both_durations() {
        // FakeAudio records 1500 ms; the VAD (Halved) sends only 750 ms. The
        // history must be honest: it keeps the sent duration AND the dictated
        // duration.
        let h = service_with_vad("compressed", false, VadMode::Halved);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        h.svc.toggle(&opts).unwrap();

        let saved = h.history.saved.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].audio_duration_ms, 750);
        assert_eq!(saved[0].recorded_duration_ms, Some(1500));
    }

    #[test]
    fn provider_failure_also_records_original_duration() {
        let h = service_with_vad("", true, VadMode::Halved);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        assert!(h.svc.toggle(&opts).is_err());

        let saved = h.history.saved.lock().unwrap();
        assert_eq!(saved[0].audio_duration_ms, 750);
        assert_eq!(saved[0].recorded_duration_ms, Some(1500));
    }

    #[test]
    fn vad_no_speech_discards_without_error_or_side_effects() {
        let h = service_with_vad("never", false, VadMode::NoSpeech);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        // A discard is not a session error: the toggle ends cleanly.
        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Finished);
        assert_eq!(h.svc.state(), SessionState::Idle);

        assert!(h.sink.delivered.lock().unwrap().is_empty());
        assert!(h.history.saved.lock().unwrap().is_empty());
        assert!(h.recordings.clips.lock().unwrap().is_empty());
        let events = h.feedback.events.lock().unwrap();
        assert!(events.iter().any(|e| e.contains("failed: no speech")));
    }

    #[test]
    fn vad_with_short_speech_discards_as_silence() {
        // 200 ms of speech < MIN_SPEECH_MS: same outcome as NoSpeech.
        let h = service_with_vad("never", false, VadMode::ShortSpeech(200));
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Finished);

        assert!(h.sink.delivered.lock().unwrap().is_empty());
        assert!(h.history.saved.lock().unwrap().is_empty());
        assert!(h.recordings.clips.lock().unwrap().is_empty());
        let events = h.feedback.events.lock().unwrap();
        assert!(events.iter().any(|e| e.contains("failed: no speech")));
    }

    #[test]
    fn provider_error_preserves_audio_and_records_failure() {
        let h = service("", true);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        assert!(h.svc.toggle(&opts).is_err());

        assert_eq!(h.svc.state(), SessionState::Idle);
        assert!(h.sink.delivered.lock().unwrap().is_empty());

        // The dictation was NOT lost: the failed entry points to the saved audio.
        let saved = h.history.saved.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].status, EntryStatus::Failed);
        assert_eq!(saved[0].audio_duration_ms, 1500);
        assert!(saved[0].error.as_deref().unwrap().contains("401"));
        let audio_path = saved[0].audio_path.clone().unwrap();
        assert!(h.recordings.load(&audio_path).is_ok());

        let events = h.feedback.events.lock().unwrap();
        assert!(events.last().unwrap().starts_with("failed:"));
    }

    #[test]
    fn retry_resolves_entry_and_deletes_audio() {
        let h = service("second chance", true);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        assert!(h.svc.toggle(&opts).is_err());
        let entry = h.history.recent(10).unwrap().pop().unwrap();

        // Provider comes back online; the retry uses the preserved audio.
        h.transcriber.fail.store(false, Ordering::SeqCst);
        let transcript = h.svc.retry(&entry, &opts).unwrap();

        assert_eq!(transcript.text, "second chance");
        assert_eq!(transcript.created_at_ms, entry.created_at_ms);
        // The retry does not inject text — the caller decides the destination.
        assert!(h.sink.delivered.lock().unwrap().is_empty());

        let saved = h.history.saved.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].status, EntryStatus::Done);
        assert_eq!(saved[0].text, "second chance");
        assert!(h.recordings.clips.lock().unwrap().is_empty());
    }

    #[test]
    fn failed_retry_keeps_entry_and_audio() {
        let h = service("", true);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        assert!(h.svc.toggle(&opts).is_err());
        let entry = h.history.recent(10).unwrap().pop().unwrap();

        assert!(h.svc.retry(&entry, &opts).is_err());

        let saved = h.history.saved.lock().unwrap();
        assert_eq!(saved[0].status, EntryStatus::Failed);
        assert_eq!(h.recordings.clips.lock().unwrap().len(), 1);
    }

    #[test]
    fn cancel_discards_the_recording() {
        let h = service("never", false);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        h.svc.cancel();

        assert_eq!(h.svc.state(), SessionState::Idle);
        assert!(h.sink.delivered.lock().unwrap().is_empty());
        assert_eq!(
            h.feedback.events.lock().unwrap().last().unwrap(),
            "cancelled"
        );
    }

    #[test]
    fn cancel_while_idle_is_noop() {
        let h = service("x", false);
        h.svc.cancel();
        assert!(h.feedback.events.lock().unwrap().is_empty());
    }

    #[test]
    fn cancel_during_transcription_returns_to_idle_and_discards_result() {
        // Simulates the hung-provider bug: the stop enters Transcribing and
        // blocks on the network; Escape (cancel) must take the session out of
        // Transcribing IMMEDIATELY, and the orphaned transcription, when it
        // returns, must not deliver anything.
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let transcriber = Arc::new(GatedTranscriber {
            entered: Mutex::new(Some(enter_tx)),
            release: Mutex::new(release_rx),
            text: "should not be delivered".into(),
        });
        let sink = Arc::new(FakeSink::default());
        let history = Arc::new(FakeHistory::default());
        let recordings = Arc::new(FakeRecordings::default());
        let feedback = Arc::new(FakeFeedback::default());
        let telemetry = Arc::new(FakeTelemetry::default());
        let svc = Arc::new(DictationService::new(
            Arc::new(FakeAudio::new()),
            Arc::new(FakeVad {
                mode: VadMode::Passthrough,
            }),
            transcriber,
            sink.clone(),
            history.clone(),
            recordings.clone(),
            feedback.clone(),
            Arc::new(FakeClock(AtomicU64::new(1_000))),
            telemetry.clone(),
        ));
        let opts = TranscriptionOptions::default();

        svc.toggle(&opts).unwrap(); // starts recording

        // The stop runs on a thread and blocks inside transcribe.
        let svc_stop = svc.clone();
        let opts_stop = opts.clone();
        let stop = std::thread::spawn(move || svc_stop.toggle(&opts_stop).unwrap());

        // Wait for the transcription to start and cancel midway.
        enter_rx.recv().unwrap();
        assert_eq!(svc.state(), SessionState::Transcribing);
        svc.cancel();
        assert_eq!(
            svc.state(),
            SessionState::Idle,
            "cancel must return to Idle immediately"
        );

        // Release the hung transcription; it must DISCARD the result.
        release_tx.send(()).unwrap();
        stop.join().unwrap();

        assert!(
            sink.delivered.lock().unwrap().is_empty(),
            "nothing may be delivered after the cancellation",
        );
        assert!(
            history
                .saved
                .lock()
                .unwrap()
                .iter()
                .all(|e| e.status != EntryStatus::Done),
            "no 'done' entry after the cancellation",
        );
        assert!(
            recordings.clips.lock().unwrap().is_empty(),
            "the preserved audio must be cleaned up on discard",
        );
        let events = feedback.events.lock().unwrap();
        assert!(
            events.iter().any(|e| e == "cancelled"),
            "must emit cancelled"
        );
        assert!(
            !events.iter().any(|e| e == "finished"),
            "must not emit finished after the cancellation",
        );

        // The telemetry records the cancelled session (with the partial stages).
        let records = telemetry.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, SessionOutcome::Cancelled);
    }

    #[test]
    fn telemetry_records_stages_on_delivery() {
        let h = service("hello world", false);
        let opts = TranscriptionOptions::default();
        h.svc.toggle(&opts).unwrap();
        h.svc.toggle(&opts).unwrap();

        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        let m = &records[0];
        assert_eq!(m.outcome, SessionOutcome::Delivered);
        assert_eq!(m.provider_id, "fake");
        // The happy path goes through all five stages, in order.
        let stages: Vec<Stage> = m.stages.iter().map(|s| s.stage).collect();
        assert_eq!(
            stages,
            vec![
                Stage::CaptureStop,
                Stage::Vad,
                Stage::PersistAudio,
                Stage::Transcribe,
                Stage::Deliver,
            ]
        );
        // Each stage measured by the FakeClock takes exactly 100 ms.
        assert!(m.stages.iter().all(|s| s.duration_ms == 100));
        assert_eq!(m.total_ms, 500);
        assert_eq!(m.recorded_duration_ms, 1500);
        assert_eq!(m.sent_audio_duration_ms, 1500);
    }

    #[test]
    fn telemetry_records_vad_discard() {
        let h = service_with_vad("never", false, VadMode::NoSpeech);
        let opts = TranscriptionOptions::default();
        h.svc.toggle(&opts).unwrap();
        h.svc.toggle(&opts).unwrap();

        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, SessionOutcome::DiscardedNoSpeech);
        assert_eq!(records[0].sent_audio_duration_ms, 0);
        // A discard never gets to transcribe or deliver.
        assert!(records[0]
            .stages
            .iter()
            .all(|s| s.stage != Stage::Transcribe));
    }

    #[test]
    fn telemetry_records_provider_failure() {
        let h = service("", true);
        let opts = TranscriptionOptions::default();
        h.svc.toggle(&opts).unwrap();
        assert!(h.svc.toggle(&opts).is_err());

        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, SessionOutcome::Failed);
        // The transcription was attempted (stage present), but there was no delivery.
        assert!(records[0]
            .stages
            .iter()
            .any(|s| s.stage == Stage::Transcribe));
        assert!(records[0].stages.iter().all(|s| s.stage != Stage::Deliver));
    }

    /// Polls until `pred` holds or the deadline passes (feeder runs on its own thread).
    fn wait_until(deadline_ms: u64, pred: impl Fn() -> bool) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(deadline_ms) {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        pred()
    }

    // ---- Live contract (issue #22) ----

    /// Live provider: the capture taps into the stream while recording, the
    /// partial is available during the session, and the stop only pays the
    /// tail (`LiveTail`) — no batch call, no `Transcribe` stage.
    #[test]
    fn live_stream_feeds_while_recording_and_finalizes_at_stop() {
        let h = service_with("live text", false, VadMode::Passthrough, true);
        let opts = TranscriptionOptions::default();

        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Started);
        let stream = h.transcriber.last_stream();

        // Capture callback pushes canonical PCM; the feeder hands it to the stream.
        h.audio.push_tap(&[5i16; 160]);
        assert!(
            wait_until(2000, || stream.fed_samples.load(Ordering::SeqCst) >= 160),
            "the live stream must receive the captured blocks while recording"
        );
        let partial = h.svc.live_partial().expect("live partial while recording");
        assert_eq!(partial.committed, "committed 160");
        assert_eq!(partial.tentative, "tentative");

        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Finished);
        assert_eq!(h.svc.state(), SessionState::Idle);

        assert_eq!(h.sink.delivered.lock().unwrap().as_slice(), ["live text"]);
        assert_eq!(h.transcriber.batch_calls.load(Ordering::SeqCst), 0);
        assert_eq!(stream.finalize_calls.load(Ordering::SeqCst), 1);
        assert!(h.svc.live_partial().is_none(), "stream released at the end");

        let saved = h.history.saved.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].text, "live text");
        // History latency = the tail only (one FakeClock tick), not the batch call.
        assert_eq!(saved[0].latency_ms, 100);
        assert_eq!(saved[0].audio_duration_ms, 1500);
        assert!(saved[0].live, "history records the live transport");

        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert!(records[0].live, "telemetry records the live transport");
        let stages: Vec<Stage> = records[0].stages.iter().map(|s| s.stage).collect();
        assert_eq!(
            stages,
            vec![
                Stage::CaptureStop,
                Stage::Vad,
                Stage::PersistAudio,
                Stage::LiveTail,
                Stage::Deliver,
            ]
        );
        assert!(records[0].stages.iter().all(|s| s.duration_ms == 100));
        assert_eq!(records[0].outcome, SessionOutcome::Delivered);
    }

    /// `finalize` with no audio fed is not fatal: the stop right after the
    /// start still goes through the live path and delivers.
    #[test]
    fn live_stream_with_no_audio_finalizes_without_fatal() {
        let h = service_with("instant", false, VadMode::Passthrough, true);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Finished);

        let stream = h.transcriber.last_stream();
        assert_eq!(stream.finalize_calls.load(Ordering::SeqCst), 1);
        assert_eq!(h.transcriber.batch_calls.load(Ordering::SeqCst), 0);
        assert_eq!(h.sink.delivered.lock().unwrap().as_slice(), ["instant"]);
    }

    /// A stream that yields empty text or errors falls back to the batch path
    /// EXACTLY once — the batch is the floor, not an alternative reachable
    /// only by configuration.
    #[test]
    fn stream_empty_or_failure_falls_back_to_batch_once() {
        for outcome in [FinalizeOutcome::Empty, FinalizeOutcome::Fail] {
            let h = service_with("batch text", false, VadMode::Passthrough, true);
            h.transcriber.set_outcome(outcome);
            let opts = TranscriptionOptions::default();

            h.svc.toggle(&opts).unwrap();
            assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Finished);

            let stream = h.transcriber.last_stream();
            assert_eq!(stream.finalize_calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                h.transcriber.batch_calls.load(Ordering::SeqCst),
                1,
                "batch fallback must run exactly once"
            );
            assert_eq!(h.sink.delivered.lock().unwrap().as_slice(), ["batch text"]);

            let records = h.telemetry.records.lock().unwrap();
            let stages: Vec<Stage> = records[0].stages.iter().map(|s| s.stage).collect();
            assert_eq!(
                stages,
                vec![
                    Stage::CaptureStop,
                    Stage::Vad,
                    Stage::PersistAudio,
                    Stage::LiveTail,
                    Stage::Transcribe,
                    Stage::Deliver,
                ]
            );
            // Latency = tail tick + batch tick.
            let saved = h.history.saved.lock().unwrap();
            assert_eq!(saved[0].latency_ms, 200);
        }
    }

    /// Batch-only provider (`capabilities().live == false`): `start_stream` is
    /// never called and the flow is exactly the batch one.
    #[test]
    fn batch_only_provider_never_opens_a_stream() {
        let h = service_with("batch text", false, VadMode::Passthrough, false);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        assert!(h.svc.live_partial().is_none());
        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Finished);

        assert_eq!(h.transcriber.start_stream_calls.load(Ordering::SeqCst), 0);
        assert_eq!(h.transcriber.batch_calls.load(Ordering::SeqCst), 1);
        let records = h.telemetry.records.lock().unwrap();
        let stages: Vec<Stage> = records[0].stages.iter().map(|s| s.stage).collect();
        assert_eq!(
            stages,
            vec![
                Stage::CaptureStop,
                Stage::Vad,
                Stage::PersistAudio,
                Stage::Transcribe,
                Stage::Deliver,
            ]
        );
    }

    /// `start_stream` is guaranteed typed-unsupported on a non-live adapter.
    #[test]
    fn non_live_adapter_start_stream_is_typed_unsupported() {
        let transcriber = FakeTranscriber::new("x", false, false);
        let err = transcriber
            .start_stream(&TranscriptionOptions::default())
            .err()
            .expect("must be Err");
        assert!(matches!(err, PortError::LiveUnsupported));
    }

    /// Escape during recording must end the live provider session (not just
    /// drop local state) and the stream must not receive more audio afterward.
    #[test]
    fn cancel_while_recording_cancels_live_stream_and_stops_feeding() {
        let h = service_with("never", false, VadMode::Passthrough, true);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let stream = h.transcriber.last_stream();
        h.svc.cancel();

        assert_eq!(h.svc.state(), SessionState::Idle);
        assert!(
            stream.cancelled.load(Ordering::SeqCst),
            "provider session ended"
        );
        assert!(h.audio.aborted.load(Ordering::SeqCst));
        assert!(h.svc.live_partial().is_none());
        assert_eq!(
            h.feedback.events.lock().unwrap().last().unwrap(),
            "cancelled"
        );

        // Audio arriving through the stale tap after the cancel never reaches
        // the stream (the contract: feed after cancel is a no-op).
        let before = stream.fed_samples.load(Ordering::SeqCst);
        h.audio.push_tap(&[1i16; 32]);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(stream.fed_samples.load(Ordering::SeqCst), before);
        assert!(h.sink.delivered.lock().unwrap().is_empty());
    }

    /// Escape while the live tail is being finalized: the provider session is
    /// cancelled through the stream (unblocking a hung finalize), the session
    /// returns to Idle immediately and the late tail is discarded.
    #[test]
    fn cancel_during_live_finalize_cancels_stream_and_discards_tail() {
        let h = service_with("never", false, VadMode::Passthrough, true);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let stream = h.transcriber.last_stream();
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let gate: FinalizeGate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        *stream.gate.lock().unwrap() = Some(gate);
        *stream.entered.lock().unwrap() = Some(enter_tx);

        let svc = h.svc.clone();
        let opts_stop = opts.clone();
        let stop = std::thread::spawn(move || svc.toggle(&opts_stop).unwrap());

        enter_rx.recv().unwrap();
        assert_eq!(h.svc.state(), SessionState::Transcribing);
        h.svc.cancel();
        assert_eq!(
            h.svc.state(),
            SessionState::Idle,
            "cancel must return to Idle immediately"
        );
        assert!(
            stream.cancelled.load(Ordering::SeqCst),
            "provider session ended"
        );

        stop.join().unwrap();
        assert!(h.sink.delivered.lock().unwrap().is_empty());
        assert_eq!(stream.finalize_calls.load(Ordering::SeqCst), 1);

        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, SessionOutcome::Cancelled);
        let events = h.feedback.events.lock().unwrap();
        assert!(events.iter().any(|e| e == "cancelled"));
        assert!(!events.iter().any(|e| e == "finished"));
    }

    /// Opening the live session is best-effort and happens AFTER capture is
    /// already running: a failed open leaves the capture tap installed, the
    /// recording continues and the stop transcribes in batch.
    #[test]
    fn live_open_failure_keeps_capture_running_and_uses_batch() {
        let h = service_with("batch text", false, VadMode::Passthrough, true);
        h.transcriber.set_start_fails();
        let opts = TranscriptionOptions::default();

        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Started);
        assert_eq!(h.svc.state(), SessionState::Recording);
        assert!(h.svc.live_partial().is_none());
        assert!(
            h.audio.tap.lock().unwrap().is_some(),
            "capture must have started with the tap before the live open was attempted"
        );
        assert_eq!(h.transcriber.start_stream_calls.load(Ordering::SeqCst), 1);

        assert_eq!(h.svc.toggle(&opts).unwrap(), ToggleOutcome::Finished);
        assert_eq!(h.transcriber.batch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(h.sink.delivered.lock().unwrap().as_slice(), ["batch text"]);
        let records = h.telemetry.records.lock().unwrap();
        let stages: Vec<Stage> = records[0].stages.iter().map(|s| s.stage).collect();
        assert_eq!(
            stages,
            vec![
                Stage::CaptureStop,
                Stage::Vad,
                Stage::PersistAudio,
                Stage::Transcribe,
                Stage::Deliver,
            ]
        );
    }

    /// Escape while the live tail is failing (not just slow): the epoch check
    /// in the live branch prevents a wasted batch fallback for a discarded
    /// result.
    #[test]
    fn cancel_during_live_finalize_failure_skips_batch_fallback() {
        let h = service_with("never", false, VadMode::Passthrough, true);
        h.transcriber.set_outcome(FinalizeOutcome::Fail);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let stream = h.transcriber.last_stream();
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        *stream.gate.lock().unwrap() = Some(gate);
        *stream.entered.lock().unwrap() = Some(enter_tx);

        let svc = h.svc.clone();
        let opts_stop = opts.clone();
        let stop = std::thread::spawn(move || svc.toggle(&opts_stop).unwrap());
        enter_rx.recv().unwrap();
        h.svc.cancel();
        stop.join().unwrap();

        assert_eq!(
            h.transcriber.batch_calls.load(Ordering::SeqCst),
            0,
            "a cancelled session must not pay the batch fallback"
        );
        assert!(h.sink.delivered.lock().unwrap().is_empty());
        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, SessionOutcome::Cancelled);
        let stages: Vec<Stage> = records[0].stages.iter().map(|s| s.stage).collect();
        assert!(stages.contains(&Stage::LiveTail));
        assert!(!stages.contains(&Stage::Transcribe));
    }

    // ---- Progressive typing contract (issue #25) ----

    /// Committed growth is typed while the user speaks (tentative never is);
    /// the stop types only the remaining committed suffix and finishes, with no
    /// second `deliver` call.
    #[test]
    fn progressive_typing_types_committed_while_recording_and_finishes_remainder() {
        let h = service_with("olá mundo", false, VadMode::Passthrough, true);
        h.sink.enable_progressive();
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let live = h.transcriber.last_stream();
        let text_stream = h.sink.last_stream();
        live.set_committed("olá");
        h.audio.push_tap(&[5i16; 160]);
        assert!(
            wait_until(2000, || text_stream.typed() == "olá"),
            "committed prefix must be typed while recording"
        );
        assert!(h.sink.delivered.lock().unwrap().is_empty());
        assert_eq!(text_stream.committed(), vec!["olá"]);

        h.svc.toggle(&opts).unwrap();
        assert_eq!(text_stream.typed(), "olá mundo");
        assert_eq!(text_stream.committed(), vec!["olá", " mundo"]);
        assert!(text_stream.finished.load(Ordering::SeqCst));
        assert!(
            h.sink.delivered.lock().unwrap().is_empty(),
            "a fully typed session must not deliver again"
        );
        let saved = h.history.saved.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].text, "olá mundo");

        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        let m = &records[0];
        assert_eq!(m.outcome, SessionOutcome::Delivered);
        assert!(m.live);
        assert!(m.first_commit_ms.is_some());
        assert!(m.finish_deliver_ms.is_some());
        let stages: Vec<Stage> = m.stages.iter().map(|s| s.stage).collect();
        assert_eq!(
            stages,
            vec![
                Stage::CaptureStop,
                Stage::Vad,
                Stage::PersistAudio,
                Stage::LiveTail,
                Stage::Deliver,
                Stage::Deliver,
            ],
            "each progressive commit is a Stage::Deliver split"
        );
        assert_eq!(text_stream.commits_after_close.load(Ordering::SeqCst), 0);
    }

    /// A shrinking committed prefix does not backspace or retype: progressive
    /// mode stops and the stop delivers the remaining text once.
    #[test]
    fn progressive_shrinking_prefix_halts_and_falls_back_without_backspace() {
        let h = service_with("olá mundo", false, VadMode::Passthrough, true);
        h.sink.enable_progressive();
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let live = h.transcriber.last_stream();
        let text_stream = h.sink.last_stream();
        live.set_committed("olá");
        h.audio.push_tap(&[5i16; 160]);
        assert!(wait_until(2000, || text_stream.typed() == "olá"));

        live.set_committed("ol");
        h.audio.push_tap(&[5i16; 160]);
        assert!(wait_until(2000, || text_stream
            .aborted
            .load(Ordering::SeqCst)));
        assert_eq!(
            text_stream.typed(),
            "olá",
            "the already-typed text must never be backspaced"
        );

        h.svc.toggle(&opts).unwrap();
        assert_eq!(text_stream.typed(), "olá");
        assert_eq!(
            h.sink.delivered.lock().unwrap().as_slice(),
            [" mundo"],
            "only the untyped remainder is delivered once"
        );
        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records[0].outcome, SessionOutcome::Delivered);
        assert!(records[0].first_commit_ms.is_some());
        assert!(records[0].finish_deliver_ms.is_some());
    }

    /// Focus loss on a commit aborts progressive mode before anything is
    /// typed; the stop falls back to one configured `deliver` of the full text.
    #[test]
    fn progressive_focus_loss_falls_back_to_one_full_delivery() {
        let h = service_with("olá mundo", false, VadMode::Passthrough, true);
        h.sink.enable_progressive();
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let live = h.transcriber.last_stream();
        let text_stream = h.sink.last_stream();
        text_stream.set_fail_commits();
        live.set_committed("olá");
        h.audio.push_tap(&[5i16; 160]);
        assert!(wait_until(2000, || text_stream
            .aborted
            .load(Ordering::SeqCst)));
        assert_eq!(text_stream.typed(), "");

        h.svc.toggle(&opts).unwrap();
        assert_eq!(
            h.sink.delivered.lock().unwrap().as_slice(),
            ["olá mundo"],
            "fallback is one delivery of the full text when nothing was typed"
        );
        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records[0].outcome, SessionOutcome::Delivered);
        assert!(records[0].first_commit_ms.is_none());
        assert!(records[0].finish_deliver_ms.is_some());
    }

    /// Escape stops progressive typing at once; typed text stays, the rest is
    /// never typed or delivered.
    #[test]
    fn cancel_stops_progressive_typing_and_discards_rest() {
        let h = service_with("olá mundo", false, VadMode::Passthrough, true);
        h.sink.enable_progressive();
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let live = h.transcriber.last_stream();
        let text_stream = h.sink.last_stream();
        live.set_committed("olá");
        h.audio.push_tap(&[5i16; 160]);
        assert!(wait_until(2000, || text_stream.typed() == "olá"));

        h.svc.cancel();
        assert!(text_stream.aborted.load(Ordering::SeqCst));
        live.set_committed("olá mundo");
        h.audio.push_tap(&[5i16; 160]);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(text_stream.typed(), "olá");
        assert_eq!(text_stream.committed(), vec!["olá"]);
        assert!(h.sink.delivered.lock().unwrap().is_empty());
        assert_eq!(h.svc.state(), SessionState::Idle);
    }

    /// A live stream that fails its finalize still falls back to batch once,
    /// and progressive typing continues with the batch text remainder.
    #[test]
    fn progressive_continues_with_batch_fallback_text() {
        let h = service_with("batch text", false, VadMode::Passthrough, true);
        h.sink.enable_progressive();
        h.transcriber.set_outcome(FinalizeOutcome::Fail);
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let live = h.transcriber.last_stream();
        let text_stream = h.sink.last_stream();
        live.set_committed("batch ");
        h.audio.push_tap(&[5i16; 160]);
        assert!(wait_until(2000, || text_stream.typed() == "batch "));

        h.svc.toggle(&opts).unwrap();
        assert_eq!(h.transcriber.batch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(text_stream.typed(), "batch text");
        assert_eq!(text_stream.committed(), vec!["batch ", "text"]);
        assert!(h.sink.delivered.lock().unwrap().is_empty());
    }

    /// VAD discard closes the progressive stream and never delivers anything.
    #[test]
    fn progressive_session_discarded_by_vad_aborts_without_delivery() {
        let h = service_with("never", false, VadMode::NoSpeech, true);
        h.sink.enable_progressive();
        let opts = TranscriptionOptions::default();

        h.svc.toggle(&opts).unwrap();
        let text_stream = h.sink.last_stream();
        h.svc.toggle(&opts).unwrap();
        assert!(text_stream.aborted.load(Ordering::SeqCst));
        assert!(h.sink.delivered.lock().unwrap().is_empty());
        assert_eq!(h.svc.state(), SessionState::Idle);
        let records = h.telemetry.records.lock().unwrap();
        assert_eq!(records[0].outcome, SessionOutcome::DiscardedNoSpeech);
        assert!(records[0].first_commit_ms.is_none());
        assert!(records[0].finish_deliver_ms.is_none());
    }
}
