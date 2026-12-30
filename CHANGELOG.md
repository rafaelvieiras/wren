# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.2] - 2026-12-30
### Added
- CI pipeline (`.github/workflows/ci.yml`) on PR/push: repository lints,
  `rustfmt`, `clippy -D warnings`, unit + cross-crate integration tests
  (`crates/wren-integration`), frontend build, and a headless desktop smoke
  test on Xvfb (Settings webview paint check + native overlay guard). macOS
  and Windows compile checks run on every PR, catching platform build breaks
  before a release tag. `scripts/ci.sh` mirrors the Linux job locally.
- `scripts/lint.mjs`: i18n key/interpolation parity and static `t()` usage,
  Tauri IPC command/event contract, version/CHANGELOG/macOS deployment target
  consistency, `wren-core` dependency boundary, and platform-guard lints.
- `WREN_TEST_OVERLAY_MS` diagnostic hook to open the native overlay without a
  microphone/provider (used by the smoke test).

### Fixed
- **X11 client leak per overlay session:** the native overlay asked tao for the
  display handle on every session, and tao opens (and never closes) a new X11
  connection per call. One connection leaked per dictation; after ~256 sessions
  the X server hit MAXCLIENTS and refused every new client, so text delivery
  failed with "could not establish x11 connection". The display handle is now
  captured once per process and reused across sessions.
- **Visual feedback on a software GPU fallback:** the native overlay now
  rejects CPU/software adapters (llvmpipe/lavapipe/SwiftShader/softpipe). These
  adapters accept a surface but do not present frames on X11, so the overlay
  used to exist invisibly while the session ran. When no hardware GPU is
  usable, Wren logs the rejection and removes the window instead of keeping a
  ghost window.

## [0.4.1] - 2026-12-24
### Fixed
- **Linux/NVIDIA (X11):** opening a webview window (Settings) no longer aborts
  with `Could not create GBM EGL display: EGL_NOT_INITIALIZED`. Wren sets
  `WEBKIT_DISABLE_DMABUF_RENDERER=1` before starting Tauri when the NVIDIA driver
  is present on X11 and the user did not set that variable explicitly. This was
  a latent WebKitGTK DMA-BUF issue, not specific to a single feature release.

## [0.4.0] - 2026-12-23
### Added
- **Live dictation** with two sources: the embedded engine now runs on
  `transcribe-cpp` 0.6.0 (CPU default; Parakeet V3 batch and Nemotron 3.5
  Streaming live, GGUF pinned by revision + SHA-256, keep-warm worker) and
  remote WebSocket providers (OpenAI Realtime `gpt-live-transcribe`, Deepgram
  Nova-3, ElevenLabs Scribe realtime, Soniox `stt-rt-v6`) with per-provider
  batch fallback, presets, local cost estimates and live badges in History and
  Diagnostics.
- **Progressive typing** (`progressive_typing`, on by default): with the `Type`
  or `Wtype` delivery method, committed live text is typed into the focused
  window while you speak. Tentative text is never typed; a focus change or a
  shrinking prefix stops progressive typing and falls back to a single delivery.
  The `TextStream` port is append-only, and Diagnostics shows `first_commit_ms`
  and `finish_deliver_ms` (plus a per-commit `Deliver` split).
- New live provider presets (`openai-live`, `deepgram`, `elevenlabs`,
  `soniox`) and provider fields `live_format`, `batch_model`, `live_url`.
- ADRs 0007 (transcribe-cpp streaming engine), 0008 (remote live WebSocket
  adapters) and 0009 (progressive typing); `docs/architecture/text-delivery.md`.

### Changed
- The embedded worker speaks a framed JSONL protocol, keeps the model warm for
  60 s after the last session and no longer links ONNX Runtime, so the
  Windows release workarounds (Developer Mode symlink + `release/build/{examples,deps}`)
  are gone. Linux release builds install `cmake`.
- Provider API keys remain in the OS credential store; live providers show a
  streaming privacy note and skip the OpenAI-compatible `/models` discovery.

### Fixed
- `Cancel` (Escape) ends the live provider stream and the progressive typing
  stream immediately, discarding untyped text and skipping batch fallback when
  the session was already cancelled.
- An empty or failed live finalize falls back to batch exactly once.

## [0.3.1] - 2026-12-07
### Changed
- The installed executable is now `wren` instead of `wren-desktop`, so the
  command matches the package name (`apt install wren` → `wren`). The `.deb`,
  `.AppImage`, `.dmg` and `.exe` files and the app itself are unchanged. Anyone who
  launched it from a terminal or a script, or pinned it in an autostart entry, has to
  use the new name; the desktop entry and the autostart toggle handle it themselves.

## [0.3.0] - 2026-12-07
### Changed
- Provider API keys no longer live in `settings.json`. They are stored in the
  OS credential store — Keychain on macOS, Credential Manager on Windows, Secret
  Service on Linux — and the settings file keeps only `api_key: null`. Existing
  installs migrate on the first load: the key moves to the credential store and
  the file is rewritten without it. Nothing changes in the UI or in how a
  provider is configured.
- When no credential store answers (a session without D-Bus, a container, a
  minimal window manager), keys fall back to `secrets.json` next to
  `settings.json`, created with mode `0600`. The backend in use is logged at
  startup, so the downgrade is visible instead of silent.
- Releases are published, not left as drafts, so the apt repository
  (`apt.rafaelvieiras.com`) can package each version automatically once its
  tag builds. A tag whose build breaks is deleted and re-tagged.
### Added
- Install instructions for Debian and Ubuntu: the `.deb` is served by
  `apt.rafaelvieiras.com`, and `apt` owns the upgrades from then on. The
  package needs glibc 2.39 or newer (Debian 13+, Ubuntu 24.04+).
### Fixed
- The Windows installer builds again. `ort-sys` 2.0.0-rc.12 links the ONNX
  Runtime DLLs into `target/<triple>/release/build` and then into `examples` and
  `deps` subdirectories that nothing creates, aborting with "The system cannot find
  the path specified". The Windows job now creates them and enables Windows
  Developer Mode, so the links can be made. (No change to the app itself.)

## [0.2.0] - 2026-08-27

### Added

- First-run setup wizard (onboarding): engine choice, shortcut, and a quick
  dictation test, re-runnable anytime from Settings → System.
- Advanced settings section with a self-learning GPU backend probe: the
  native recording overlay samples over its first ~6 sessions whether trying
  the GL graphics backend on cold start is actually useful on this machine,
  then skips the wasted attempt once it isn't (saves ~300ms per session on
  affected setups). Self-heals — if skipping GL ever causes the overlay to
  fail to open, it resets the learned state and retries with GL included.
  Cross-platform safe by construction: GL is only ever attempted when the
  primary backend doesn't already provide real transparency, so the learning
  never activates on platforms where it isn't needed.
- Release notes (and the landing page's Windows download CTA) now flag that
  Wren isn't code-signed yet, so Windows SmartScreen / macOS Gatekeeper may
  warn the app is "unrecognized" — with the one-click workaround.

### Fixed

- Native overlay: the recording bubble could visibly stutter under GNOME's
  compositor, which throttles window redraws to 33Hz regardless of the app's
  own frame pacing; switched to a present mode that isn't subject to that
  throttle on Linux.
- Native overlay: the pill-shaped window mask could desync from what was
  actually rendered after a resize, briefly showing a stale half-pill shape.
- Native overlay: a previous session's overlay window could leak (stay
  resident) if a new recording started before the old one finished closing.
- Text delivery (paste): if a synthetic key press failed partway through
  (X11 Unicode input is transient-failure-prone), a held Ctrl/Shift modifier
  could get stuck at the X server level, affecting keyboard input outside
  Wren until the session ended. Modifier releases now always run, regardless
  of whether the preceding press succeeded.
- Logging: a per-target log level cap was being ignored, letting some targets
  log more verbosely than the configured level allowed.

## [0.1.0] - 2026-08-21

### Added

- Automated Linux release builds via GitHub Actions: pushing a `v*` tag builds
  `.deb` and `.AppImage` installers with `tauri-apps/tauri-action` and attaches
  them to a draft GitHub Release. Closes #1.
- Internationalization (i18n) with `react-i18next`: English is the default UI
  language, with a Portuguese (`pt-BR`) locale included. UI strings are
  organized into per-view namespaces.
- Open-source project scaffolding: `LICENSE` (MIT), `CONTRIBUTING.md`,
  `CODE_OF_CONDUCT.md`, `SECURITY.md`, `AGENTS.md`, issue/PR templates.

### Changed

- The entire codebase (comments, log/error messages, docs) was translated from
  Portuguese to English ahead of the open-source release. Golden STT test
  fixtures remain in PT-BR by design (they are paired with Portuguese audio).
