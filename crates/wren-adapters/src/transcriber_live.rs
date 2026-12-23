//! Remote **live** transcription adapters: one WebSocket session per dictation
//! for providers that decode while the user speaks. The same `RemoteLiveTranscriber`
//! serves OpenAI Realtime, Deepgram, ElevenLabs Scribe and Soniox, selected by
//! `ProviderConfig::live_format`; each protocol knows its wire format, its
//! partial/final events and its batch endpoint (the core's fallback floor).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use wren_core::{
    partial_transcript, AudioClip, Capabilities, LiveFormat, LiveStream, Partial, PortError,
    ProviderConfig, Transcriber, Transcript, TranscriptionOptions,
};

use crate::preprocess::{encode_flac, LinearResampler, TARGET_RATE};

/// Connect timeout: same spirit as the batch adapter's connect timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// How long `finalize()` waits for the provider's final transcript before it
/// gives up and lets the core fall back to batch.
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(20);
/// Per-minute list prices used only for the local cost estimate (USD/hour,
/// benchmark/list prices of November 2026 — approximations, not billing truth).
const PRICE_OPENAI_REALTIME_HOUR: f64 = 1.02;
const PRICE_DEEPGRAM_HOUR: f64 = 0.46;
const PRICE_ELEVENLABS_HOUR: f64 = 0.50;
const PRICE_SONIOX_HOUR: f64 = 0.12;

pub struct RemoteLiveTranscriber {
    config: ProviderConfig,
    format: LiveFormat,
}

impl RemoteLiveTranscriber {
    pub fn new(config: ProviderConfig) -> Result<Self, PortError> {
        let format = config
            .live_format
            .ok_or_else(|| PortError::Other("provider has no live_format".into()))?;
        Ok(RemoteLiveTranscriber { config, format })
    }

    /// Batch transcription through the provider's own file endpoint — the
    /// core calls this once when the live session fails or comes back empty.
    fn transcribe_batch(
        &self,
        clip: &AudioClip,
        options: &TranscriptionOptions,
    ) -> Result<Transcript, PortError> {
        if clip.samples.is_empty() {
            return Ok(partial_transcript(
                String::new(),
                options.language.clone(),
                &self.config.id,
                &self.config.model,
            ));
        }
        let flac = encode_flac(&clip.samples, clip.sample_rate)?;
        let text = match self.format {
            LiveFormat::OpenAiRealtime => self.batch_openai(&flac, options)?,
            LiveFormat::Deepgram => self.batch_deepgram(&flac, options)?,
            LiveFormat::ElevenLabs => self.batch_elevenlabs(&flac, options)?,
            LiveFormat::Soniox => self.batch_soniox(&flac, options)?,
        };
        Ok(partial_transcript(
            text,
            options.language.clone(),
            &self.config.id,
            &self.config.model,
        ))
    }

    fn batch_model(&self, default: &str) -> String {
        self.config
            .batch_model
            .clone()
            .unwrap_or_else(|| default.to_string())
    }

    fn base(&self) -> &str {
        self.config.base_url.trim_end_matches('/')
    }

    fn batch_client(&self) -> Result<reqwest::blocking::Client, PortError> {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(180))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| PortError::Other(e.to_string()))
    }

    fn check_http(
        response: reqwest::blocking::Response,
    ) -> Result<reqwest::blocking::Response, PortError> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let message = response.text().unwrap_or_default();
        Err(PortError::ProviderRejected {
            status: status.as_u16(),
            message: message.chars().take(500).collect(),
        })
    }

    fn batch_openai(
        &self,
        flac: &[u8],
        options: &TranscriptionOptions,
    ) -> Result<String, PortError> {
        let client = self.batch_client()?;
        let file = reqwest::blocking::multipart::Part::bytes(flac.to_vec())
            .file_name("audio.flac")
            .mime_str("audio/flac")
            .map_err(|e| PortError::Other(e.to_string()))?;
        let mut form = reqwest::blocking::multipart::Form::new()
            .part("file", file)
            .text("model", self.batch_model(&self.config.model))
            .text("response_format", "json")
            .text("temperature", "0");
        if let Some(language) = &options.language {
            form = form.text("language", language.clone());
        }
        if let Some(prompt) = &options.prompt {
            form = form.text("prompt", prompt.clone());
        }
        let mut request = client
            .post(format!("{}/audio/transcriptions", self.base()))
            .multipart(form);
        if let Some(key) = &self.config.api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().map_err(network_error)?;
        let response = Self::check_http(response)?;
        let body: Value = response
            .json()
            .map_err(|e| PortError::Other(format!("unexpected response from the provider: {e}")))?;
        Ok(body["text"].as_str().unwrap_or_default().to_string())
    }

    fn batch_deepgram(
        &self,
        flac: &[u8],
        options: &TranscriptionOptions,
    ) -> Result<String, PortError> {
        let client = self.batch_client()?;
        let mut url = format!(
            "{}/v1/listen?model={}&smart_format=true",
            self.base(),
            self.batch_model(&self.config.model)
        );
        if let Some(language) = &options.language {
            url.push_str(&format!("&language={language}"));
        }
        let mut request = client
            .post(url)
            .header("Content-Type", "audio/flac")
            .body(flac.to_vec());
        if let Some(key) = &self.config.api_key {
            request = request.header("Authorization", format!("Token {key}"));
        }
        let response = request.send().map_err(network_error)?;
        let response = Self::check_http(response)?;
        let body: Value = response
            .json()
            .map_err(|e| PortError::Other(format!("unexpected response from the provider: {e}")))?;
        Ok(
            body["results"]["channels"][0]["alternatives"][0]["transcript"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    }

    fn batch_elevenlabs(
        &self,
        flac: &[u8],
        options: &TranscriptionOptions,
    ) -> Result<String, PortError> {
        let client = self.batch_client()?;
        let file = reqwest::blocking::multipart::Part::bytes(flac.to_vec())
            .file_name("audio.flac")
            .mime_str("audio/flac")
            .map_err(|e| PortError::Other(e.to_string()))?;
        let mut form = reqwest::blocking::multipart::Form::new()
            .part("file", file)
            .text("model_id", self.batch_model("scribe_v2"));
        if let Some(language) = &options.language {
            form = form.text("language_code", language.clone());
        }
        let mut request = client
            .post(format!("{}/v1/speech-to-text", self.base()))
            .multipart(form);
        if let Some(key) = &self.config.api_key {
            request = request.header("xi-api-key", key);
        }
        let response = request.send().map_err(network_error)?;
        let response = Self::check_http(response)?;
        let body: Value = response
            .json()
            .map_err(|e| PortError::Other(format!("unexpected response from the provider: {e}")))?;
        Ok(body["text"].as_str().unwrap_or_default().to_string())
    }

    fn batch_soniox(
        &self,
        flac: &[u8],
        options: &TranscriptionOptions,
    ) -> Result<String, PortError> {
        let client = self.batch_client()?;
        let auth = |request: reqwest::blocking::RequestBuilder| match &self.config.api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        };

        // 1. Upload the file.
        let file = reqwest::blocking::multipart::Part::bytes(flac.to_vec())
            .file_name("audio.flac")
            .mime_str("audio/flac")
            .map_err(|e| PortError::Other(e.to_string()))?;
        let form = reqwest::blocking::multipart::Form::new().part("file", file);
        let response = auth(
            client
                .post(format!("{}/v1/files", self.base()))
                .multipart(form),
        )
        .send()
        .map_err(network_error)?;
        let response = Self::check_http(response)?;
        let uploaded: Value = response
            .json()
            .map_err(|e| PortError::Other(format!("unexpected response from the provider: {e}")))?;
        let file_id = uploaded["id"]
            .as_str()
            .ok_or_else(|| PortError::Other("Soniox upload returned no file id".into()))?
            .to_string();

        // 2. Create the transcription job.
        let mut payload = json!({
            "model": self.batch_model("stt-async-v5"),
            "file_id": file_id,
        });
        if let Some(language) = &options.language {
            payload["language_hints"] = json!([language]);
        }
        if let Some(prompt) = &options.prompt {
            payload["context"] = json!({ "text": prompt });
        }
        let response = auth(client.post(format!("{}/v1/transcriptions", self.base())))
            .json(&payload)
            .send()
            .map_err(network_error)?;
        let response = Self::check_http(response)?;
        let created: Value = response
            .json()
            .map_err(|e| PortError::Other(format!("unexpected response from the provider: {e}")))?;
        let id = created["id"]
            .as_str()
            .ok_or_else(|| PortError::Other("Soniox transcription returned no id".into()))?
            .to_string();

        // 3. Poll until the job finishes.
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let response = auth(client.get(format!("{}/v1/transcriptions/{id}", self.base())))
                .send()
                .map_err(network_error)?;
            let response = Self::check_http(response)?;
            let status: Value = response.json().map_err(|e| {
                PortError::Other(format!("unexpected response from the provider: {e}"))
            })?;
            match status["status"].as_str().unwrap_or_default() {
                "completed" => break,
                "error" => {
                    let message = status["error_message"]
                        .as_str()
                        .unwrap_or("transcription failed");
                    return Err(PortError::Other(format!("Soniox: {message}")));
                }
                _ if Instant::now() >= deadline => {
                    return Err(PortError::Other("Soniox transcription timed out".into()));
                }
                _ => std::thread::sleep(Duration::from_millis(400)),
            }
        }

        // 4. Fetch the transcript.
        let response =
            auth(client.get(format!("{}/v1/transcriptions/{id}/transcript", self.base())))
                .send()
                .map_err(network_error)?;
        let response = Self::check_http(response)?;
        let body: Value = response
            .json()
            .map_err(|e| PortError::Other(format!("unexpected response from the provider: {e}")))?;
        Ok(body["text"].as_str().unwrap_or_default().to_string())
    }
}

fn network_error(error: reqwest::Error) -> PortError {
    if error.is_timeout() {
        PortError::Other(format!("timed out talking to the provider: {error}"))
    } else {
        PortError::Network(error.to_string())
    }
}

fn price_per_hour(format: LiveFormat) -> f64 {
    match format {
        LiveFormat::OpenAiRealtime => PRICE_OPENAI_REALTIME_HOUR,
        LiveFormat::Deepgram => PRICE_DEEPGRAM_HOUR,
        LiveFormat::ElevenLabs => PRICE_ELEVENLABS_HOUR,
        LiveFormat::Soniox => PRICE_SONIOX_HOUR,
    }
}

impl Transcriber for RemoteLiveTranscriber {
    fn transcribe(
        &self,
        clip: &AudioClip,
        options: &TranscriptionOptions,
    ) -> Result<Transcript, PortError> {
        self.transcribe_batch(clip, options)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            live: true,
            sends_audio_externally: self.config.sends_audio_externally,
            requires_credential: self.config.sends_audio_externally,
        }
    }

    fn start_stream(
        &self,
        options: &TranscriptionOptions,
    ) -> Result<Arc<dyn LiveStream>, PortError> {
        if self.config.api_key.is_none() && self.config.sends_audio_externally {
            return Err(PortError::Other(format!(
                "{} needs an API key for live transcription",
                self.config.label
            )));
        }
        let session = SessionConfig {
            format: self.format,
            provider_id: self.config.id.clone(),
            model: self.config.model.clone(),
            language: options.language.clone(),
            prompt: options.prompt.clone(),
            base_url: self.config.base_url.clone(),
            live_url: self.config.live_url.clone(),
            api_key: self.config.api_key.clone(),
        };
        spawn_session(session)
    }

    fn estimated_cost_usd(&self, audio_ms: u64) -> Option<f64> {
        Some(audio_ms as f64 / 3_600_000.0 * price_per_hour(self.format))
    }
}

/* --------------------------- WebSocket session --------------------------- */

#[derive(Clone)]
struct SessionConfig {
    format: LiveFormat,
    provider_id: String,
    model: String,
    language: Option<String>,
    prompt: Option<String>,
    base_url: String,
    live_url: Option<String>,
    api_key: Option<String>,
}

enum Command {
    Feed(Vec<i16>),
    Finalize(mpsc::SyncSender<Result<String, PortError>>),
    Cancel,
}

#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Active,
    Finished,
    Cancelled,
    Closed(String),
}

struct Shared {
    partial: Mutex<Partial>,
    outcome: Mutex<Outcome>,
    cancelled: AtomicBool,
}

impl Shared {
    fn set_partial(&self, partial: Partial) {
        if let Ok(mut p) = self.partial.lock() {
            *p = partial;
        }
    }
    fn outcome(&self) -> Outcome {
        self.outcome
            .lock()
            .map(|o| o.clone())
            .unwrap_or(Outcome::Closed("state poisoned".into()))
    }
    fn set_outcome(&self, outcome: Outcome) {
        if let Ok(mut o) = self.outcome.lock() {
            *o = outcome;
        }
    }
}

struct RemoteLiveStream {
    commands: tokio_mpsc::UnboundedSender<Command>,
    shared: Arc<Shared>,
    cancel_notify: Arc<tokio::sync::Notify>,
    provider_id: String,
    model: String,
    language: Option<String>,
}

impl LiveStream for RemoteLiveStream {
    fn feed(&self, samples: &[i16]) {
        if samples.is_empty() || self.shared.cancelled.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.commands.send(Command::Feed(samples.to_vec()));
    }

    fn partial(&self) -> Partial {
        self.shared
            .partial
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default()
    }

    fn finalize(&self) -> Result<Transcript, PortError> {
        if self.shared.cancelled.load(Ordering::SeqCst) {
            return Err(PortError::Other("live session cancelled".into()));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        if self.commands.send(Command::Finalize(tx)).is_err() {
            return Err(self.terminal_error());
        }
        match rx.recv_timeout(FINALIZE_TIMEOUT + Duration::from_secs(3)) {
            Ok(Ok(text)) => Ok(partial_transcript(
                text,
                self.language.clone(),
                &self.provider_id,
                &self.model,
            )),
            Ok(Err(err)) => Err(err),
            Err(_) => {
                self.cancel();
                Err(PortError::Other(
                    "timed out waiting for the provider's final transcript".into(),
                ))
            }
        }
    }

    fn cancel(&self) {
        self.shared.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_one();
        let _ = self.commands.send(Command::Cancel);
    }
}

impl Drop for RemoteLiveStream {
    fn drop(&mut self) {
        if self.shared.outcome() == Outcome::Active {
            self.shared.cancelled.store(true, Ordering::SeqCst);
            self.cancel_notify.notify_one();
            let _ = self.commands.send(Command::Cancel);
        }
    }
}

impl RemoteLiveStream {
    fn terminal_error(&self) -> PortError {
        match self.shared.outcome() {
            Outcome::Closed(reason) => PortError::Network(reason),
            Outcome::Cancelled => PortError::Other("live session cancelled".into()),
            Outcome::Finished => PortError::Other("live session already finished".into()),
            Outcome::Active => PortError::Other("live session ended unexpectedly".into()),
        }
    }
}

fn spawn_session(session: SessionConfig) -> Result<Arc<dyn LiveStream>, PortError> {
    let (commands, command_rx) = tokio_mpsc::unbounded_channel();
    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let shared = Arc::new(Shared {
        partial: Mutex::new(Partial::default()),
        outcome: Mutex::new(Outcome::Active),
        cancelled: AtomicBool::new(false),
    });
    let stream_language = session.language.clone();
    let provider_id = session.provider_id.clone();
    let model = session.model.clone();
    let thread_shared = shared.clone();
    let thread_notify = cancel_notify.clone();

    std::thread::Builder::new()
        .name("wren-ws-live".into())
        .spawn(move || {
            let mut command_rx = command_rx;
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    fail_pending_after_connect(
                        &mut command_rx,
                        &thread_shared,
                        format!("could not start the live runtime: {err}"),
                    );
                    return;
                }
            };
            runtime.block_on(run_session(
                session,
                command_rx,
                thread_shared,
                thread_notify,
            ));
        })
        .map_err(|err| PortError::Other(format!("could not start the live thread: {err}")))?;

    Ok(Arc::new(RemoteLiveStream {
        commands,
        shared,
        cancel_notify,
        provider_id,
        model,
        language: stream_language,
    }))
}

/// A connect/configuration failure happens before the command loop starts.
/// Every queued `Finalize` still gets a typed error immediately (instead of
/// waiting for the finalize timeout), and the closed state stays visible to
/// later calls.
fn drain_pending_commands(commands: &mut tokio_mpsc::UnboundedReceiver<Command>, reason: &str) {
    while let Ok(command) = commands.try_recv() {
        if let Command::Finalize(reply) = command {
            let _ = reply.send(Err(PortError::Network(reason.to_string())));
        }
    }
}

fn fail_pending_after_connect(
    commands: &mut tokio_mpsc::UnboundedReceiver<Command>,
    shared: &Shared,
    reason: String,
) {
    shared.set_outcome(Outcome::Closed(reason.clone()));
    drain_pending_commands(commands, &reason);
}

async fn run_session(
    session: SessionConfig,
    mut commands: tokio_mpsc::UnboundedReceiver<Command>,
    shared: Arc<Shared>,
    cancel_notify: Arc<tokio::sync::Notify>,
) {
    let request = match build_request(&session) {
        Ok(request) => request,
        Err(err) => {
            fail_pending_after_connect(&mut commands, &shared, err.to_string());
            return;
        }
    };
    let connect = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request));
    let ws = tokio::select! {
        result = connect => match result {
            Ok(Ok((ws, _response))) => ws,
            Ok(Err(err)) => {
                fail_pending_after_connect(
                    &mut commands,
                    &shared,
                    format!("could not open the live session: {err}"),
                );
                return;
            }
            Err(_) => {
                fail_pending_after_connect(
                    &mut commands,
                    &shared,
                    "timed out opening the live session".into(),
                );
                return;
            }
        },
        _ = cancel_notify.notified() => {
            shared.set_outcome(Outcome::Cancelled);
            drain_pending_commands(&mut commands, "live session cancelled");
            return;
        }
    };
    if shared.cancelled.load(Ordering::SeqCst) {
        shared.set_outcome(Outcome::Cancelled);
        drain_pending_commands(&mut commands, "live session cancelled");
        return;
    }

    let mut ws = ws;
    let mut proto = Protocol::new(session.format);
    let initial = proto.initial_messages(&session);
    for message in initial {
        if let Err(err) = ws.send(message).await {
            fail_pending_after_connect(
                &mut commands,
                &shared,
                format!("could not configure the live session: {err}"),
            );
            return;
        }
    }

    let mut text_state = TextState::default();
    let mut pending_final: Option<mpsc::SyncSender<Result<String, PortError>>> = None;
    let mut deadline: Option<Instant> = None;
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    let mut audio_samples = 0usize;

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(Command::Feed(samples)) => {
                        if shared.cancelled.load(Ordering::SeqCst) {
                            continue;
                        }
                        audio_samples += samples.len();
                        for message in proto.encode_audio(&samples) {
                            if let Err(err) = ws.send(message).await {
                                fail_session(&shared, &mut pending_final, format!("live send failed: {err}"));
                                break;
                            }
                        }
                    }
                    Some(Command::Finalize(reply)) => {
                        if audio_samples == 0 {
                            // Nothing was spoken: answer empty so the caller can
                            // decide (the core falls back to batch). No provider
                            // commit on an empty buffer.
                            let _ = reply.send(Ok(String::new()));
                            shared.set_outcome(Outcome::Finished);
                            break;
                        }
                        text_state.finalize_requested = true;
                        pending_final = Some(reply);
                        deadline = Some(Instant::now() + FINALIZE_TIMEOUT);
                        let mut send_failed = None;
                        for message in proto.finalize_messages() {
                            if let Err(err) = ws.send(message).await {
                                send_failed = Some(format!("finalize send failed: {err}"));
                                break;
                            }
                        }
                        if let Some(reason) = send_failed {
                            fail_session(&shared, &mut pending_final, reason);
                            break;
                        }
                    }
                    Some(Command::Cancel) | None => {
                        shared.set_outcome(Outcome::Cancelled);
                        if let Some(reply) = pending_final.take() {
                            let _ = reply.send(Err(PortError::Other(
                                "live session cancelled".into(),
                            )));
                        }
                        let _ = tokio::time::timeout(
                            Duration::from_millis(300),
                            ws.close(None),
                        ).await;
                        break;
                    }
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match proto.on_text(&text, &mut text_state) {
                            Ok(()) => {
                                shared.set_partial(Partial {
                                    committed: text_state.committed.clone(),
                                    tentative: text_state.tentative.clone(),
                                });
                                if text_state.error.is_some() || text_state.done {
                                    let result = if let Some(err) = text_state.error.take() {
                                        Err(PortError::ProviderRejected { status: 0, message: err })
                                    } else {
                                        Ok(proto.result_text(&text_state))
                                    };
                                    if let Some(reply) = pending_final.take() {
                                        let ok = result.is_ok();
                                        let _ = reply.send(result);
                                        if ok {
                                            shared.set_outcome(Outcome::Finished);
                                            let _ = send_post_finalize(&mut ws, &proto).await;
                                        } else {
                                            shared.set_outcome(Outcome::Closed("provider error".into()));
                                        }
                                    } else {
                                        shared.set_outcome(Outcome::Closed("provider error".into()));
                                    }
                                    break;
                                }
                            }
                            Err(err) => {
                                fail_session(&shared, &mut pending_final, err);
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {}
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = ws.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        let reason = "the provider closed the live session before the final transcript".to_string();
                        fail_session(&shared, &mut pending_final, reason);
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        fail_session(&shared, &mut pending_final, format!("live socket error: {err}"));
                        break;
                    }
                }
            }
            _ = ticker.tick() => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    fail_session(
                        &shared,
                        &mut pending_final,
                        "timed out waiting for the provider's final transcript".into(),
                    );
                    break;
                }
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_millis(300), ws.close(None)).await;
}

async fn send_post_finalize(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    proto: &Protocol,
) -> Result<(), ()> {
    for message in proto.post_finalize_messages() {
        let _ = ws.send(message).await;
    }
    Ok(())
}

fn fail_session(
    shared: &Shared,
    pending_final: &mut Option<mpsc::SyncSender<Result<String, PortError>>>,
    reason: String,
) {
    shared.set_outcome(Outcome::Closed(reason.clone()));
    if let Some(reply) = pending_final.take() {
        let _ = reply.send(Err(PortError::Network(reason)));
    }
}

fn build_request(
    session: &SessionConfig,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, PortError> {
    let format = session.format;
    let base = convert_ws_base(&session.base_url);
    let model = &session.model;
    let mut url = match format {
        LiveFormat::OpenAiRealtime => format!("{base}/realtime?intent=transcription"),
        LiveFormat::Deepgram => {
            let mut url = format!(
                "{base}/v1/listen?model={model}&encoding=linear16&sample_rate={TARGET_RATE}&channels=1&interim_results=true&smart_format=true"
            );
            if let Some(language) = &session.language {
                url.push_str(&format!("&language={language}"));
            }
            url
        }
        LiveFormat::ElevenLabs => {
            let mut url = format!(
                "{base}/v1/speech-to-text/realtime?model_id={model}&audio_format=pcm_16000&commit_strategy=manual"
            );
            if let Some(language) = &session.language {
                url.push_str(&format!("&language_code={language}"));
            }
            url
        }
        LiveFormat::Soniox => session
            .live_url
            .clone()
            .unwrap_or_else(|| "wss://stt-rt.soniox.com/transcribe-websocket".into()),
    };

    if format == LiveFormat::Soniox && !url.contains("://") {
        url = format!("wss://{url}");
    }
    let mut request = url
        .into_client_request()
        .map_err(|err| PortError::Other(format!("invalid live endpoint URL: {err}")))?;
    if let Some(key) = &session.api_key {
        let value = HeaderValue::from_str(key)
            .map_err(|_| PortError::Other("the API key has invalid header characters".into()))?;
        match format {
            LiveFormat::OpenAiRealtime | LiveFormat::Soniox => {
                let mut combined =
                    HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| {
                        PortError::Other("the API key has invalid header characters".into())
                    })?;
                combined.set_sensitive(true);
                request.headers_mut().insert("Authorization", combined);
            }
            LiveFormat::Deepgram => {
                let mut combined =
                    HeaderValue::from_str(&format!("Token {key}")).map_err(|_| {
                        PortError::Other("the API key has invalid header characters".into())
                    })?;
                combined.set_sensitive(true);
                request.headers_mut().insert("Authorization", combined);
            }
            LiveFormat::ElevenLabs => {
                let mut sensitive = value;
                sensitive.set_sensitive(true);
                request.headers_mut().insert("xi-api-key", sensitive);
            }
        }
    }
    Ok(request)
}

fn convert_ws_base(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        trimmed.to_string()
    }
}

/* ------------------------------ protocols ------------------------------- */

#[derive(Default)]
struct TextState {
    committed: String,
    tentative: String,
    finalize_requested: bool,
    done: bool,
    error: Option<String>,
}

enum Protocol {
    OpenAi { resampler: LinearResampler },
    Deepgram,
    ElevenLabs,
    Soniox,
}

impl Protocol {
    fn new(format: LiveFormat) -> Self {
        match format {
            LiveFormat::OpenAiRealtime => Protocol::OpenAi {
                resampler: LinearResampler::new(TARGET_RATE, 24_000),
            },
            LiveFormat::Deepgram => Protocol::Deepgram,
            LiveFormat::ElevenLabs => Protocol::ElevenLabs,
            LiveFormat::Soniox => Protocol::Soniox,
        }
    }

    fn initial_messages(&mut self, session: &SessionConfig) -> Vec<Message> {
        match self {
            Protocol::OpenAi { .. } => {
                let mut transcription = json!({ "model": session.model });
                if let Some(language) = &session.language {
                    transcription["language"] = json!(language);
                }
                vec![Message::Text(
                    json!({
                        "type": "session.update",
                        "session": {
                            "type": "transcription",
                            "audio": {
                                "input": {
                                    "format": { "type": "audio/pcm", "rate": 24000 },
                                    "transcription": transcription,
                                    "turn_detection": null
                                }
                            }
                        }
                    })
                    .to_string()
                    .into(),
                )]
            }
            Protocol::Deepgram | Protocol::ElevenLabs => Vec::new(),
            Protocol::Soniox => {
                let mut config = json!({
                    "model": session.model,
                    "audio_format": "pcm_s16le",
                    "sample_rate": TARGET_RATE,
                    "num_channels": 1,
                });
                if let Some(language) = &session.language {
                    config["language_hints"] = json!([language]);
                }
                if let Some(prompt) = &session.prompt {
                    config["context"] = json!({ "text": prompt });
                }
                vec![Message::Text(config.to_string().into())]
            }
        }
    }

    fn encode_audio(&mut self, samples: &[i16]) -> Vec<Message> {
        match self {
            Protocol::OpenAi { resampler } => {
                let mut resampled = Vec::new();
                resampler.push(samples, &mut resampled);
                if resampled.is_empty() {
                    return Vec::new();
                }
                let bytes: Vec<u8> = resampled.iter().flat_map(|s| s.to_le_bytes()).collect();
                vec![Message::Text(
                    json!({
                        "type": "input_audio_buffer.append",
                        "audio": B64.encode(bytes)
                    })
                    .to_string()
                    .into(),
                )]
            }
            Protocol::Deepgram => {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                vec![Message::Binary(bytes.into())]
            }
            Protocol::ElevenLabs => {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                vec![Message::Text(
                    json!({
                        "message_type": "input_audio_chunk",
                        "audio_base_64": B64.encode(bytes),
                        "sample_rate": TARGET_RATE
                    })
                    .to_string()
                    .into(),
                )]
            }
            Protocol::Soniox => {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                vec![Message::Binary(bytes.into())]
            }
        }
    }

    fn finalize_messages(&self) -> Vec<Message> {
        match self {
            Protocol::OpenAi { .. } => {
                vec![Message::Text(
                    json!({ "type": "input_audio_buffer.commit" })
                        .to_string()
                        .into(),
                )]
            }
            Protocol::Deepgram => {
                vec![Message::Text(
                    json!({ "type": "Finalize" }).to_string().into(),
                )]
            }
            Protocol::ElevenLabs => vec![Message::Text(
                json!({
                    "message_type": "input_audio_chunk",
                    "audio_base_64": "",
                    "commit": true,
                    "sample_rate": TARGET_RATE
                })
                .to_string()
                .into(),
            )],
            Protocol::Soniox => vec![Message::Text("".into())],
        }
    }

    fn post_finalize_messages(&self) -> Vec<Message> {
        match self {
            Protocol::Deepgram => {
                vec![Message::Text(
                    json!({ "type": "CloseStream" }).to_string().into(),
                )]
            }
            _ => Vec::new(),
        }
    }

    fn on_text(&mut self, text: &str, state: &mut TextState) -> Result<(), String> {
        let value: Value = serde_json::from_str(text)
            .map_err(|err| format!("invalid JSON from the provider: {err}"))?;
        match self {
            Protocol::OpenAi { .. } => match value["type"].as_str().unwrap_or_default() {
                "conversation.item.input_audio_transcription.delta" => {
                    if let Some(delta) = value["delta"].as_str() {
                        state.tentative.push_str(delta);
                    }
                }
                "conversation.item.input_audio_transcription.completed" => {
                    if let Some(transcript) = value["transcript"].as_str() {
                        append_segment(&mut state.committed, transcript);
                    }
                    state.tentative.clear();
                    if state.finalize_requested {
                        state.done = true;
                    }
                }
                "conversation.item.input_audio_transcription.failed" => {
                    state.error = Some(
                        value["error"]["message"]
                            .as_str()
                            .unwrap_or("transcription failed")
                            .to_string(),
                    );
                }
                "error" => {
                    state.error = Some(
                        value["error"]["message"]
                            .as_str()
                            .or_else(|| value["message"].as_str())
                            .unwrap_or("provider error")
                            .to_string(),
                    );
                }
                _ => {}
            },
            Protocol::Deepgram => match value["type"].as_str().unwrap_or_default() {
                "Results" => {
                    let transcript = value["channel"]["alternatives"][0]["transcript"]
                        .as_str()
                        .unwrap_or_default();
                    let is_final = value["is_final"].as_bool().unwrap_or(false);
                    let from_finalize = value["from_finalize"].as_bool().unwrap_or(false);
                    if is_final {
                        append_segment(&mut state.committed, transcript);
                        state.tentative.clear();
                    } else {
                        state.tentative = transcript.to_string();
                    }
                    if state.finalize_requested && from_finalize {
                        state.done = true;
                    }
                }
                "Error" => {
                    state.error = Some(
                        value["description"]
                            .as_str()
                            .or_else(|| value["message"].as_str())
                            .unwrap_or("provider error")
                            .to_string(),
                    );
                }
                _ => {}
            },
            Protocol::ElevenLabs => match value["message_type"].as_str().unwrap_or_default() {
                "partial_transcript" => {
                    state.tentative = value["text"].as_str().unwrap_or_default().to_string();
                }
                "committed_transcript" => {
                    if let Some(text) = value["text"].as_str() {
                        append_segment(&mut state.committed, text);
                    }
                    state.tentative.clear();
                    if state.finalize_requested {
                        state.done = true;
                    }
                }
                "session_started" => {}
                other if other.contains("error") => {
                    state.error = Some(
                        value["message"]
                            .as_str()
                            .or_else(|| value["error"].as_str())
                            .or_else(|| value["detail"].as_str())
                            .unwrap_or("provider error")
                            .to_string(),
                    );
                }
                _ => {}
            },
            Protocol::Soniox => {
                if value["error_code"].as_i64().is_some() || value["error_message"].is_string() {
                    state.error = Some(
                        value["error_message"]
                            .as_str()
                            .unwrap_or("provider error")
                            .to_string(),
                    );
                    return Ok(());
                }
                let mut non_final = String::new();
                if let Some(tokens) = value["tokens"].as_array() {
                    for token in tokens {
                        let text = token["text"].as_str().unwrap_or_default();
                        if token["is_final"].as_bool().unwrap_or(false) {
                            state.committed.push_str(text);
                        } else {
                            non_final.push_str(text);
                        }
                    }
                }
                state.tentative = non_final;
                if value["finished"].as_bool().unwrap_or(false) {
                    if !state.tentative.is_empty() {
                        let tail = std::mem::take(&mut state.tentative);
                        state.committed.push_str(&tail);
                    }
                    state.done = true;
                }
            }
        }
        Ok(())
    }

    fn result_text(&self, state: &TextState) -> String {
        state.committed.trim().to_string()
    }
}

/// Appends a provider segment to the committed prefix, inserting a single space
/// only when neither side already provides whitespace (providers differ on
/// whether segments carry leading spaces).
fn append_segment(acc: &mut String, segment: &str) {
    if segment.is_empty() {
        return;
    }
    if acc.is_empty() {
        acc.push_str(segment.trim_start());
        return;
    }
    if acc.ends_with(char::is_whitespace) || segment.starts_with(char::is_whitespace) {
        acc.push_str(segment);
    } else {
        acc.push(' ');
        acc.push_str(segment);
    }
}

/* --------------------------------- tests --------------------------------- */

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(format: LiveFormat, base_url: String) -> ProviderConfig {
        ProviderConfig {
            id: "test".into(),
            label: "Test provider".into(),
            kind: wren_core::ProviderKind::RemoteApi,
            base_url,
            api_key: Some("test-key".into()),
            model: "test-model".into(),
            sends_audio_externally: true,
            live_format: Some(format),
            batch_model: None,
            live_url: None,
        }
    }

    #[test]
    fn openai_protocol_builds_session_and_appends_deltas() {
        let session = SessionConfig {
            format: LiveFormat::OpenAiRealtime,
            provider_id: "test".into(),
            model: "gpt-live-transcribe".into(),
            language: Some("pt".into()),
            prompt: None,
            base_url: "https://api.openai.com/v1".into(),
            live_url: None,
            api_key: Some("k".into()),
        };
        let mut proto = Protocol::new(LiveFormat::OpenAiRealtime);
        let initial = proto.initial_messages(&session);
        assert_eq!(initial.len(), 1);
        let Message::Text(text) = &initial[0] else {
            panic!("text expected")
        };
        let value: Value = serde_json::from_str(text).unwrap();
        assert_eq!(value["type"], "session.update");
        assert_eq!(value["session"]["type"], "transcription");
        assert_eq!(value["session"]["audio"]["input"]["format"]["rate"], 24000);
        assert_eq!(
            value["session"]["audio"]["input"]["transcription"]["model"],
            "gpt-live-transcribe"
        );
        assert_eq!(
            value["session"]["audio"]["input"]["transcription"]["language"],
            "pt"
        );

        let mut state = TextState {
            finalize_requested: true,
            ..Default::default()
        };
        proto
            .on_text(
                r#"{"type":"conversation.item.input_audio_transcription.delta","delta":" Olá"}"#,
                &mut state,
            )
            .unwrap();
        assert_eq!(state.committed, "");
        assert_eq!(state.tentative, " Olá");
        proto
            .on_text(
                r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":" Olá mundo."}"#,
                &mut state,
            )
            .unwrap();
        assert!(state.done);
        assert_eq!(proto.result_text(&state), "Olá mundo.");
    }

    #[test]
    fn deepgram_partials_and_finalize_marker() {
        let mut proto = Protocol::new(LiveFormat::Deepgram);
        let mut state = TextState::default();
        proto
            .on_text(
                r#"{"type":"Results","is_final":false,"channel":{"alternatives":[{"transcript":"olá"}]}}"#,
                &mut state,
            )
            .unwrap();
        assert_eq!(state.tentative, "olá");
        proto
            .on_text(
                r#"{"type":"Results","is_final":true,"channel":{"alternatives":[{"transcript":"olá mundo"}]}}"#,
                &mut state,
            )
            .unwrap();
        assert_eq!(state.committed, "olá mundo");
        assert_eq!(state.tentative, "");
        state.finalize_requested = true;
        proto
            .on_text(
                r#"{"type":"Results","is_final":true,"from_finalize":true,"channel":{"alternatives":[{"transcript":""}]}}"#,
                &mut state,
            )
            .unwrap();
        assert!(state.done);
        assert_eq!(proto.result_text(&state), "olá mundo");
    }

    #[test]
    fn elevenlabs_committed_segments_accumulate() {
        let mut proto = Protocol::new(LiveFormat::ElevenLabs);
        let mut state = TextState::default();
        proto
            .on_text(
                r#"{"message_type":"partial_transcript","text":"pri"}"#,
                &mut state,
            )
            .unwrap();
        assert_eq!(state.tentative, "pri");
        proto
            .on_text(
                r#"{"message_type":"committed_transcript","text":"primeira"}"#,
                &mut state,
            )
            .unwrap();
        assert_eq!(state.committed, "primeira");
        assert_eq!(state.tentative, "");
        proto
            .on_text(
                r#"{"message_type":"committed_transcript","text":"segunda"}"#,
                &mut state,
            )
            .unwrap();
        assert_eq!(state.committed, "primeira segunda");
        state.finalize_requested = true;
        proto
            .on_text(
                r#"{"message_type":"committed_transcript","text":"fim"}"#,
                &mut state,
            )
            .unwrap();
        assert!(state.done);
    }

    #[test]
    fn soniox_final_tokens_are_append_only_and_tentative_replaced() {
        let mut proto = Protocol::new(LiveFormat::Soniox);
        let mut state = TextState::default();
        proto
            .on_text(
                r#"{"tokens":[{"text":"Olá","is_final":true},{"text":" ","is_final":true},{"text":"mu","is_final":false}]}"#,
                &mut state,
            )
            .unwrap();
        assert_eq!(state.committed, "Olá ");
        assert_eq!(state.tentative, "mu");
        proto
            .on_text(
                r#"{"tokens":[{"text":"mundo","is_final":false}]}"#,
                &mut state,
            )
            .unwrap();
        assert_eq!(state.tentative, "mundo");
        proto
            .on_text(
                r#"{"tokens":[{"text":"mundo","is_final":true}],"finished":true}"#,
                &mut state,
            )
            .unwrap();
        assert!(state.done);
        assert_eq!(proto.result_text(&state), "Olá mundo");
    }

    #[test]
    fn build_request_uses_protocol_auth_and_urls() {
        let mut session = SessionConfig {
            format: LiveFormat::OpenAiRealtime,
            provider_id: "test".into(),
            model: "gpt-live-transcribe".into(),
            language: Some("pt".into()),
            prompt: None,
            base_url: "https://api.openai.com/v1".into(),
            live_url: None,
            api_key: Some("secret".into()),
        };
        let request = build_request(&session).unwrap();
        assert_eq!(
            request.uri().to_string(),
            "wss://api.openai.com/v1/realtime?intent=transcription"
        );
        assert_eq!(
            request.headers().get("Authorization").unwrap(),
            "Bearer secret"
        );
        assert!(request
            .headers()
            .get("Authorization")
            .unwrap()
            .is_sensitive());

        session.format = LiveFormat::Deepgram;
        session.base_url = "https://api.deepgram.com".into();
        let request = build_request(&session).unwrap();
        let uri = request.uri().to_string();
        assert!(uri.starts_with("wss://api.deepgram.com/v1/listen?"));
        assert!(uri.contains("interim_results=true"));
        assert!(uri.contains("language=pt"));
        assert_eq!(
            request.headers().get("Authorization").unwrap(),
            "Token secret"
        );

        session.format = LiveFormat::ElevenLabs;
        session.base_url = "https://api.elevenlabs.io".into();
        let request = build_request(&session).unwrap();
        let el_uri = request.uri().to_string();
        assert!(el_uri.contains("/v1/speech-to-text/realtime?"));
        assert!(el_uri.contains("audio_format=pcm_16000"));
        assert!(el_uri.contains("commit_strategy=manual"));
        assert!(el_uri.contains("language_code=pt"));
        assert_eq!(request.headers().get("xi-api-key").unwrap(), "secret");

        session.format = LiveFormat::Soniox;
        session.base_url = "https://api.soniox.com".into();
        session.live_url = None;
        let request = build_request(&session).unwrap();
        assert_eq!(
            request.uri().to_string(),
            "wss://stt-rt.soniox.com/transcribe-websocket"
        );
    }

    #[test]
    fn capability_and_cost_estimate() {
        let transcriber =
            RemoteLiveTranscriber::new(cfg(LiveFormat::Soniox, "https://api.soniox.com".into()))
                .unwrap();
        let caps = transcriber.capabilities();
        assert!(caps.live);
        assert!(caps.sends_audio_externally);
        assert!(caps.requires_credential);
        let cost = transcriber.estimated_cost_usd(3_600_000).unwrap();
        assert!((cost - 0.12).abs() < 1e-9);
    }

    #[test]
    fn start_stream_without_key_fails_early() {
        let mut config = cfg(LiveFormat::Deepgram, "https://api.deepgram.com".into());
        config.api_key = None;
        let transcriber = RemoteLiveTranscriber::new(config).unwrap();
        let err = transcriber
            .start_stream(&TranscriptionOptions::default())
            .err()
            .expect("missing key must fail");
        assert!(err.to_string().contains("API key"));
    }

    /* ---- end-to-end over a local WebSocket server ---- */

    use std::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::WebSocketStream;

    type ServerResult = Result<(), String>;
    type BoxFuture<'a> =
        std::pin::Pin<Box<dyn std::future::Future<Output = ServerResult> + Send + 'a>>;
    type Handler = for<'a> fn(&'a mut WebSocketStream<tokio::net::TcpStream>) -> BoxFuture<'a>;

    /// Accepts one local WebSocket connection and runs `handler` on it on its
    /// own runtime thread; returns the port and the handler's outcome.
    fn spawn_mock_ws(handler: Handler) -> (u16, mpsc::Receiver<ServerResult>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result: ServerResult = (|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                rt.block_on(async move {
                    let listener =
                        tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
                    let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
                    let mut ws = accept_async(stream).await.map_err(|e| e.to_string())?;
                    handler(&mut ws).await
                })
            })();
            let _ = tx.send(result);
        });
        (port, rx)
    }

    async fn next_text(ws: &mut WebSocketStream<tokio::net::TcpStream>) -> Result<String, String> {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => return Ok(text.to_string()),
                Some(Ok(Message::Binary(_))) | Some(Ok(Message::Ping(_))) => continue,
                Some(Ok(Message::Close(_))) | None => return Err("closed early".into()),
                Some(Ok(_)) => continue,
                Some(Err(err)) => return Err(err.to_string()),
            }
        }
    }

    fn openai_server(
        ws: &mut WebSocketStream<tokio::net::TcpStream>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ServerResult> + Send + '_>> {
        Box::pin(async move {
            let config: Value =
                serde_json::from_str(&next_text(ws).await?).map_err(|e| e.to_string())?;
            if config["type"] != "session.update" {
                return Err(format!("expected session.update, got {config}"));
            }
            let mut saw_audio = false;
            loop {
                let text = next_text(ws).await?;
                let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                match value["type"].as_str() {
                    Some("input_audio_buffer.append") => {
                        let audio = value["audio"].as_str().unwrap_or_default();
                        if !B64.decode(audio).map(|b| !b.is_empty()).unwrap_or(false) {
                            return Err("empty audio in append".into());
                        }
                        saw_audio = true;
                    }
                    Some("input_audio_buffer.commit") => {
                        if !saw_audio {
                            return Err("commit before audio".into());
                        }
                        ws.send(Message::Text(
                            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":" Olá"}"#.into(),
                        )).await.map_err(|e| e.to_string())?;
                        ws.send(Message::Text(
                            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"olá mundo"}"#.into(),
                        )).await.map_err(|e| e.to_string())?;
                        return Ok(());
                    }
                    _ => {}
                }
            }
        })
    }

    fn deepgram_server(
        ws: &mut WebSocketStream<tokio::net::TcpStream>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ServerResult> + Send + '_>> {
        Box::pin(async move {
            let mut saw_audio = false;
            loop {
                match ws.next().await {
                    Some(Ok(Message::Binary(bytes))) if !bytes.is_empty() => {
                        saw_audio = true;
                        ws.send(Message::Text(
                            r#"{"type":"Results","is_final":false,"channel":{"alternatives":[{"transcript":"olá"}]}}"#.into(),
                        )).await.map_err(|e| e.to_string())?;
                    }
                    Some(Ok(Message::Text(text))) => {
                        let value: Value =
                            serde_json::from_str(&text).map_err(|e| e.to_string())?;
                        if value["type"] == "Finalize" {
                            if !saw_audio {
                                return Err("finalize before audio".into());
                            }
                            ws.send(Message::Text(
                                r#"{"type":"Results","is_final":true,"channel":{"alternatives":[{"transcript":"olá mundo"}]}}"#.into(),
                            )).await.map_err(|e| e.to_string())?;
                            ws.send(Message::Text(
                                r#"{"type":"Results","is_final":true,"from_finalize":true,"channel":{"alternatives":[{"transcript":""}]}}"#.into(),
                            )).await.map_err(|e| e.to_string())?;
                            return Ok(());
                        }
                    }
                    Some(Ok(Message::Ping(_))) => {}
                    _ => return Err("unexpected message/close".into()),
                }
            }
        })
    }

    fn elevenlabs_server(
        ws: &mut WebSocketStream<tokio::net::TcpStream>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ServerResult> + Send + '_>> {
        Box::pin(async move {
            ws.send(Message::Text(
                r#"{"message_type":"session_started"}"#.into(),
            ))
            .await
            .map_err(|e| e.to_string())?;
            let mut saw_audio = false;
            loop {
                let text = next_text(ws).await?;
                let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                if value["message_type"] != "input_audio_chunk" {
                    continue;
                }
                if value["commit"].as_bool() == Some(true) {
                    if !saw_audio {
                        return Err("commit before audio".into());
                    }
                    ws.send(Message::Text(
                        r#"{"message_type":"committed_transcript","text":"olá mundo"}"#.into(),
                    ))
                    .await
                    .map_err(|e| e.to_string())?;
                    return Ok(());
                }
                let bytes = B64
                    .decode(value["audio_base_64"].as_str().unwrap_or_default())
                    .map_err(|e| e.to_string())?;
                if !bytes.is_empty() {
                    saw_audio = true;
                    ws.send(Message::Text(
                        r#"{"message_type":"partial_transcript","text":"olá"}"#.into(),
                    ))
                    .await
                    .map_err(|e| e.to_string())?;
                }
            }
        })
    }

    fn soniox_server(
        ws: &mut WebSocketStream<tokio::net::TcpStream>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ServerResult> + Send + '_>> {
        Box::pin(async move {
            let config = next_text(ws).await?;
            let value: Value = serde_json::from_str(&config).map_err(|e| e.to_string())?;
            if value["audio_format"] != "pcm_s16le" || value["sample_rate"] != 16000 {
                return Err(format!("unexpected Soniox config: {value}"));
            }
            let mut saw_audio = false;
            loop {
                match ws.next().await {
                    Some(Ok(Message::Binary(bytes))) if !bytes.is_empty() => {
                        saw_audio = true;
                        ws.send(Message::Text(
                            r#"{"tokens":[{"text":"olá","is_final":false}]}"#.into(),
                        ))
                        .await
                        .map_err(|e| e.to_string())?;
                    }
                    Some(Ok(Message::Text(text))) if text.is_empty() => {
                        if !saw_audio {
                            return Err("finished before audio".into());
                        }
                        ws.send(Message::Text(
                            r#"{"tokens":[{"text":"olá mundo","is_final":true}],"finished":true}"#
                                .into(),
                        ))
                        .await
                        .map_err(|e| e.to_string())?;
                        return Ok(());
                    }
                    Some(Ok(Message::Ping(_))) => {}
                    _ => return Err("unexpected message/close".into()),
                }
            }
        })
    }

    fn roundtrip(format: LiveFormat, handler: Handler) {
        let (port, server_rx) = spawn_mock_ws(handler);
        let mut config = cfg(format, format!("http://127.0.0.1:{port}"));
        if format == LiveFormat::Soniox {
            config.live_url = Some(format!("ws://127.0.0.1:{port}/transcribe-websocket"));
        }
        let transcriber = RemoteLiveTranscriber::new(config).unwrap();
        let options = TranscriptionOptions {
            language: Some("pt".into()),
            prompt: None,
        };
        let stream = transcriber.start_stream(&options).unwrap();
        stream.feed(&vec![0i16; 1600]);
        let transcript = stream.finalize().unwrap();
        assert_eq!(transcript.text, "olá mundo");
        let partial = stream.partial();
        assert_eq!(partial.committed, "olá mundo");
        assert_eq!(partial.tentative, "");
        server_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("mock server did not finish")
            .unwrap();
    }

    #[test]
    fn openai_live_roundtrip() {
        roundtrip(LiveFormat::OpenAiRealtime, openai_server);
    }

    #[test]
    fn deepgram_live_roundtrip() {
        roundtrip(LiveFormat::Deepgram, deepgram_server);
    }

    #[test]
    fn elevenlabs_live_roundtrip() {
        roundtrip(LiveFormat::ElevenLabs, elevenlabs_server);
    }

    #[test]
    fn soniox_live_roundtrip() {
        roundtrip(LiveFormat::Soniox, soniox_server);
    }

    #[test]
    fn cancel_closes_the_session_and_finalize_fails() {
        let (port, _server_rx) = spawn_mock_ws(|ws| {
            Box::pin(async move {
                let _ = ws.next().await;
                // Hold the socket until the client cancels/closes.
                while let Some(Ok(msg)) = ws.next().await {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                }
                Ok(())
            })
        });
        let config = cfg(LiveFormat::Deepgram, format!("http://127.0.0.1:{port}"));
        let transcriber = RemoteLiveTranscriber::new(config).unwrap();
        let stream = transcriber
            .start_stream(&TranscriptionOptions::default())
            .unwrap();
        stream.feed(&[1i16; 1600]);
        stream.cancel();
        // feed after cancel is a no-op and finalize errors cleanly.
        stream.feed(&[2i16; 1600]);
        let err = match stream.finalize() {
            Err(err) => err,
            Ok(_) => panic!("cancelled stream must fail"),
        };
        assert!(err.to_string().contains("cancel"), "got {err}");
    }

    #[test]
    fn provider_closing_early_makes_finalize_error() {
        let (port, _server_rx) = spawn_mock_ws(|ws| {
            Box::pin(async move {
                let _ = ws.next().await;
                let _ = ws.close(None).await;
                Ok(())
            })
        });
        let config = cfg(LiveFormat::Deepgram, format!("http://127.0.0.1:{port}"));
        let transcriber = RemoteLiveTranscriber::new(config).unwrap();
        let stream = transcriber
            .start_stream(&TranscriptionOptions::default())
            .unwrap();
        stream.feed(&[10i16; 1600]);
        let err = match stream.finalize() {
            Err(err) => err,
            Ok(_) => panic!("closed session must error"),
        };
        assert!(
            err.to_string().contains("closed") || err.to_string().contains("ended"),
            "got {err}"
        );
    }

    #[test]
    fn finalize_with_no_audio_returns_empty_without_error() {
        let (port, _server_rx) = spawn_mock_ws(|ws| {
            Box::pin(async move {
                while let Some(Ok(msg)) = ws.next().await {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                }
                Ok(())
            })
        });
        let config = cfg(LiveFormat::Deepgram, format!("http://127.0.0.1:{port}"));
        let transcriber = RemoteLiveTranscriber::new(config).unwrap();
        let stream = transcriber
            .start_stream(&TranscriptionOptions::default())
            .unwrap();
        let transcript = stream.finalize().unwrap();
        assert!(transcript.text.is_empty());
    }

    #[test]
    fn batch_deepgram_parses_batch_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let mut request = Vec::new();
            // Read headers + body (Content-Length is small).
            loop {
                let n = std::io::Read::read(&mut socket, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request);
                if let Some(idx) = text.find("\r\n\r\n") {
                    let head = &text[..idx];
                    let len = head
                        .lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if request.len() >= idx + 4 + len {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&request).to_string();
            let body =
                r#"{"results":{"channels":[{"alternatives":[{"transcript":"olá mundo"}]}]}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            std::io::Write::write_all(&mut socket, response.as_bytes()).unwrap();
            let _ = tx.send(text);
        });
        let config = cfg(LiveFormat::Deepgram, format!("http://127.0.0.1:{port}"));
        let transcriber = RemoteLiveTranscriber::new(config).unwrap();
        let clip = AudioClip {
            samples: vec![0i16; 1600],
            sample_rate: 16000,
            duration_ms: 100,
        };
        let transcript = transcriber
            .transcribe(&clip, &TranscriptionOptions::default())
            .unwrap();
        assert_eq!(transcript.text, "olá mundo");
        let request = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(request.starts_with("POST /v1/listen?model=test-model&smart_format=true"));
        assert!(request
            .to_lowercase()
            .contains("authorization: token test-key"));
        assert!(request.to_lowercase().contains("content-type: audio/flac"));
    }

    #[test]
    fn append_segment_spacing() {
        let mut acc = String::from("olá");
        append_segment(&mut acc, "mundo");
        assert_eq!(acc, "olá mundo");
        append_segment(&mut acc, " novo");
        assert_eq!(acc, "olá mundo novo");
        append_segment(&mut acc, "");
        assert_eq!(acc, "olá mundo novo");
    }
}
