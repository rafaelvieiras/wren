//! Smoke-test / diagnostics for the embedded transcription worker, without
//! bringing up Tauri. It is the SAME worker entry point the app uses
//! (`run_if_worker`), exposed in a small binary. Compile with the `inference`
//! feature:
//!
//! ```sh
//! cargo build -p wren-embedded --features inference --example worker_cli --release
//! ```
//!
//! The worker speaks newline-delimited JSON on stdin/stdout (see
//! `crates/wren-embedded/src/protocol.rs`): it emits `ready` after loading the
//! model, then serves sessions (`begin` → `feed`* → `finalize`). A quick batch
//! smoke test:
//!
//! ```sh
//! PCM=$(ffmpeg -i audio.wav -f s16le -ar 16000 -ac 1 - | base64 -w0)
//! printf '%s\n' \
//!   '{"type":"begin","mode":"batch","language":"pt"}' \
//!   "{\"type\":\"feed\",\"pcm\":\"$PCM\"}" \
//!   '{"type":"finalize"}' \
//!   | ./target/release/examples/worker_cli __wren-transcribe-worker <model_dir>
//! ```

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match wren_embedded::run_if_worker(&args) {
        Some(code) => code,
        None => {
            eprintln!(
                "usage: worker_cli {} <model_dir>  (JSONL commands on stdin, events on stdout)",
                wren_embedded::WORKER_SUBCOMMAND
            );
            ExitCode::FAILURE
        }
    }
}
