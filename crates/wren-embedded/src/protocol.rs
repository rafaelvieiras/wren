//! IPC protocol between the app (parent) and the transcription worker (child
//! subprocess). See `docs/architecture/embedded-engine.md` §IPC Protocol.
//!
//! - Invocation: `current_exe __wren-transcribe-worker <MODEL_DIR>`.
//! - Transport: **newline-delimited JSON**, one frame per line, in both
//!   directions. The worker stays alive across sessions (keep-warm pool), so
//!   the protocol carries session boundaries (`begin` … `finalize`/`cancel`)
//!   instead of EOF-terminated audio.
//! - Audio travels in `feed` frames as base64 of raw **PCM i16 mono 16 kHz
//!   little-endian** (32 KB/s of audio → ~43 KB/s on the pipe; the envelope is
//!   negligible and the channel stays inspectable in logs).
//! - Diagnostics go to **stderr**; stdout carries only protocol frames.
//!
//! The parent starts a worker (it loads the model and emits [`WorkerEvent::Ready`]),
//! then drives one session at a time:
//!
//! ```text
//! parent → worker: {"type":"begin","mode":"stream","language":"pt"}
//! worker → parent: {"type":"started"}
//! parent → worker: {"type":"feed","pcm":"<base64 i16 LE>"}      (N times)
//! worker → parent: {"type":"progress","full":"…","committed":"…","tentative":"…","audio_committed_ms":…}
//! parent → worker: {"type":"finalize"}
//! worker → parent: {"type":"result","text":"…","language":null,"load_ms":…,"infer_ms":…}
//! ```
//!
//! Any failure inside a session becomes `{"type":"error","message":"…"}`; the
//! worker drops that session and goes back to idle (it is still warm). A
//! batch session (`"mode":"batch"`) follows the same shape but only answers
//! `started` … `result` (no progress frames).

use base64::Engine as _;
use serde::{Deserialize, Serialize};

/// Marker for the worker's hidden subcommand (it is `args[1]`; `args[2]` is the MODEL_DIR).
pub const WORKER_SUBCOMMAND: &str = "__wren-transcribe-worker";

/// Feed size the parent accumulates before writing a `feed` frame: 100 ms at
/// 16 kHz — the chunking the streaming engine was measured with.
pub const FEED_CHUNK_SAMPLES: usize = 16_000 / 10;

/// The JSON line the worker emits for a finished session (batch or stream).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerResult {
    pub text: String,
    pub language: Option<String>,
    /// Time the worker spent loading the model at process start.
    pub load_ms: u64,
    /// Engine time for this session (batch run, or feed + finalize for a stream).
    pub infer_ms: u64,
}

/// Which engine path a session uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// One `run()` over all audio at `finalize` (batch-only models and the
    /// floor behind a failed live stream).
    Batch,
    /// Cache-aware streaming: `feed` decodes while the user speaks; `finalize`
    /// pays only the tail.
    Stream,
}

/// Parent → worker frames.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerCommand {
    Begin {
        mode: SessionMode,
        /// ISO code hint ("pt", "pt-BR", …); absent/empty = autodetect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        /// Context hint, when the model supports it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    /// A chunk of canonical PCM (base64 of i16 LE mono 16 kHz).
    Feed { pcm: String },
    /// Ends the session and asks for the final result.
    Finalize,
    /// Aborts the active session (the worker answers `cancelled` and stays warm).
    Cancel,
}

/// Worker → parent frames.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// The model is loaded and the worker is ready for a `begin`.
    Ready { load_ms: u64 },
    /// A `begin` was accepted and the session is active.
    Started,
    /// Latest text view of the active stream. `full` is the engine's whole
    /// hypothesis (the parent computes the stable committed prefix from its
    /// revisions); the other fields are the engine's own view.
    Progress {
        full: String,
        committed: String,
        tentative: String,
        audio_committed_ms: u64,
    },
    /// The session finished.
    Result(WorkerResult),
    /// A `cancel` was honored; the worker is idle again.
    Cancelled,
    /// The session (or the worker's startup) failed; the worker is idle again
    /// unless it also exits.
    Error { message: String },
}

/// Encodes canonical PCM as the base64 payload of a `feed` frame.
pub fn encode_pcm(samples: &[i16]) -> String {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Decodes a `feed` payload back into canonical PCM.
pub fn decode_pcm(payload: &str) -> Result<Vec<i16>, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|e| format!("invalid base64 in feed frame: {e}"))?;
    if bytes.len() % 2 != 0 {
        return Err(format!(
            "odd byte length in feed frame ({} bytes) — PCM i16 needs pairs",
            bytes.len()
        ));
    }
    Ok(bytes
        .chunks(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_result_round_trips_in_one_line() {
        let result = WorkerResult {
            text: "hello world".to_string(),
            language: Some("pt".to_string()),
            load_ms: 1200,
            infer_ms: 340,
        };
        let line = serde_json::to_string(&result).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(serde_json::from_str::<WorkerResult>(&line).unwrap(), result);
    }

    #[test]
    fn commands_and_events_are_single_line_tagged_json() {
        let frames = [
            serde_json::to_string(&WorkerCommand::Begin {
                mode: SessionMode::Stream,
                language: Some("pt".into()),
                prompt: None,
            })
            .unwrap(),
            serde_json::to_string(&WorkerCommand::Begin {
                mode: SessionMode::Batch,
                language: None,
                prompt: None,
            })
            .unwrap(),
            serde_json::to_string(&WorkerCommand::Feed { pcm: "AAAA".into() }).unwrap(),
            serde_json::to_string(&WorkerCommand::Finalize).unwrap(),
            serde_json::to_string(&WorkerCommand::Cancel).unwrap(),
        ];
        assert_eq!(
            frames[0],
            r#"{"type":"begin","mode":"stream","language":"pt"}"#
        );
        assert_eq!(frames[1], r#"{"type":"begin","mode":"batch"}"#);
        assert_eq!(frames[2], r#"{"type":"feed","pcm":"AAAA"}"#);
        assert_eq!(frames[3], r#"{"type":"finalize"}"#);
        assert_eq!(frames[4], r#"{"type":"cancel"}"#);
        for frame in &frames {
            assert!(!frame.contains('\n'));
            let _: WorkerCommand = serde_json::from_str(frame).unwrap();
        }

        let events = [
            WorkerEvent::Ready { load_ms: 410 },
            WorkerEvent::Started,
            WorkerEvent::Progress {
                full: "Olá mundo".into(),
                committed: String::new(),
                tentative: "Olá".into(),
                audio_committed_ms: 480,
            },
            WorkerEvent::Result(WorkerResult {
                text: "Olá mundo".into(),
                language: Some("pt".into()),
                load_ms: 410,
                infer_ms: 90,
            }),
            WorkerEvent::Cancelled,
            WorkerEvent::Error {
                message: "boom".into(),
            },
        ];
        for event in &events {
            let line = serde_json::to_string(event).unwrap();
            assert!(!line.contains('\n'));
            let back: WorkerEvent = serde_json::from_str(&line).unwrap();
            assert_eq!(&back, event);
        }
        assert!(serde_json::to_string(&events[3])
            .unwrap()
            .starts_with(r#"{"type":"result","text":"Olá mundo""#));
    }

    #[test]
    fn pcm_round_trips_through_base64() {
        let samples: Vec<i16> = vec![0, 1, -1, i16::MIN, i16::MAX, 1234, -4321];
        let payload = encode_pcm(&samples);
        assert!(!payload.contains('\n'));
        assert_eq!(decode_pcm(&payload).unwrap(), samples);
    }

    #[test]
    fn pcm_rejects_malformed_payloads() {
        assert!(decode_pcm("not base64!!").is_err());
        // "AA==" is one byte — an i16 needs pairs.
        assert!(decode_pcm("AA==").is_err());
    }
}
