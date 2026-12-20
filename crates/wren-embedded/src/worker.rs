//! The transcription worker (**child** side): runs in the disposable subprocess,
//! loads the model once and serves sessions over the framed IPC until its
//! stdin closes (or the parent stops it). It is the only place that links
//! `transcribe-cpp` (under the `inference` feature). See
//! `docs/architecture/embedded-engine.md` and the IPC contract in
//! [`crate::protocol`].
//!
//! The worker stays **warm** across sessions: the parent keeps it alive for an
//! idle timeout, so consecutive dictations (and the first word of a live
//! stream) do not pay the model load (0.4–0.7 s measured with the GGUF engine).

use std::process::ExitCode;

use crate::protocol::WORKER_SUBCOMMAND;

/// If `args` (typically `std::env::args().collect()`) indicate the worker
/// subcommand, runs the worker loop and returns the exit code. The app calls
/// this **very early in `main`**, before bringing up Tauri. Returns `None` when
/// it is not a worker invocation (the app continues its normal flow).
pub fn run_if_worker(args: &[String]) -> Option<ExitCode> {
    if args.get(1).map(String::as_str) != Some(WORKER_SUBCOMMAND) {
        return None;
    }
    #[cfg(feature = "inference")]
    {
        let model_dir = args.get(2).cloned().unwrap_or_default();
        Some(run_worker(&model_dir))
    }
    #[cfg(not(feature = "inference"))]
    {
        eprintln!("wren: the transcription worker requires a build with the `inference` feature");
        Some(ExitCode::FAILURE)
    }
}

#[cfg(feature = "inference")]
mod engine {
    use std::io::{BufRead, BufReader, StdinLock, StdoutLock, Write};
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::time::Instant;

    use transcribe_cpp::{
        CommitPolicy, Model, ModelOptions, ParakeetStreamOptions, RunOptions, StreamExtension,
        StreamOptions,
    };

    use crate::protocol::{decode_pcm, SessionMode, WorkerCommand, WorkerEvent, WorkerResult};

    /// Streaming lookahead (`att_context_right` = 6 → ~480 ms): the measured
    /// sweet spot — keeps batch-level WER at RTF ~0.15 and `finalize` 60–160 ms
    /// (R=0 loses the margin and R=13 commits later; see the streaming spike).
    const STREAM_ATT_CONTEXT_RIGHT: i32 = 6;

    /// Consecutive agreeing `full` revisions before the parent may commit a
    /// prefix (the library's own default for stable-prefix policies).
    const STREAM_AGREEMENT_N: u32 = 3;

    struct SessionOptions {
        /// Already resolved against the model's advertised languages.
        language: Option<String>,
        prompt: Option<String>,
    }

    pub fn run_worker(model_dir: &str) -> ExitCode {
        match serve(model_dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("wren-worker: {err}");
                ExitCode::FAILURE
            }
        }
    }

    /// Writes one event frame to stdout (the ONLY stdout traffic).
    fn emit(out: &mut StdoutLock<'_>, event: &WorkerEvent) -> Result<(), String> {
        let mut line = serde_json::to_string(event)
            .map_err(|e| format!("failed to serialize a worker event: {e}"))?;
        line.push('\n');
        out.write_all(line.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| format!("failed to write a worker event: {e}"))
    }

    /// The worker loads the single `.gguf` file inside `model_dir` (the catalog
    /// downloads exactly one file per model).
    fn model_file(model_dir: &str) -> Result<PathBuf, String> {
        if model_dir.is_empty() {
            return Err("MODEL_DIR missing in the worker invocation".to_string());
        }
        let dir = Path::new(model_dir);
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("cannot read model dir {}: {e}", dir.display()))?;
        let mut found: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file() && p.extension().is_some_and(|ext| ext == "gguf"))
            .collect();
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(format!(
                "no .gguf model file in {} (download the model again)",
                dir.display()
            )),
            n => Err(format!(
                "expected one .gguf model file in {}, found {n}",
                dir.display()
            )),
        }
    }

    fn serve(model_dir: &str) -> Result<(), String> {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let stdin = std::io::stdin();
        let mut reader = BufReader::new(stdin.lock());

        let path = model_file(model_dir)?;
        let load_start = Instant::now();
        let model = Model::load_with(&path, &ModelOptions::default())
            .map_err(|e| format!("failed to load the model at {}: {e}", path.display()))?;
        let load_ms = load_start.elapsed().as_millis() as u64;
        let caps = model
            .capabilities()
            .map_err(|e| format!("failed to read the model capabilities: {e}"))?;
        let supports_streaming = caps.supports_streaming;
        let languages = caps.languages;
        emit(&mut out, &WorkerEvent::Ready { load_ms })?;

        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return Ok(()), // parent closed stdin: exit
                Ok(_) => {}
                Err(e) => return Err(format!("failed to read a command frame: {e}")),
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let command: WorkerCommand = match serde_json::from_str(trimmed) {
                Ok(c) => c,
                Err(e) => {
                    emit(
                        &mut out,
                        &WorkerEvent::Error {
                            message: format!("invalid command frame: {e}"),
                        },
                    )?;
                    continue;
                }
            };
            match command {
                WorkerCommand::Begin {
                    mode,
                    language,
                    prompt,
                } => {
                    let opts = SessionOptions {
                        language: resolve_language(language.as_deref(), &languages),
                        prompt: prompt.filter(|p| !p.trim().is_empty()),
                    };
                    match mode {
                        SessionMode::Batch => {
                            batch_session(&model, &mut reader, &mut out, &opts, load_ms)?;
                        }
                        SessionMode::Stream => {
                            if !supports_streaming {
                                emit(
                                    &mut out,
                                    &WorkerEvent::Error {
                                        message:
                                            "this model does not support live streaming; use batch"
                                                .to_string(),
                                    },
                                )?;
                                continue;
                            }
                            stream_session(&model, &mut reader, &mut out, &opts, load_ms)?;
                        }
                    }
                }
                other => {
                    emit(
                        &mut out,
                        &WorkerEvent::Error {
                            message: format!("command outside a session: {other:?}"),
                        },
                    )?;
                }
            }
        }
    }

    /// Maps Wren's language hint ("pt", "pt-BR", "auto") to a code the model
    /// advertises. Models like Nemotron list locales (`pt-BR`); batch models
    /// list short codes (`pt`). An unknown code is passed through so the
    /// engine can report it.
    fn resolve_language(hint: Option<&str>, languages: &[String]) -> Option<String> {
        let hint = hint?.trim();
        if hint.is_empty() || hint.eq_ignore_ascii_case("auto") {
            return None;
        }
        if languages.iter().any(|l| l.eq_ignore_ascii_case(hint)) {
            return Some(hint.to_string());
        }
        let primary = hint.split(['-', '_']).next().unwrap_or(hint);
        languages
            .iter()
            .find(|l| {
                l.split(['-', '_'])
                    .next()
                    .is_some_and(|p| p.eq_ignore_ascii_case(primary))
            })
            .cloned()
            .or_else(|| Some(hint.to_string()))
    }

    fn run_options(opts: &SessionOptions) -> RunOptions {
        RunOptions {
            language: opts.language.clone(),
            prompt: opts.prompt.clone(),
            ..Default::default()
        }
    }

    fn stream_options(model: &Model) -> StreamOptions {
        let mut options = StreamOptions {
            commit_policy: CommitPolicy::Auto,
            stable_prefix_agreement_n: STREAM_AGREEMENT_N,
            family: None,
        };
        if model.arch().eq_ignore_ascii_case("parakeet") {
            options.family = Some(StreamExtension::ParakeetStream(ParakeetStreamOptions {
                att_context_right: Some(STREAM_ATT_CONTEXT_RIGHT),
            }));
        }
        options
    }

    fn to_f32(samples: &[i16]) -> Vec<f32> {
        samples.iter().map(|&s| s as f32 / 32768.0).collect()
    }

    fn parse_command(line: &str) -> Result<WorkerCommand, String> {
        serde_json::from_str(line).map_err(|e| format!("invalid command frame: {e}"))
    }

    /// Emits `error` and drains queued commands up to the session's end
    /// (`finalize`/`cancel`) so the parent's remaining feed frames never pile up
    /// in the pipe. The worker stays alive and warm.
    fn fail_session(
        reader: &mut BufReader<StdinLock<'_>>,
        out: &mut StdoutLock<'_>,
        message: String,
    ) -> Result<(), String> {
        emit(out, &WorkerEvent::Error { message })?;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return Ok(()),
                Ok(_) => {
                    if let Ok(WorkerCommand::Finalize | WorkerCommand::Cancel) =
                        parse_command(line.trim())
                    {
                        return Ok(());
                    }
                }
                Err(_) => return Ok(()),
            }
        }
    }

    /// Batch session: accumulates PCM until `finalize`, then one `session.run`.
    fn batch_session(
        model: &Model,
        reader: &mut BufReader<StdinLock<'_>>,
        out: &mut StdoutLock<'_>,
        opts: &SessionOptions,
        load_ms: u64,
    ) -> Result<(), String> {
        emit(out, &WorkerEvent::Started)?;
        let mut pcm: Vec<i16> = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(format!("failed to read a command frame: {e}")),
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let command = match parse_command(trimmed) {
                Ok(c) => c,
                Err(e) => return fail_session(reader, out, e),
            };
            match command {
                WorkerCommand::Feed { pcm: payload } => match decode_pcm(&payload) {
                    Ok(samples) => pcm.extend_from_slice(&samples),
                    Err(e) => return fail_session(reader, out, e),
                },
                WorkerCommand::Finalize => {
                    if pcm.is_empty() {
                        return emit(
                            out,
                            &WorkerEvent::Result(WorkerResult {
                                text: String::new(),
                                language: opts.language.clone(),
                                load_ms,
                                infer_ms: 0,
                            }),
                        );
                    }
                    let started = Instant::now();
                    let result = (|| -> Result<(String, Option<String>), String> {
                        let samples = to_f32(&pcm);
                        let mut session = model
                            .session()
                            .map_err(|e| format!("failed to open a session: {e}"))?;
                        let transcript = session
                            .run(&samples, &run_options(opts))
                            .map_err(|e| format!("batch inference failed: {e}"))?;
                        Ok((
                            transcript.text.trim().to_string(),
                            transcript.language.clone(),
                        ))
                    })();
                    let infer_ms = started.elapsed().as_millis() as u64;
                    return match result {
                        Ok((text, detected)) => emit(
                            out,
                            &WorkerEvent::Result(WorkerResult {
                                text,
                                language: detected.or_else(|| opts.language.clone()),
                                load_ms,
                                infer_ms,
                            }),
                        ),
                        Err(message) => emit(out, &WorkerEvent::Error { message }),
                    };
                }
                WorkerCommand::Cancel => {
                    return emit(out, &WorkerEvent::Cancelled);
                }
                WorkerCommand::Begin { .. } => {
                    return fail_session(
                        reader,
                        out,
                        "begin received while a session is already active".to_string(),
                    );
                }
            }
        }
    }

    /// Stream session: owns the engine session/stream locally for the duration
    /// of the session (the stream borrows the session), feeds PCM chunks while
    /// emitting the current text view, and finalizes on `finalize`.
    fn stream_session(
        model: &Model,
        reader: &mut BufReader<StdinLock<'_>>,
        out: &mut StdoutLock<'_>,
        opts: &SessionOptions,
        load_ms: u64,
    ) -> Result<(), String> {
        let mut session = match model.session() {
            Ok(s) => s,
            Err(e) => {
                emit(
                    out,
                    &WorkerEvent::Error {
                        message: format!("failed to open a session: {e}"),
                    },
                )?;
                return Ok(());
            }
        };
        let run_opts = run_options(opts);
        let stream_opts = stream_options(model);
        let mut stream = match session.stream(&run_opts, &stream_opts) {
            Ok(s) => s,
            Err(e) => {
                emit(
                    out,
                    &WorkerEvent::Error {
                        message: format!("failed to open the stream: {e}"),
                    },
                )?;
                return Ok(());
            }
        };
        emit(out, &WorkerEvent::Started)?;

        let mut infer_ms: u64 = 0;
        let mut fed_samples: usize = 0;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(format!("failed to read a command frame: {e}")),
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let command = match parse_command(trimmed) {
                Ok(c) => c,
                Err(e) => return fail_session(reader, out, e),
            };
            match command {
                WorkerCommand::Feed { pcm: payload } => {
                    let samples = match decode_pcm(&payload) {
                        Ok(s) => s,
                        Err(e) => return fail_session(reader, out, e),
                    };
                    let pcm_f32 = to_f32(&samples);
                    let started = Instant::now();
                    let update = stream.feed(&pcm_f32);
                    infer_ms = infer_ms.saturating_add(started.elapsed().as_millis() as u64);
                    fed_samples += samples.len();
                    let update = match update {
                        Ok(u) => u,
                        Err(e) => {
                            return fail_session(reader, out, format!("stream feed failed: {e}"));
                        }
                    };
                    let text = stream.text();
                    emit(
                        out,
                        &WorkerEvent::Progress {
                            full: text.full.trim().to_string(),
                            committed: text.committed.trim().to_string(),
                            tentative: text.tentative.trim().to_string(),
                            audio_committed_ms: update.audio_committed_ms.max(0) as u64,
                        },
                    )?;
                }
                WorkerCommand::Finalize => {
                    if fed_samples == 0 {
                        return emit(
                            out,
                            &WorkerEvent::Result(WorkerResult {
                                text: String::new(),
                                language: opts.language.clone(),
                                load_ms,
                                infer_ms,
                            }),
                        );
                    }
                    let started = Instant::now();
                    let finalized = stream.finalize();
                    infer_ms = infer_ms.saturating_add(started.elapsed().as_millis() as u64);
                    return match finalized {
                        Ok(_) => {
                            let text = stream.text();
                            let full = text.full.trim();
                            let final_text = if full.is_empty() {
                                text.committed.trim().to_string()
                            } else {
                                full.to_string()
                            };
                            let language = stream.snapshot().language;
                            emit(
                                out,
                                &WorkerEvent::Result(WorkerResult {
                                    text: final_text,
                                    language: language.or_else(|| opts.language.clone()),
                                    load_ms,
                                    infer_ms,
                                }),
                            )
                        }
                        Err(e) => emit(
                            out,
                            &WorkerEvent::Error {
                                message: format!("stream finalize failed: {e}"),
                            },
                        ),
                    };
                }
                WorkerCommand::Cancel => {
                    // Releases the compute lease and ends the engine session;
                    // the worker goes back to idle and stays warm.
                    stream.reset();
                    return emit(out, &WorkerEvent::Cancelled);
                }
                WorkerCommand::Begin { .. } => {
                    return fail_session(
                        reader,
                        out,
                        "begin received while a session is already active".to_string(),
                    );
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn resolve_language_matches_exact_and_primary_codes() {
            let locales: Vec<String> = vec!["en-US".into(), "pt-BR".into(), "pt-PT".into()];
            assert_eq!(
                resolve_language(Some("pt-BR"), &locales).as_deref(),
                Some("pt-BR")
            );
            // "pt" is not advertised, but its primary tag is: first match wins.
            assert_eq!(
                resolve_language(Some("pt"), &locales).as_deref(),
                Some("pt-BR")
            );
            assert_eq!(
                resolve_language(Some("pt-PT"), &locales).as_deref(),
                Some("pt-PT")
            );
            let short: Vec<String> = vec!["en".into(), "pt".into()];
            assert_eq!(resolve_language(Some("pt"), &short).as_deref(), Some("pt"));
            assert_eq!(resolve_language(None, &short), None);
            assert_eq!(resolve_language(Some("auto"), &short), None);
            assert_eq!(resolve_language(Some(""), &short), None);
            // Unknown codes pass through so the engine can report them.
            assert_eq!(resolve_language(Some("ja"), &short).as_deref(), Some("ja"));
        }

        #[test]
        fn model_file_requires_exactly_one_gguf() {
            let dir = std::env::temp_dir().join(format!(
                "wren-worker-modelfile-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            assert!(model_file(dir.to_str().unwrap()).is_err(), "empty dir");
            std::fs::write(dir.join("model.gguf"), b"x").unwrap();
            assert_eq!(
                model_file(dir.to_str().unwrap()).unwrap(),
                dir.join("model.gguf")
            );
            std::fs::write(dir.join("second.gguf"), b"x").unwrap();
            assert!(model_file(dir.to_str().unwrap()).is_err(), "two files");
            std::fs::write(dir.join("notes.txt"), b"x").unwrap();
            std::fs::remove_file(dir.join("second.gguf")).unwrap();
            assert_eq!(
                model_file(dir.to_str().unwrap()).unwrap(),
                dir.join("model.gguf"),
                "non-gguf files are ignored"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(feature = "inference")]
use engine::run_worker;
