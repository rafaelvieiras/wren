//! Adapter for the `TextSink` port: delivers the text to the focused app via the
//! configured method (`PasteMethod`).
//!
//! - **Paste / Ctrl+Shift+V** (`Paste`, `CtrlShiftV`): put the text on the
//!   clipboard and emit the paste shortcut (enigo). They preserve accents/ç —
//!   the known pain of synthetic typing on X11 (doc 05). Ctrl+Shift+V is the
//!   path for terminals, which intercept Ctrl+V.
//! - **Type** (`Type`): synthetic key-by-key typing (does not touch the
//!   clipboard). Works where there is no paste, but suffers with accents on X11.
//! - **wtype** (`Wtype`): delegates to the `wtype` binary — the path for
//!   Wayland, where X11's enigo does not reach.
//!
//! ## Clipboard after delivery
//! Phase 0 decision: the transcribed text STAYS on the clipboard after pasting
//! (we do not restore the previous content) — if the automatic paste fails in
//! some app, the user can still paste manually. `restore_clipboard` makes the
//! restoration optional: when enabled, we save the previous content before
//! pasting and put it back afterward. It is best-effort and inherently subject
//! to a race on X11 (the target app fetches the selection asynchronously), which
//! is why we wait `RESTORE_DELAY` before restoring; it is also why it stays OFF
//! by default.

use std::sync::Arc;
use std::thread::sleep;
use std::time::Duration;

use enigo::{Direction, Enigo, Key, Keyboard, Settings as EnigoSettings};
use wren_core::{PasteMethod, PortError, TextSink, TextStream};

/// Wait before restoring the previous clipboard, giving the target app time to
/// consume the selection we just pasted (X11 delivers the selection
/// asynchronously). Conservative on purpose — restoring too early would make the
/// target paste the old content.
const RESTORE_DELAY: Duration = Duration::from_millis(400);

/// The active window token used as the focus guard for progressive typing.
/// Opaque to the core: captured when the stream opens and compared before every
/// commit.
trait FocusProbe: Send + Sync {
    fn active(&self) -> Option<String>;
}

#[cfg(target_os = "linux")]
struct X11FocusProbe;

#[cfg(target_os = "linux")]
impl FocusProbe for X11FocusProbe {
    fn active(&self) -> Option<String> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
        std::env::var_os("DISPLAY")?;
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen_num)?.root;
        let atom = conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let reply = conn
            .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let window = reply.value32()?.next()?;
        (window != 0).then(|| window.to_string())
    }
}

#[cfg(not(target_os = "linux"))]
struct UnsupportedFocusProbe;

#[cfg(not(target_os = "linux"))]
impl FocusProbe for UnsupportedFocusProbe {
    fn active(&self) -> Option<String> {
        // No focus guard is implemented for this platform yet; progressive
        // typing stays unavailable and delivery uses the configured method.
        None
    }
}

fn default_focus_probe() -> Arc<dyn FocusProbe> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(X11FocusProbe)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Arc::new(UnsupportedFocusProbe)
    }
}

/// Types a delta with the configured method (`Type` / `Wtype`).
type TypeFn = dyn Fn(&str) -> Result<(), PortError> + Send + Sync;

fn type_delta_with(method: PasteMethod) -> Arc<TypeFn> {
    match method {
        PasteMethod::Type => Arc::new(deliver_via_typing),
        PasteMethod::Wtype => Arc::new(deliver_via_wtype),
        _ => Arc::new(|_| Err(PortError::ProgressiveUnsupported)),
    }
}

pub struct ClipboardPasteSink {
    method: PasteMethod,
    restore_clipboard: bool,
    progressive_typing: bool,
    focus_probe: Arc<dyn FocusProbe>,
    type_delta: Arc<TypeFn>,
}

impl ClipboardPasteSink {
    /// Default sink: paste via clipboard (Ctrl+V), without restoring the
    /// clipboard. It is what the tray uses in "Copy last transcription" (just
    /// `copy`) and what the tests exercise.
    pub fn new() -> Self {
        Self::with_parts(
            PasteMethod::Paste,
            false,
            false,
            default_focus_probe(),
            type_delta_with(PasteMethod::Paste),
        )
    }

    /// Sink configured from the user's preferences (composition).
    pub fn with_config(
        method: PasteMethod,
        restore_clipboard: bool,
        progressive_typing: bool,
    ) -> Self {
        Self::with_parts(
            method,
            restore_clipboard,
            progressive_typing,
            default_focus_probe(),
            type_delta_with(method),
        )
    }

    fn with_parts(
        method: PasteMethod,
        restore_clipboard: bool,
        progressive_typing: bool,
        focus_probe: Arc<dyn FocusProbe>,
        type_delta: Arc<TypeFn>,
    ) -> Self {
        ClipboardPasteSink {
            method,
            restore_clipboard,
            progressive_typing,
            focus_probe,
            type_delta,
        }
    }
}

impl Default for ClipboardPasteSink {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardPasteSink {
    /// Copies the text to the clipboard WITHOUT pasting (emits no shortcut). It
    /// is what the tray uses in "Copy last transcription": the user pastes
    /// manually, working around focus failures of the automatic paste. It is
    /// independent of the configured `PasteMethod` — it always only copies.
    /// Reuses the same X11 selection persistence used in `deliver`.
    pub fn copy(&self, text: &str) -> Result<(), PortError> {
        set_clipboard_persistent(text.to_string())
    }

    /// Pastes via clipboard: saves the previous clipboard (if `restore_clipboard`),
    /// puts the text, emits the `keys` shortcut and — when asked — restores the
    /// previous content. Shared by `Paste` (Ctrl+V) and `CtrlShiftV`.
    fn deliver_via_clipboard(&self, text: &str, keys: PasteShortcut) -> Result<(), PortError> {
        // Best-effort: only text is restorable; an empty clipboard or one holding
        // an image becomes `None` and the restoration is skipped.
        let previous = if self.restore_clipboard {
            read_clipboard_text()
        } else {
            None
        };

        set_clipboard_persistent(text.to_string())?;
        press_paste(keys)?;

        if let Some(previous) = previous {
            sleep(RESTORE_DELAY);
            // A failure to restore is not a delivery failure — the text was already pasted.
            let _ = set_clipboard_persistent(previous);
        }
        Ok(())
    }
}

/// Which paste shortcut to emit.
#[derive(Clone, Copy)]
enum PasteShortcut {
    /// Ctrl+V — standard paste.
    CtrlV,
    /// Ctrl+Shift+V — paste in terminals.
    CtrlShiftV,
}

/// Reads the current clipboard text, or `None` if it is empty/non-text or if the
/// clipboard does not open. Never fails the flow — it is used only for the
/// optional restoration.
fn read_clipboard_text() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

/// Emits the paste shortcut via enigo.
///
/// Modifier releases are attempted unconditionally, even if an earlier step
/// (the Press, or the Unicode 'v' Click — X11 synthetic Unicode input requires
/// a live keycode remap and can fail transiently) errored out. `.and_then()`
/// chaining would abandon the Release on any earlier failure, stranding the
/// modifier "held" in the X server's core keyboard state — state that belongs
/// to the X server, not this process, so it survives a Wren restart and only
/// clears on an X session/reboot.
fn press_paste(keys: PasteShortcut) -> Result<(), PortError> {
    let mut enigo = Enigo::new(&EnigoSettings::default())
        .map_err(|e| PortError::DeliveryFailed(e.to_string()))?;

    let modifiers: &[Key] = match keys {
        PasteShortcut::CtrlV => &[Key::Control],
        PasteShortcut::CtrlShiftV => &[Key::Control, Key::Shift],
    };

    let press_and_click = (|| {
        for &m in modifiers {
            enigo.key(m, Direction::Press)?;
        }
        enigo.key(Key::Unicode('v'), Direction::Click)
    })();

    let mut release_err = None;
    for &m in modifiers.iter().rev() {
        if let Err(e) = enigo.key(m, Direction::Release) {
            release_err.get_or_insert(e);
        }
    }

    press_and_click
        .and(release_err.map_or(Ok(()), Err))
        .map_err(|e| PortError::DeliveryFailed(e.to_string()))
}

/// Direct synthetic typing (does not use the clipboard). Accents/layout may come
/// out wrong on X11 (doc 05) — it is the price of not relying on pasting.
fn deliver_via_typing(text: &str) -> Result<(), PortError> {
    let mut enigo = Enigo::new(&EnigoSettings::default())
        .map_err(|e| PortError::DeliveryFailed(e.to_string()))?;
    enigo
        .text(text)
        .map_err(|e| PortError::DeliveryFailed(e.to_string()))
}

/// Delegates the typing to the `wtype` binary (Wayland). Fails clearly if
/// `wtype` is not installed — the message becomes error feedback to the user.
fn deliver_via_wtype(text: &str) -> Result<(), PortError> {
    // `--` ends the flags: a text starting with '-' is not read as an option.
    let status = std::process::Command::new("wtype")
        .arg("--")
        .arg(text)
        .status()
        .map_err(|e| {
            PortError::DeliveryFailed(format!(
                "could not run 'wtype' (install wtype to paste on Wayland): {e}"
            ))
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(PortError::DeliveryFailed(format!(
            "'wtype' exited with an error ({status})"
        )))
    }
}

/// Puts the text on the clipboard and ensures it persists.
///
/// On X11 the clipboard is served by the process that OWNS the selection: if
/// arboard's `Clipboard` is dropped, the text disappears (unless there is a
/// clipboard manager). The thread with `.wait()` serves the selection until
/// another app takes over the clipboard.
fn set_clipboard_persistent(text: String) -> Result<(), PortError> {
    #[cfg(target_os = "linux")]
    {
        use arboard::SetExtLinux;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::spawn(move || {
            match arboard::Clipboard::new() {
                Ok(mut clipboard) => {
                    let _ = ready_tx.send(Ok(()));
                    // Blocks serving the selection until another owner appears.
                    let _ = clipboard.set().wait().text(text);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                }
            }
        });
        ready_rx
            .recv()
            .map_err(|_| PortError::DeliveryFailed("clipboard thread died".into()))?
            .map_err(PortError::DeliveryFailed)?;
        // A little slack for the thread to commit the set() before Ctrl+V.
        sleep(Duration::from_millis(120));
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    {
        let mut clipboard =
            arboard::Clipboard::new().map_err(|e| PortError::DeliveryFailed(e.to_string()))?;
        clipboard
            .set_text(text)
            .map_err(|e| PortError::DeliveryFailed(e.to_string()))?;
        sleep(Duration::from_millis(120));
        Ok(())
    }
}

struct ProgressiveTextStream {
    target: String,
    focus_probe: Arc<dyn FocusProbe>,
    type_delta: Arc<TypeFn>,
    state: std::sync::Mutex<ProgressiveTextState>,
}

struct ProgressiveTextState {
    typed: String,
    closed: bool,
    failed: bool,
}

impl TextStream for ProgressiveTextStream {
    fn commit(&self, delta: &str) -> Result<(), PortError> {
        if delta.is_empty() {
            return Ok(());
        }
        {
            let state = self.state.lock().unwrap();
            if state.closed || state.failed {
                return Ok(());
            }
        }
        // Focus guard BEFORE every commit: if the user moved to another window,
        // stop typing and report the failure; the core falls back to one final
        // delivery and nothing is typed into the wrong window progressively.
        if self.focus_probe.active().as_deref() != Some(self.target.as_str()) {
            let mut state = self.state.lock().unwrap();
            state.failed = true;
            state.closed = true;
            return Err(PortError::DeliveryFailed(
                "focused window changed; progressive typing stopped".into(),
            ));
        }
        match (self.type_delta)(delta) {
            Ok(()) => {
                let mut state = self.state.lock().unwrap();
                if !state.closed && !state.failed {
                    state.typed.push_str(delta);
                }
                Ok(())
            }
            Err(e) => {
                let mut state = self.state.lock().unwrap();
                state.failed = true;
                state.closed = true;
                Err(e)
            }
        }
    }

    fn finish(&self) {
        self.state.lock().unwrap().closed = true;
    }

    fn abort(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.failed = true;
    }
}

impl TextSink for ClipboardPasteSink {
    fn deliver(&self, text: &str) -> Result<(), PortError> {
        match self.method {
            PasteMethod::Paste => self.deliver_via_clipboard(text, PasteShortcut::CtrlV),
            PasteMethod::CtrlShiftV => self.deliver_via_clipboard(text, PasteShortcut::CtrlShiftV),
            PasteMethod::Type => deliver_via_typing(text),
            PasteMethod::Wtype => deliver_via_wtype(text),
        }
    }

    fn start_stream(&self) -> Result<Arc<dyn TextStream>, PortError> {
        if !self.progressive_typing {
            return Err(PortError::ProgressiveUnsupported);
        }
        match self.method {
            PasteMethod::Type | PasteMethod::Wtype => {}
            PasteMethod::Paste | PasteMethod::CtrlShiftV => {
                return Err(PortError::ProgressiveUnsupported);
            }
        }
        let target = self
            .focus_probe
            .active()
            .ok_or(PortError::ProgressiveUnsupported)?;
        Ok(Arc::new(ProgressiveTextStream {
            target,
            focus_probe: self.focus_probe.clone(),
            type_delta: self.type_delta.clone(),
            state: std::sync::Mutex::new(ProgressiveTextState {
                typed: String::new(),
                closed: false,
                failed: false,
            }),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockFocus(Arc<Mutex<String>>);
    impl FocusProbe for MockFocus {
        fn active(&self) -> Option<String> {
            Some(self.0.lock().unwrap().clone())
        }
    }

    type TypedLog = Arc<Mutex<Vec<String>>>;

    fn test_sink(
        method: PasteMethod,
        progressive: bool,
        focus: Arc<Mutex<String>>,
        typed: TypedLog,
    ) -> ClipboardPasteSink {
        ClipboardPasteSink::with_parts(
            method,
            false,
            progressive,
            Arc::new(MockFocus(focus)),
            Arc::new(move |delta: &str| {
                typed.lock().unwrap().push(delta.to_string());
                Ok(())
            }),
        )
    }

    #[test]
    fn progressive_stream_types_deltas_and_stops_after_finish_or_abort() {
        let focus = Arc::new(Mutex::new("w1".to_string()));
        let typed: TypedLog = Arc::new(Mutex::new(vec![]));
        let sink = test_sink(PasteMethod::Type, true, focus, typed.clone());

        let stream = sink.start_stream().unwrap();
        stream.commit("olá").unwrap();
        stream.commit(" mundo").unwrap();
        stream.finish();
        // Contract: commit after finish is a no-op (never types again).
        stream.commit(" depois").unwrap();
        assert_eq!(typed.lock().unwrap().as_slice(), ["olá", " mundo"]);

        let typed2: TypedLog = Arc::new(Mutex::new(vec![]));
        let focus2 = Arc::new(Mutex::new("w1".to_string()));
        let sink2 = test_sink(PasteMethod::Type, true, focus2, typed2.clone());
        let stream2 = sink2.start_stream().unwrap();
        stream2.commit("a").unwrap();
        stream2.abort();
        stream2.commit("b").unwrap();
        assert_eq!(typed2.lock().unwrap().as_slice(), ["a"]);
    }

    #[test]
    fn progressive_stream_focus_change_refuses_commit_and_types_nothing() {
        let focus = Arc::new(Mutex::new("w1".to_string()));
        let typed: TypedLog = Arc::new(Mutex::new(vec![]));
        let sink = test_sink(PasteMethod::Type, true, focus.clone(), typed.clone());
        let stream = sink.start_stream().unwrap();
        stream.commit("one").unwrap();

        *focus.lock().unwrap() = "w2".to_string();
        assert!(stream.commit(" two").is_err());
        // The stream is closed after the guard trips: later commits are no-ops.
        assert!(stream.commit(" three").is_ok());
        assert_eq!(typed.lock().unwrap().as_slice(), ["one"]);
    }

    #[test]
    fn progressively_only_offered_for_typing_methods_with_setting_on() {
        let focus = Arc::new(Mutex::new("w1".to_string()));
        let typed: TypedLog = Arc::new(Mutex::new(vec![]));

        for method in [PasteMethod::Paste, PasteMethod::CtrlShiftV] {
            let sink = test_sink(method, true, focus.clone(), typed.clone());
            assert!(matches!(
                sink.start_stream(),
                Err(PortError::ProgressiveUnsupported)
            ));
        }
        let sink = test_sink(PasteMethod::Type, false, focus.clone(), typed.clone());
        assert!(matches!(
            sink.start_stream(),
            Err(PortError::ProgressiveUnsupported)
        ));
        let sink = test_sink(PasteMethod::Wtype, true, focus, typed);
        assert!(sink.start_stream().is_ok());
    }

    #[test]
    fn progressive_stream_typing_error_closes_the_stream() {
        let focus = Arc::new(Mutex::new("w1".to_string()));
        let calls = Arc::new(Mutex::new(0usize));
        let calls_clone = calls.clone();
        let sink = ClipboardPasteSink::with_parts(
            PasteMethod::Type,
            false,
            true,
            Arc::new(MockFocus(focus)),
            Arc::new(move |_delta: &str| {
                *calls_clone.lock().unwrap() += 1;
                Err(PortError::DeliveryFailed("typing failed".into()))
            }),
        );
        let stream = sink.start_stream().unwrap();
        assert!(stream.commit("a").is_err());
        // Subsequent commits are no-ops (no retry, no duplicate).
        assert!(stream.commit("b").is_ok());
        assert_eq!(*calls.lock().unwrap(), 1);
    }
}
