//! [`EmbeddedTranscriber`] — adapter for the `Transcriber` port (**parent** side).
//!
//! Inference runs in a **disposable worker subprocess** (see
//! `docs/decisions/0005-disposable-worker-subprocess.md` and
//! `docs/architecture/embedded-engine.md`):
//! the worker is the app's own executable reinvoked with a hidden subcommand,
//! loads the GGUF model and serves sessions over the framed IPC
//! ([`crate::protocol`]). This module does NOT link the engine — it only spawns,
//! talks JSON lines and applies the port contract.
//!
//! **Keep-warm pool.** The worker is kept loaded between sessions for an idle
//! timeout (measured model load 0.4–0.7 s), so a live dictation does not pay the
//! load when the shortcut is pressed. After the timeout the idle worker is
//! terminated and its ~1 GB is released (the disposable-worker budget).
//! `warm()` can start the worker ahead of the first dictation.
//!
//! **Live path.** A streaming model ([`crate::models::ModelInfo::live`]) opens a
//! stream session at the shortcut press and decodes while the user speaks.
//! The engine's own `committed` text is empty for Nemotron 3.5 (its extra space
//! token breaks the shared prefix), so the port computes the committed prefix
//! itself: the longest common prefix of the last [`STABLE_AGREEMENT_N`] full
//! hypotheses, cut at a word boundary, append-only. The batch path stays the
//! floor (the core falls back to `transcribe` when `finalize` errors or is empty).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use wren_core::{
    partial_transcript, AudioClip, Capabilities, LiveStream, Partial, PortError, Transcriber,
    Transcript, TranscriptionOptions,
};

use crate::protocol::{
    encode_pcm, SessionMode, WorkerCommand, WorkerEvent, WorkerResult, FEED_CHUNK_SAMPLES,
    WORKER_SUBCOMMAND,
};

/// `provider_id` recorded in the `Transcript` of embedded transcriptions —
/// distinguishes it from the remote provider id in history/telemetry.
const PROVIDER_ID: &str = "embedded";

/// How long an idle worker is kept loaded before it is terminated (decision
/// 0005's keep-warm window: 30–60 s).
const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a fresh worker may take to load the model before the parent gives up.
const WORKER_READY_TIMEOUT: Duration = Duration::from_secs(120);

/// Batch sessions send 1 s per feed frame (the worker accumulates them; fewer
/// JSON lines than 100 ms chunks and no latency effect at all).
const BATCH_CHUNK_SAMPLES: usize = 16_000;

/// Consecutive agreeing full hypotheses required before a prefix commits.
/// Measured on the golden set: N=3 → 0 violations in 48 stream runs.
const STABLE_AGREEMENT_N: usize = 3;

// ── Parent-side stable-commit policy ────────────────────────────────────────

fn common_prefix<'a>(strings: impl IntoIterator<Item = &'a String>) -> String {
    let chars: Vec<Vec<char>> = strings.into_iter().map(|s| s.chars().collect()).collect();
    let min = chars.iter().map(Vec::len).min().unwrap_or(0);
    let mut k = 0;
    while k < min && chars.iter().all(|c| c[k] == chars[0][k]) {
        k += 1;
    }
    chars[0][..k].iter().collect()
}

/// Turns a sequence of `full` hypotheses into a display-only
/// [`Partial`] (committed prefix + revisable tail).
///
/// Commit rule: longest common prefix of the last [`STABLE_AGREEMENT_N`] full
/// texts, cut back to the last whitespace so a partial word is never committed,
/// and append-only (commitments never shrink or change — if the common prefix
/// moves backwards, the previous commitment is kept).
#[derive(Default)]
struct CommittedTracker {
    /// Raw committed text; complete words keep their trailing whitespace so
    /// the next word appends cleanly.
    committed: String,
    seen_revision: u64,
    last: Partial,
}

impl CommittedTracker {
    /// Updates the commitment from the worker's latest progress snapshot:
    /// `recent` is the last [`STABLE_AGREEMENT_N`] full hypotheses.
    fn observe(&mut self, revision: u64, recent: &VecDeque<String>, full: &str) -> Partial {
        if revision == self.seen_revision {
            return self.last.clone();
        }
        self.seen_revision = revision;
        let full = full.trim();
        if recent.len() == STABLE_AGREEMENT_N {
            let common = common_prefix(recent.iter());
            let mut boundary = 0;
            for (i, ch) in common.char_indices() {
                if ch.is_whitespace() {
                    boundary = i + ch.len_utf8();
                }
            }
            let candidate = &common[..boundary];
            if candidate.len() > self.committed.len() && candidate.starts_with(&self.committed) {
                self.committed = candidate.to_string();
            }
        }
        let tail = full.strip_prefix(self.committed.as_str()).unwrap_or(full);
        self.last = Partial {
            committed: self.committed.trim_end().to_string(),
            tentative: tail.trim().to_string(),
        };
        self.last.clone()
    }
}

// ── Worker process (parent side) ────────────────────────────────────────────

#[derive(Default, Clone)]
struct ProgressState {
    full: String,
    /// Most recent full hypotheses (up to STABLE_AGREEMENT_N) for the
    /// parent-side stable-commit agreement.
    recent: VecDeque<String>,
    revision: u64,
}

#[derive(Default)]
struct WorkerState {
    ready: Option<u64>,
    started: bool,
    result: Option<Result<WorkerResult, String>>,
    /// Failure of the active session (`error` frame after `started`).
    session_error: Option<String>,
    /// Failure of `begin` (or of a worker that has not emitted `ready`).
    begin_error: Option<String>,
    progress: ProgressState,
    dead: Option<String>,
}

struct WorkerShared {
    state: Mutex<WorkerState>,
    cond: Condvar,
}

/// A running worker process and its IPC handles.
struct Worker {
    shared: Arc<WorkerShared>,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Child>,
    stderr: Arc<Mutex<String>>,
    killed: AtomicBool,
}

impl Worker {
    fn spawn(exe: &Path, model_dir: &Path) -> Result<Arc<Worker>, PortError> {
        let mut child = Command::new(exe)
            .arg(WORKER_SUBCOMMAND)
            .arg(model_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                PortError::Other(format!("failed to start the transcription worker: {e}"))
            })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let shared = Arc::new(WorkerShared {
            state: Mutex::new(WorkerState::default()),
            cond: Condvar::new(),
        });
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = stderr {
            let buf = Arc::clone(&stderr_buf);
            let _ = std::thread::Builder::new()
                .name("wren-worker-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                // Keep only the tail so a chatty engine cannot grow memory.
                                let mut buf = buf.lock().unwrap();
                                buf.push_str(line.trim_end());
                                buf.push('\n');
                                const MAX: usize = 8 * 1024;
                                if buf.len() > MAX {
                                    let cut = buf.len() - MAX;
                                    let cut = buf
                                        .char_indices()
                                        .map(|(i, _)| i)
                                        .find(|&i| i >= cut)
                                        .unwrap_or(buf.len());
                                    buf.drain(..cut);
                                }
                            }
                        }
                    }
                });
        }
        if let Some(stdout) = stdout {
            let shared = Arc::clone(&shared);
            let _ = std::thread::Builder::new()
                .name("wren-worker-stdout".into())
                .spawn(move || {
                    let reader = BufReader::new(stdout);
                    for line in reader.lines() {
                        let Ok(line) = line else { break };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let event: WorkerEvent = match serde_json::from_str(trimmed) {
                            Ok(e) => e,
                            // Non-JSON noise on stdout (a stray library print) is ignored:
                            // the protocol frames are the only ones that matter.
                            Err(_) => continue,
                        };
                        let mut state = shared.state.lock().unwrap();
                        match event {
                            WorkerEvent::Ready { load_ms } => {
                                state.ready = Some(load_ms);
                            }
                            WorkerEvent::Started => {
                                state.started = true;
                            }
                            WorkerEvent::Progress { full, .. } => {
                                state.progress.full = full.clone();
                                state.progress.recent.push_back(full.trim().to_string());
                                while state.progress.recent.len() > STABLE_AGREEMENT_N {
                                    state.progress.recent.pop_front();
                                }
                                state.progress.revision += 1;
                            }
                            WorkerEvent::Result(result) => {
                                state.result = Some(Ok(result));
                            }
                            WorkerEvent::Cancelled => {}
                            WorkerEvent::Error { message } => {
                                if state.started {
                                    state.session_error = Some(message);
                                } else {
                                    state.begin_error = Some(message);
                                }
                            }
                        }
                        shared.cond.notify_all();
                    }
                    let mut state = shared.state.lock().unwrap();
                    if state.result.is_none() && state.session_error.is_none() {
                        state.dead =
                            Some("the transcription worker exited unexpectedly".to_string());
                    }
                    shared.cond.notify_all();
                });
        }

        let worker = Arc::new(Worker {
            shared,
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            stderr: stderr_buf,
            killed: AtomicBool::new(false),
        });

        // Wait for the model load (or a startup failure).
        let deadline = Instant::now() + WORKER_READY_TIMEOUT;
        let mut state = worker.shared.state.lock().unwrap();
        loop {
            if state.ready.is_some() {
                drop(state);
                return Ok(worker);
            }
            if let Some(dead) = state.dead.clone() {
                drop(state);
                worker.kill();
                return Err(PortError::Other(worker.describe_failure(&dead)));
            }
            if let Some(err) = state.begin_error.take() {
                drop(state);
                worker.kill();
                return Err(PortError::Other(err));
            }
            let now = Instant::now();
            if now >= deadline {
                drop(state);
                worker.kill();
                return Err(PortError::Other(
                    "timed out waiting for the transcription worker to load the model".to_string(),
                ));
            }
            let (guard, _) = worker
                .shared
                .cond
                .wait_timeout(state, deadline - now)
                .unwrap();
            state = guard;
        }
    }

    fn describe_failure(&self, base: &str) -> String {
        let stderr = self.stderr.lock().unwrap();
        let stderr = stderr.trim();
        if stderr.is_empty() {
            base.to_string()
        } else {
            format!("{base}: {stderr}")
        }
    }

    fn write_command(&self, command: &WorkerCommand) -> Result<(), PortError> {
        let mut line = serde_json::to_string(command)
            .map_err(|e| PortError::Other(format!("failed to serialize a worker command: {e}")))?;
        line.push('\n');
        let mut guard = self.stdin.lock().unwrap();
        let stdin = guard
            .as_mut()
            .ok_or_else(|| PortError::Other("the worker stdin is closed".to_string()))?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|e| PortError::Other(format!("failed to write to the worker: {e}")))
    }

    fn begin(&self, mode: SessionMode, options: &TranscriptionOptions) -> Result<(), PortError> {
        {
            let mut state = self.shared.state.lock().unwrap();
            if state.dead.is_some() {
                let dead = state.dead.clone().unwrap_or_default();
                drop(state);
                return Err(PortError::Other(self.describe_failure(&dead)));
            }
            state.started = false;
            state.begin_error = None;
            state.session_error = None;
            state.result = None;
            state.progress = ProgressState::default();
        }
        self.write_command(&WorkerCommand::Begin {
            mode,
            language: options.language.clone(),
            prompt: options.prompt.clone(),
        })?;
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if state.started {
                return Ok(());
            }
            if let Some(err) = state.begin_error.take() {
                return Err(PortError::Other(err));
            }
            if let Some(dead) = state.dead.clone() {
                drop(state);
                return Err(PortError::Other(self.describe_failure(&dead)));
            }
            state = self.shared.cond.wait(state).unwrap();
        }
    }

    fn feed(&self, samples: &[i16]) -> Result<(), PortError> {
        if samples.is_empty() {
            return Ok(());
        }
        self.write_command(&WorkerCommand::Feed {
            pcm: encode_pcm(samples),
        })
    }

    fn finish(&self) -> Result<WorkerResult, PortError> {
        self.write_command(&WorkerCommand::Finalize).ok();
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if let Some(result) = state.result.take() {
                return result.map_err(PortError::Other);
            }
            if let Some(err) = state.session_error.take() {
                return Err(PortError::Other(err));
            }
            if let Some(dead) = state.dead.clone() {
                drop(state);
                return Err(PortError::Other(self.describe_failure(&dead)));
            }
            state = self.shared.cond.wait(state).unwrap();
        }
    }

    fn progress(&self) -> ProgressState {
        self.shared.state.lock().unwrap().progress.clone()
    }

    fn is_alive(&self) -> bool {
        let state = self.shared.state.lock().unwrap();
        state.dead.is_none()
    }

    /// Terminates the worker right away (Escape semantics: the provider session
    /// must end immediately even if the engine is mid-compute). Idempotent.
    fn kill(&self) {
        if self.killed.swap(true, Ordering::SeqCst) {
            return;
        }
        // Close stdin first (a clean EOF makes an idle worker exit by itself).
        if let Some(mut stdin) = self.stdin.lock().unwrap().take() {
            let _ = stdin.flush();
        }
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // The stdout/stderr reader threads are detached: they end as soon as the
        // pipes close (the child is already dead). Not joining keeps `cancel()`
        // immediate even if a stray descendant still holds the pipe.
        let mut state = self.shared.state.lock().unwrap();
        if state.dead.is_none() {
            state.dead = Some("the transcription worker was terminated".to_string());
        }
        self.shared.cond.notify_all();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.kill();
    }
}

// ── Keep-warm pool ──────────────────────────────────────────────────────────

#[derive(Default)]
struct PoolInner {
    idle: Option<Arc<Worker>>,
    idle_since: Option<Instant>,
    generation: u64,
    warming: bool,
}

/// Keeps at most one idle warm worker; spawning and warming share it.
struct WorkerPool {
    exe: PathBuf,
    model_dir: PathBuf,
    idle_timeout: Duration,
    inner: Mutex<PoolInner>,
    cond: Condvar,
    reaper_started: AtomicBool,
}

impl WorkerPool {
    fn new(exe: PathBuf, model_dir: PathBuf, idle_timeout: Duration) -> Arc<Self> {
        Arc::new(WorkerPool {
            exe,
            model_dir,
            idle_timeout,
            inner: Mutex::new(PoolInner::default()),
            cond: Condvar::new(),
            reaper_started: AtomicBool::new(false),
        })
    }

    /// Takes the warm worker when alive, or spawns (and loads) a fresh one.
    fn take(&self) -> Result<Arc<Worker>, PortError> {
        loop {
            let mut inner = self.inner.lock().unwrap();
            if let Some(worker) = inner.idle.take() {
                inner.idle_since = None;
                inner.generation += 1;
                drop(inner);
                if worker.is_alive() {
                    return Ok(worker);
                }
                worker.kill();
                continue;
            }
            if inner.warming {
                // A prewarm is loading for us; wait for it instead of doubling
                // the model load in memory.
                inner = self.cond.wait(inner).unwrap();
                continue;
            }
            inner.warming = true;
            drop(inner);
            let spawned = Worker::spawn(&self.exe, &self.model_dir);
            let mut inner = self.inner.lock().unwrap();
            inner.warming = false;
            self.cond.notify_all();
            return match spawned {
                Ok(worker) => {
                    // Hand it out directly (not idle).
                    inner.generation += 1;
                    drop(inner);
                    Ok(worker)
                }
                Err(err) => Err(err),
            };
        }
    }

    /// Returns a healthy worker to the warm pool (kills it if the pool already
    /// holds one or it is dead). Starts the idle reaper on first use.
    fn put_back(self: &Arc<Self>, worker: Arc<Worker>) {
        if !worker.is_alive() {
            worker.kill();
            return;
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.idle.is_none() {
                inner.idle = Some(worker);
                inner.idle_since = Some(Instant::now());
                inner.generation += 1;
            } else {
                drop(inner);
                worker.kill();
            }
        }
        self.cond.notify_all();
        self.ensure_reaper();
    }

    /// Starts loading a worker in the background when the pool is empty.
    fn prewarm(self: &Arc<Self>) {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.idle.is_some() || inner.warming {
                return;
            }
            inner.warming = true;
        }
        let pool = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("wren-worker-prewarm".into())
            .spawn(move || {
                let spawned = Worker::spawn(&pool.exe, &pool.model_dir);
                {
                    let mut inner = pool.inner.lock().unwrap();
                    inner.warming = false;
                    if let Ok(worker) = spawned {
                        if inner.idle.is_none() && worker.is_alive() {
                            inner.idle = Some(worker);
                            inner.idle_since = Some(Instant::now());
                            inner.generation += 1;
                        }
                    }
                }
                pool.cond.notify_all();
                pool.ensure_reaper();
            });
    }

    fn ensure_reaper(self: &Arc<Self>) {
        if self.reaper_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let pool = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("wren-worker-idle".into())
            .spawn(move || pool.reap_loop());
    }

    fn reap_loop(&self) {
        let mut inner = self.inner.lock().unwrap();
        loop {
            while inner.idle.is_none() {
                inner = self.cond.wait(inner).unwrap();
            }
            let since = inner.idle_since.unwrap_or_else(Instant::now);
            let deadline = since + self.idle_timeout;
            let now = Instant::now();
            if now >= deadline {
                if let Some(worker) = inner.idle.take() {
                    inner.idle_since = None;
                    inner.generation += 1;
                    drop(inner);
                    worker.kill();
                    inner = self.inner.lock().unwrap();
                }
                continue;
            }
            let generation = inner.generation;
            let (guard, _) = self.cond.wait_timeout(inner, deadline - now).unwrap();
            inner = guard;
            // Woken by a use/return: re-evaluate from the top. If the worker is
            // still the same idle one, `now >= deadline` will fire next round.
            let _ = generation;
        }
    }
}

// ── Adapter ─────────────────────────────────────────────────────────────────

pub struct EmbeddedTranscriber {
    /// Directory of the downloaded model (see [`crate::models::model_dir`]).
    model_dir: PathBuf,
    /// The worker is the app's own executable, reinvoked with the hidden subcommand.
    worker_exe: PathBuf,
    /// Whether the model is a streaming model (see [`crate::models::catalog`]).
    live: bool,
    pool: Arc<WorkerPool>,
}

impl EmbeddedTranscriber {
    pub fn new(model_dir: PathBuf) -> Self {
        let worker_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("wren"));
        let live = crate::models::catalog()
            .into_iter()
            .find(|m| Some(m.id.as_str()) == model_dir.file_name().and_then(|n| n.to_str()))
            .map(|m| m.live)
            .unwrap_or(false);
        Self::with_parts(model_dir, worker_exe, live, WORKER_IDLE_TIMEOUT)
    }

    fn with_parts(
        model_dir: PathBuf,
        worker_exe: PathBuf,
        live: bool,
        idle_timeout: Duration,
    ) -> Self {
        let pool = WorkerPool::new(worker_exe.clone(), model_dir.clone(), idle_timeout);
        EmbeddedTranscriber {
            model_dir,
            worker_exe,
            live,
            pool,
        }
    }

    /// Accessors for diagnostics/tests.
    pub fn model_dir(&self) -> &PathBuf {
        &self.model_dir
    }
    pub fn worker_exe(&self) -> &PathBuf {
        &self.worker_exe
    }

    /// Starts loading the worker in the background so the first dictation (and
    /// the first live stream) does not pay the model load. No-op when a warm
    /// worker already exists or the model directory is not there yet.
    pub fn warm(&self) {
        if self.model_dir.is_dir() {
            self.pool.prewarm();
        }
    }

    /// The `model` recorded in transcripts: the model id (directory name).
    fn model_id(&self) -> String {
        self.model_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.model_dir.to_string_lossy().into_owned())
    }

    fn batch_transcribe(
        &self,
        clip: &AudioClip,
        options: &TranscriptionOptions,
    ) -> Result<Transcript, PortError> {
        let worker = self.pool.take()?;
        let result = (|| -> Result<WorkerResult, PortError> {
            worker.begin(SessionMode::Batch, options)?;
            for chunk in clip.samples.chunks(BATCH_CHUNK_SAMPLES) {
                worker.feed(chunk)?;
            }
            worker.finish()
        })();
        match result {
            Ok(result) => {
                self.pool.put_back(worker);
                Ok(partial_transcript(
                    result.text,
                    result.language,
                    PROVIDER_ID,
                    &self.model_id(),
                ))
            }
            Err(err) => {
                worker.kill();
                Err(err)
            }
        }
    }
}

impl Transcriber for EmbeddedTranscriber {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            live: self.live,
            sends_audio_externally: false,
            requires_credential: false,
        }
    }

    fn transcribe(
        &self,
        clip: &AudioClip,
        options: &TranscriptionOptions,
    ) -> Result<Transcript, PortError> {
        self.batch_transcribe(clip, options)
    }

    fn start_stream(
        &self,
        options: &TranscriptionOptions,
    ) -> Result<Arc<dyn LiveStream>, PortError> {
        if !self.live {
            return Err(PortError::LiveUnsupported);
        }
        let worker = self.pool.take()?;
        if let Err(err) = worker.begin(SessionMode::Stream, options) {
            worker.kill();
            return Err(err);
        }
        Ok(Arc::new(EmbeddedLiveStream {
            worker,
            pool: Arc::clone(&self.pool),
            model: self.model_id(),
            tracker: Mutex::new(CommittedTracker::default()),
            feed_buf: Mutex::new(Vec::new()),
            done: AtomicBool::new(false),
        }))
    }
}

/// Live session over the worker stream session.
struct EmbeddedLiveStream {
    worker: Arc<Worker>,
    pool: Arc<WorkerPool>,
    model: String,
    tracker: Mutex<CommittedTracker>,
    feed_buf: Mutex<Vec<i16>>,
    /// True once `finalize` or `cancel` claimed the stream's ending. Exactly one
    /// of the two owns the worker's fate (return to the pool vs. kill it).
    done: AtomicBool,
}

impl LiveStream for EmbeddedLiveStream {
    fn feed(&self, samples: &[i16]) {
        if self.done.load(Ordering::SeqCst) || samples.is_empty() {
            return;
        }
        let mut buf = self.feed_buf.lock().unwrap();
        buf.extend_from_slice(samples);
        let mut start = 0;
        while buf.len() - start >= FEED_CHUNK_SAMPLES {
            // A write failure means the worker is gone; `finalize` reports it.
            let _ = self.worker.feed(&buf[start..start + FEED_CHUNK_SAMPLES]);
            start += FEED_CHUNK_SAMPLES;
        }
        if start > 0 {
            buf.drain(..start);
        }
    }

    fn partial(&self) -> Partial {
        let progress = self.worker.progress();
        let mut tracker = self.tracker.lock().unwrap();
        tracker.observe(progress.revision, &progress.recent, &progress.full)
    }

    fn finalize(&self) -> Result<Transcript, PortError> {
        if self.done.swap(true, Ordering::SeqCst) {
            return Err(PortError::Other(
                "the live stream already ended".to_string(),
            ));
        }
        // Flush samples that did not fill a full feed chunk.
        let pending = {
            let mut buf = self.feed_buf.lock().unwrap();
            std::mem::take(&mut *buf)
        };
        if !pending.is_empty() {
            let _ = self.worker.feed(&pending);
        }
        match self.worker.finish() {
            Ok(result) => {
                self.pool.put_back(Arc::clone(&self.worker));
                Ok(partial_transcript(
                    result.text,
                    result.language,
                    PROVIDER_ID,
                    &self.model,
                ))
            }
            Err(err) => {
                self.worker.kill();
                Err(err)
            }
        }
    }

    fn cancel(&self) {
        if self.done.swap(true, Ordering::SeqCst) {
            return;
        }
        // Escape: end the provider session now, even if the engine is mid-feed
        // or mid-finalize; the disposable worker takes its memory with it.
        self.worker.kill();
    }
}

impl Drop for EmbeddedLiveStream {
    fn drop(&mut self) {
        if !self.done.swap(true, Ordering::SeqCst) {
            self.worker.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::WorkerResult;

    #[test]
    fn worker_result_round_trips_in_one_line() {
        let original = WorkerResult {
            text: "hello world".to_string(),
            language: Some("pt".to_string()),
            load_ms: 1200,
            infer_ms: 340,
        };
        let line = serde_json::to_string(&original).unwrap();
        assert!(!line.contains('\n'), "the result must fit in a single line");
        let back: WorkerResult = serde_json::from_str(&line).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn batch_only_capabilities_and_typed_live_unsupported() {
        let transcriber = EmbeddedTranscriber::with_parts(
            PathBuf::from("parakeet-v3"),
            PathBuf::from("/path/that/does/not/exist/wren-worker-nonexistent"),
            false,
            WORKER_IDLE_TIMEOUT,
        );
        let caps = transcriber.capabilities();
        assert!(!caps.live);
        assert!(!caps.sends_audio_externally);
        assert!(!caps.requires_credential);
        let err = transcriber
            .start_stream(&TranscriptionOptions::default())
            .err()
            .expect("start_stream must fail on a batch-only adapter");
        assert!(matches!(err, PortError::LiveUnsupported), "got {err:?}");
    }

    #[test]
    fn live_capability_follows_the_model() {
        let transcriber = EmbeddedTranscriber::with_parts(
            PathBuf::from("nemotron-3.5-asr-streaming-0.6b"),
            PathBuf::from("/path/that/does/not/exist/wren-worker-nonexistent"),
            true,
            WORKER_IDLE_TIMEOUT,
        );
        assert!(transcriber.capabilities().live);
        // The spawn fails, but with a provider error — not LiveUnsupported.
        let err = transcriber
            .start_stream(&TranscriptionOptions::default())
            .err()
            .unwrap();
        assert!(matches!(err, PortError::Other(_)), "got {err:?}");
    }

    #[test]
    fn spawn_of_nonexistent_worker_becomes_porterror() {
        let transcriber = EmbeddedTranscriber::with_parts(
            PathBuf::from("parakeet-v3"),
            PathBuf::from("/path/that/does/not/exist/wren-worker-nonexistent"),
            false,
            WORKER_IDLE_TIMEOUT,
        );
        let err = transcriber
            .transcribe(&clip(16), &TranscriptionOptions::default())
            .unwrap_err();
        assert!(matches!(err, PortError::Other(_)), "got {err:?}");
    }

    // ── Committed tracker (pure) ─────────────────────────────────────────────

    /// Feeds `fulls` through a tracker the way the worker would (one progress
    /// frame per string, last N kept) and returns the final partial.
    fn run_tracker(fulls: &[&str]) -> Partial {
        let mut t = CommittedTracker::default();
        let mut recent: VecDeque<String> = VecDeque::new();
        let mut partial = Partial::default();
        for (i, full) in fulls.iter().enumerate() {
            recent.push_back(full.trim().to_string());
            while recent.len() > STABLE_AGREEMENT_N {
                recent.pop_front();
            }
            partial = t.observe(i as u64 + 1, &recent, full);
        }
        partial
    }

    #[test]
    fn tracker_commits_common_prefix_at_word_boundaries() {
        // Two frames are not enough to commit.
        assert_eq!(
            run_tracker(&["olá mundo hoje", "olá mundo hoje"]).committed,
            ""
        );
        // Three agreeing hypotheses → commit through the last whitespace.
        let p = run_tracker(&["olá mundo hoje", "olá mundo hoje", "olá mundo hoje"]);
        assert_eq!(p.committed, "olá mundo");
        assert_eq!(p.tentative, "hoje");
        // Repeating the same revision keeps the commitment.
        let mut t = CommittedTracker::default();
        let mut recent = VecDeque::from(vec!["olá mundo hoje".to_string(); 3]);
        let p = t.observe(1, &recent, "olá mundo hoje");
        assert_eq!(t.observe(1, &recent, "olá mundo hoje"), p);
        // Three agreeing hypotheses that include the next word grow the commitment.
        recent.clear();
        for _ in 0..STABLE_AGREEMENT_N {
            recent.push_back("olá mundo hoje sim".to_string());
        }
        let p = t.observe(2, &recent, "olá mundo hoje sim");
        assert_eq!(p.committed, "olá mundo hoje");
        assert_eq!(p.tentative, "sim");

        // A growing hypothesis that only agrees on a partial prefix commits
        // nothing until the prefix includes a word boundary.
        assert_eq!(run_tracker(&["olá", "olá mun", "olá mundo"]).committed, "",);
    }

    #[test]
    fn tracker_never_retracts_a_commitment() {
        let mut t = CommittedTracker::default();
        let mut recent: VecDeque<String> = VecDeque::new();
        for rev in 1..=3 {
            recent.clear();
            for _ in 0..STABLE_AGREEMENT_N {
                recent.push_back("bom dia pessoal".to_string());
            }
            t.observe(rev, &recent, "bom dia pessoal");
        }
        assert_eq!(t.committed, "bom dia ");
        // The hypothesis rewrites an earlier word: commitment is append-only.
        recent.clear();
        for _ in 0..STABLE_AGREEMENT_N {
            recent.push_back("bom uma coisa".to_string());
        }
        let p = t.observe(4, &recent, "bom uma coisa");
        assert_eq!(p.committed, "bom dia", "never shrinks or rewrites");
        assert_eq!(
            p.tentative, "bom uma coisa",
            "diverged tail surfaces as tentative"
        );
    }

    #[test]
    fn tracker_does_not_commit_a_partial_word() {
        assert_eq!(run_tracker(&["par", "par", "par"]).committed, "");
        let p = run_tracker(&["parque aberto", "parque aberto", "parque aberto"]);
        assert_eq!(p.committed, "parque");
        assert_eq!(p.tentative, "aberto");
    }

    /// A trivial clip — most IPC tests do not depend on the content.
    fn clip(samples: usize) -> AudioClip {
        AudioClip {
            samples: vec![0i16; samples],
            sample_rate: 16_000,
            duration_ms: (samples as u64) * 1000 / 16_000,
        }
    }

    // The tests below exercise the IPC end to end with a FAKE WORKER (a shell
    // script speaking the JSONL protocol) — without the real engine. Unix-only.
    #[cfg(unix)]
    mod fake_worker {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicU64;

        /// Serializes the fake-worker tests: a script is written and exec'd
        /// from a multithreaded test process, and a concurrent fork holding the
        /// script's write fd makes `exec` fail with ETXTBSY. One lock around
        /// every test body removes that kernel-level race.
        static SERIAL: Mutex<()> = Mutex::new(());
        fn serial() -> std::sync::MutexGuard<'static, ()> {
            SERIAL.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// Writes a temporary executable script that acts as the worker and
        /// returns its path. The adapter invokes it as `<script>
        /// __wren-transcribe-worker <model_dir>`.
        fn write_fake_worker(body: &str) -> PathBuf {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("wren-fake-worker-{}-{n}.sh", std::process::id()));
            std::fs::write(&path, body).unwrap();
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
            path
        }

        /// A worker that announces `ready`, answers every session with the
        /// fixed `result` line and counts sessions in a marker file.
        fn simple_worker(result: &str) -> PathBuf {
            write_fake_worker(&format!(
                "#!/bin/sh\n\
                 printf '%s\\n' '{{\"type\":\"ready\",\"load_ms\":10}}'\n\
                 while IFS= read -r line; do\n\
                   case \"$line\" in\n\
                     *'\"type\":\"begin\"'*) printf '%s\\n' '{{\"type\":\"started\"}}' ;;\n\
                     *'\"type\":\"finalize\"'*) printf '%s\\n' '{result}' ;;\n\
                   esac\n\
                 done\n"
            ))
        }

        fn transcriber(worker_exe: PathBuf, live: bool) -> EmbeddedTranscriber {
            EmbeddedTranscriber::with_parts(
                PathBuf::from("/cache/parakeet-v3"),
                worker_exe,
                live,
                WORKER_IDLE_TIMEOUT,
            )
        }

        #[test]
        fn batch_success_reads_result_and_builds_transcript() {
            let _serial = serial();
            let worker = simple_worker(
                r#"{"type":"result","text":"hello from fake","language":"pt","load_ms":10,"infer_ms":5}"#,
            );
            let out = transcriber(worker.clone(), false)
                .transcribe(&clip(16_000), &TranscriptionOptions::default())
                .unwrap();
            assert_eq!(out.text, "hello from fake");
            assert_eq!(out.language.as_deref(), Some("pt"));
            assert_eq!(out.provider_id, "embedded");
            assert_eq!(out.model, "parakeet-v3");
            let _ = std::fs::remove_file(worker);
        }

        #[test]
        fn noise_on_stdout_before_json_is_ignored() {
            let _serial = serial();
            let worker = write_fake_worker(
                "#!/bin/sh\n\
                 echo 'some library banner'\n\
                 printf '%s\\n' '{\"type\":\"ready\",\"load_ms\":1}'\n\
                 while IFS= read -r line; do\n\
                   case \"$line\" in\n\
                     *'\"type\":\"begin\"'*) printf '%s\\n' '{\"type\":\"started\"}' ;;\n\
                     *'\"type\":\"finalize\"'*) echo 'another banner'; printf '%s\\n' '{\"type\":\"result\",\"text\":\"clean\",\"language\":null,\"load_ms\":1,\"infer_ms\":2}' ;;\n\
                   esac\n\
                 done\n",
            );
            let out = transcriber(worker.clone(), false)
                .transcribe(&clip(160), &TranscriptionOptions::default())
                .unwrap();
            assert_eq!(out.text, "clean");
            assert_eq!(out.language, None);
            let _ = std::fs::remove_file(worker);
        }

        #[test]
        fn worker_exit_before_ready_becomes_porterror_with_stderr() {
            let _serial = serial();
            let worker =
                write_fake_worker("#!/bin/sh\necho 'model missing in cache' >&2\nexit 1\n");
            let err = transcriber(worker.clone(), false)
                .transcribe(&clip(16), &TranscriptionOptions::default())
                .unwrap_err();
            match err {
                PortError::Other(msg) => {
                    assert!(msg.contains("model missing in cache"), "msg={msg}")
                }
                other => panic!("expected PortError::Other, got {other:?}"),
            }
            let _ = std::fs::remove_file(worker);
        }

        #[test]
        fn begin_error_frame_becomes_porterror() {
            let _serial = serial();
            let worker = write_fake_worker(
                "#!/bin/sh\n\
                 printf '%s\\n' '{\"type\":\"ready\",\"load_ms\":1}'\n\
                 while IFS= read -r line; do\n\
                   case \"$line\" in\n\
                     *'\"type\":\"begin\"'*) printf '%s\\n' '{\"type\":\"error\",\"message\":\"no such language\"}' ;;\n\
                   esac\n\
                 done\n",
            );
            let err = transcriber(worker.clone(), true)
                .start_stream(&TranscriptionOptions::default())
                .err()
                .unwrap();
            match err {
                PortError::Other(msg) => assert!(msg.contains("no such language"), "msg={msg}"),
                other => panic!("expected PortError::Other, got {other:?}"),
            }
            let _ = std::fs::remove_file(worker);
        }

        #[test]
        fn session_error_frame_during_finalize_becomes_porterror() {
            let _serial = serial();
            let worker = write_fake_worker(
                "#!/bin/sh\n\
                 printf '%s\\n' '{\"type\":\"ready\",\"load_ms\":1}'\n\
                 while IFS= read -r line; do\n\
                   case \"$line\" in\n\
                     *'\"type\":\"begin\"'*) printf '%s\\n' '{\"type\":\"started\"}' ;;\n\
                     *'\"type\":\"finalize\"'*) printf '%s\\n' '{\"type\":\"error\",\"message\":\"decode exploded\"}' ;;\n\
                   esac\n\
                 done\n",
            );
            let err = transcriber(worker.clone(), false)
                .transcribe(&clip(16), &TranscriptionOptions::default())
                .unwrap_err();
            match err {
                PortError::Other(msg) => assert!(msg.contains("decode exploded"), "msg={msg}"),
                other => panic!("expected PortError::Other, got {other:?}"),
            }
            let _ = std::fs::remove_file(worker);
        }

        /// Keep-warm: two consecutive dictations reuse the SAME worker process
        /// (the fake writes its PID to a file at startup).
        #[test]
        fn worker_is_reused_across_sessions() {
            let _serial = serial();
            let pid_file = std::env::temp_dir().join(format!(
                "wren-fake-pid-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let script = format!(
                "#!/bin/sh\n\
                 echo $$ >> '{pid}'\n\
                 printf '%s\\n' '{{\"type\":\"ready\",\"load_ms\":1}}'\n\
                 while IFS= read -r line; do\n\
                   case \"$line\" in\n\
                     *'\"type\":\"begin\"'*) printf '%s\\n' '{{\"type\":\"started\"}}' ;;\n\
                     *'\"type\":\"finalize\"'*) printf '%s\\n' '{{\"type\":\"result\",\"text\":\"ok\",\"language\":null,\"load_ms\":1,\"infer_ms\":1}}' ;;\n\
                   esac\n\
                 done\n",
                pid = pid_file.display()
            );
            let worker = write_fake_worker(&script);
            let t = transcriber(worker.clone(), false);
            t.transcribe(&clip(160), &TranscriptionOptions::default())
                .unwrap();
            t.transcribe(&clip(160), &TranscriptionOptions::default())
                .unwrap();
            let pids = std::fs::read_to_string(&pid_file).unwrap();
            let lines: Vec<&str> = pids.lines().collect();
            assert_eq!(lines.len(), 1, "the warm worker must be reused: {pids:?}");
            let _ = std::fs::remove_file(&pid_file);
            let _ = std::fs::remove_file(&worker);
        }

        #[test]
        fn large_clip_is_sent_in_frames_and_completes() {
            let _serial = serial();
            let worker = simple_worker(
                r#"{"type":"result","text":"ok","language":null,"load_ms":0,"infer_ms":0}"#,
            );
            // 500k samples = 1 MB of PCM — many feed frames.
            let out = transcriber(worker.clone(), false)
                .transcribe(&clip(500_000), &TranscriptionOptions::default())
                .unwrap();
            assert_eq!(out.text, "ok");
            let _ = std::fs::remove_file(worker);
        }

        /// Live stream: the parent sends 100 ms `feed` frames, progress frames
        /// accumulate into the parent-side committed prefix, finalize returns
        /// the transcript and the worker goes back to the pool.
        #[test]
        fn live_stream_feeds_decodes_and_finalizes() {
            let _serial = serial();
            let worker = write_fake_worker(
                "#!/bin/sh\n\
                 printf '%s\\n' '{\"type\":\"ready\",\"load_ms\":1}'\n\
                 n=0\n\
                 while IFS= read -r line; do\n\
                   case \"$line\" in\n\
                     *'\"type\":\"begin\"'*) n=0; printf '%s\\n' '{\"type\":\"started\"}' ;;\n\
                     *'\"type\":\"feed\"'*) n=$((n+1)); if [ \"$n\" -ge 3 ]; then printf '%s\\n' '{\"type\":\"progress\",\"full\":\"ola mundo hoje\",\"committed\":\"\",\"tentative\":\"\",\"audio_committed_ms\":300}'; else printf '%s\\n' '{\"type\":\"progress\",\"full\":\"ola\",\"committed\":\"\",\"tentative\":\"ola\",\"audio_committed_ms\":100}'; fi ;;\n\
                     *'\"type\":\"finalize\"'*) printf '%s\\n' '{\"type\":\"result\",\"text\":\"ola mundo hoje\",\"language\":\"pt\",\"load_ms\":1,\"infer_ms\":50}' ;;\n\
                   esac\n\
                 done\n",
            );
            let t = transcriber(worker.clone(), true);
            let stream = t.start_stream(&TranscriptionOptions::default()).unwrap();
            // 5 × 100 ms chunks → 5 feed frames → 5 progress frames (the last
            // three agree on the whole hypothesis, so the prefix commits).
            for _ in 0..5 {
                stream.feed(&vec![0i16; FEED_CHUNK_SAMPLES]);
            }
            // The progress frames are delivered asynchronously.
            let start = Instant::now();
            let mut partial = stream.partial();
            while partial.committed.is_empty() && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(5));
                partial = stream.partial();
            }
            assert_eq!(partial.committed, "ola mundo", "partial={partial:?}");
            assert_eq!(partial.tentative, "hoje", "partial={partial:?}");

            let transcript = stream.finalize().unwrap();
            assert_eq!(transcript.text, "ola mundo hoje");
            assert_eq!(transcript.language.as_deref(), Some("pt"));
            assert_eq!(transcript.provider_id, "embedded");
            let _ = std::fs::remove_file(worker);
        }

        /// Cancel ends the provider session immediately and the subsequent
        /// finalize fails instead of hanging or returning text.
        #[test]
        fn cancel_kills_the_worker_and_finalize_fails() {
            let _serial = serial();
            let worker = write_fake_worker(
                "#!/bin/sh\n\
                 printf '%s\\n' '{\"type\":\"ready\",\"load_ms\":1}'\n\
                 while IFS= read -r line; do\n\
                   case \"$line\" in\n\
                     *'\"type\":\"begin\"'*) printf '%s\\n' '{\"type\":\"started\"}' ;;\n\
                     *'\"type\":\"feed\"'*) sleep 5 ;;\n\
                     *'\"type\":\"finalize\"'*) sleep 5 ;;\n\
                   esac\n\
                 done\n",
            );
            let t = transcriber(worker.clone(), true);
            let stream = t.start_stream(&TranscriptionOptions::default()).unwrap();
            stream.feed(&vec![0i16; FEED_CHUNK_SAMPLES]);
            std::thread::sleep(Duration::from_millis(30));
            let before = Instant::now();
            stream.cancel();
            assert!(
                before.elapsed() < Duration::from_secs(1),
                "cancel must be immediate"
            );
            let err = stream.finalize().unwrap_err();
            assert!(matches!(err, PortError::Other(_)), "got {err:?}");
            let _ = std::fs::remove_file(worker);
        }

        /// The idle reaper releases a warm worker after the timeout.
        #[test]
        fn idle_worker_is_terminated_after_the_timeout() {
            let _serial = serial();
            let worker = simple_worker(
                r#"{"type":"result","text":"x","language":null,"load_ms":1,"infer_ms":1}"#,
            );
            let t = EmbeddedTranscriber::with_parts(
                PathBuf::from("/cache/parakeet-v3"),
                worker.clone(),
                false,
                Duration::from_millis(80),
            );
            t.transcribe(&clip(160), &TranscriptionOptions::default())
                .unwrap();
            // Wait until the pool no longer reports a live idle worker.
            let start = Instant::now();
            loop {
                let inner = t.pool.inner.lock().unwrap();
                if inner.idle.is_none() {
                    break;
                }
                drop(inner);
                assert!(
                    start.elapsed() < Duration::from_secs(3),
                    "the idle worker was never reaped"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = std::fs::remove_file(worker);
        }
    }
}
