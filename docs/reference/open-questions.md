---
title: "Open Questions & Known Technical Debt"
description: "Product and technical decisions still pending, plus intentionally-accepted debt with a migration path."
---

# Open Questions & Known Technical Debt

This document tracks product decisions and technical trade-offs that have not yet been settled, as well as known suboptimal implementations that were accepted deliberately with a documented migration path. For decisions already made, see the [decision log](../decisions/README.md).

Settled questions are listed once, under [Settled](#settled), so they stop showing up here as if they were still open.

## Open Product Decisions

### Retention of Recordings and Session History

Audio recordings and the transcript history are kept on disk indefinitely. The storage side exists; the policy does not.

Still to define:

- **Automatic cleanup:** by age, by total size, or never (and who decides the default).
- **Export:** what the user can take out, in which format, and whether history leaves the machine as plain text.
- **User control:** a visible "delete everything now" path, and whether deleting a history entry also deletes its audio.

This is a privacy question as much as a storage one: the app's promise is that dictation data never leaves the machine, and keeping every recording forever is a different promise from keeping the text.

### Supporting Windows and macOS as First-Class Platforms

Both platforms build and publish installers today (`x86_64-pc-windows-msvc` and `aarch64-apple-darwin`). What is open is the *depth* of that support, not the platform scope — the architecture already isolates platform behavior in adapters (`crates/wren-adapters`).

- **Code signing:** neither the `.msi`/`.exe` nor the `.dmg` is signed or notarized, so both trigger OS warnings and the macOS app needs a manual bypass on first launch.
- **Linux arm64:** only `x86_64` is built, so the apt repository serves amd64 only.
- **Intel macOS:** only Apple Silicon is built.
- **Parity of the input and injection adapters:** Linux has paste, Ctrl+Shift+V, typing and `wtype`; the other platforms use the subset that their toolkits allow.

### Context-Aware Post-Processing Profiles

The design brief for context-aware post-processing (e.g., app- or window-specific correction profiles) is documented in [Design: Context-Aware Post-Processing](../design/context-aware-post-processing.md). Several implementation details remain open:

- **Title matching strategy:** exact substring match vs. regex patterns
- **Precedence rules:** when multiple profiles match, which takes priority?
- **Declarative vs. freeform:** where does hint-based configuration end and per-profile prompt engineering begin?
- **Browser URL strategy:** cost/platform-specific permission requirements for capturing active browser URLs
- **Wayland behavior:** unavailable on current Wayland, or invest in portal-based solutions?

### Telemetry & Privacy Stance

**Default policy:** zero external telemetry. No usage data or transcription data leaves the machine. If any external telemetry is introduced in the future, it must be opt-in and explicit.

This applies only to *external* transmission. Local-only diagnostics—logging and performance telemetry that remain on the machine—are already implemented (available in the app's Settings › Diagnostics tab).

---

## Settled

Kept here for the record, not as open work.

| Question | Answer | Where it lives |
|---|---|---|
| Open-source license | **MIT** | [`LICENSE`](../../LICENSE), `license` in the workspace `Cargo.toml` |
| Product name | **Wren** — kept; it is published (GitHub, the apt repository, the install instructions) and a rename would now cost users a working install path | `README.md`, package metadata |
| Name collisions | Checked for both Linux packaging namespaces: no `wren` package in Debian or Ubuntu, so the `.deb` owns the name | `rafaelvieiras/apt` recipe `packages/wren.toml` |
| Where provider API keys live | **OS credential store**, with a `0600` fallback file when no keychain is reachable | [Credentials](#credentials-resolved) below |

## Known Technical Debt

### Auto-Update Implementation (Incomplete Plumbing)

The auto-update infrastructure is partially implemented but not yet functional — tracked as [#4](https://github.com/rafaelvieiras/wren/issues/4).

**Current state:**
- Plumbing is in place: `tauri-plugin-updater` and `tauri-plugin-process` registered
- `check_for_updates` IPC command exists and responds gracefully (never panics)
- `createUpdaterArtifacts` is intentionally disabled in `tauri.conf.json`—local builds do not require signing keys
- Releases are **published, not drafted**: anything reading "latest release" (including the apt repository) cannot see a draft

**Why accepted:** completing the signing pipeline needs production key management. It was deferred past the first releases.

**Migration path (release-time):**

1. Generate the production key pair: `tauri signer generate`
2. Store the **private key** as a secret in CI/CD (e.g., GitHub Actions `TAURI_SIGNING_PRIVATE_KEY`)—never commit to the repository
3. Replace the placeholder `pubkey` in `tauri.conf.json` with the actual public key
4. Enable `bundle.createUpdaterArtifacts: true` in `tauri.conf.json`
5. Implement CI pipeline that:
   - Builds the application
   - Signs the update artifacts
   - Publishes `latest.json` and binaries to GitHub Releases

**Distribution split to keep in mind** (recorded in #4): a `.deb` obtained from <https://apt.rafaelvieiras.com> is upgraded by `apt`, and the Tauri updater only installs AppImage on Linux. The two must not both write to `/usr/bin/wren-desktop`.

### Credentials (Resolved)

Provider API keys used to sit in plaintext in `settings.json`. They no longer do: `JsonSettingsStore` strips every `api_key` before writing and keeps it in the OS credential store (`keyring`, service `wren`, account `provider:<id>`) — Keychain on macOS, Credential Manager on Windows, Secret Service on Linux. On load the key is put back into memory, so the UI and the adapters are unchanged.

An existing `settings.json` that still carries a key is migrated on the first load: the key moves to the credential store and the file is rewritten with `api_key: null`. The field stays in the JSON as `null` on purpose — the file then says where the key went instead of silently looking like the provider was never configured.

**Accepted limitation:** when no credential store answers (a session without D-Bus, a container, a minimal window manager with no gnome-keyring or KWallet), keys fall back to `secrets.json` next to `settings.json`, created with mode `0600`. That is weaker than a keychain, but it keeps the app usable and the downgrade is reported: the backend in use is logged at startup (`provider credentials: …`) and is never silent.

**Not covered:** the microphone-limited threat model is unchanged. Malware running as the user can read the keychain entry, the fallback file, or the key in memory while the app runs. What changed is accidental exposure — backups, `dotfiles` repositories, screenshots of a config file, and paste-bins — which the plaintext file made trivial.
