//! Output: puts the transcript into the focused application.
//!
//! Ported from Handy's `clipboard.rs`, `paste_tx/` and `input.rs`. The Tauri
//! coupling is replaced by `arboard` (clipboard), an owned `Enigo` held by
//! [`Output`], and a [`MainThread`] executor the UI layer provides.
//!
//! Rule for every failure after the clipboard was written: the transcript
//! stays on the clipboard (never restored), so the user can paste it by hand.

pub(crate) mod clipboard;
pub(crate) mod elevated;
mod input;
mod paste_tx;

use std::fmt;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};

use enigo::{Enigo, Settings as EnigoSettings};

use crate::settings::PasteMethod;

/// Serializes pastes: overlapping ones would restore each other's transcript as
/// the user's clipboard. Only taken by the paste entry points, which never run
/// on the main thread.
static PASTE_LOCK: Mutex<()> = Mutex::new(());

/// Runs a closure on the UI toolkit's main thread (macOS TIS and pasteboard
/// APIs require it). `medict-app` implements it with
/// `slint::invoke_from_event_loop`.
pub trait MainThread: Send + Sync {
    fn run(&self, f: Box<dyn FnOnce() + Send>);

    /// Whether the calling thread is the one `run` dispatches to. `Output`
    /// then runs its work inline instead of hopping and blocking, which would
    /// deadlock.
    fn is_current(&self) -> bool;
}

/// Runs the closure immediately on the calling thread. For tests and for
/// platforms where no main-thread hop is needed.
pub struct InlineMainThread;

impl MainThread for InlineMainThread {
    fn run(&self, f: Box<dyn FnOnce() + Send>) {
        f();
    }

    fn is_current(&self) -> bool {
        true
    }
}

/// How to paste. Built by the app from `Settings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteConfig {
    /// `Reliable` uses the receipt-sequenced path on macOS/Windows (falling
    /// back to `Clipboard` when it cannot start); on Linux both are the
    /// clipboard path.
    pub method: PasteMethod,
    /// Put the previous clipboard back after pasting. Default `true`
    /// (Handy's `ClipboardHandling::DontModify`).
    pub restore_clipboard: bool,
    /// Wait between writing the transcript and sending the paste chord, ms
    /// (Handy's `paste_delay_ms`, default 60). Legacy path only.
    pub restore_delay_ms: u64,
    /// Wait between the chord and restoring the clipboard, ms (Handy's
    /// `paste_delay_after_ms`: 60, or 500 on Linux). Legacy path only.
    pub paste_delay_after_ms: u64,
    /// Append a space to the pasted text (Handy's `append_trailing_space`,
    /// default `false`).
    pub append_trailing_space: bool,
}

impl Default for PasteConfig {
    fn default() -> Self {
        Self {
            method: PasteMethod::default(),
            restore_clipboard: true,
            restore_delay_ms: 60,
            // Linux apps fetch the pasted text from us only when they handle
            // the key, so restoring too soon pastes the old content.
            paste_delay_after_ms: if cfg!(target_os = "linux") { 500 } else { 60 },
            append_trailing_space: false,
        }
    }
}

/// What [`Output::paste`] did with the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Pasted,
    /// The focused window takes no input from Medict (e.g. an elevated
    /// window), so nothing arrived.
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteError {
    /// The paste chord could not be sent. The transcript is on the clipboard.
    KeystrokeFailed,
    /// The clipboard could not be opened or written; nothing was changed.
    ClipboardUnavailable,
    Other(String),
}

impl fmt::Display for PasteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PasteError::KeystrokeFailed => write!(f, "could not send the paste keystroke"),
            PasteError::ClipboardUnavailable => write!(f, "the clipboard is unavailable"),
            PasteError::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for PasteError {}

/// The config to paste with: when the focused window blocks our input, the
/// transcript must stay on the clipboard instead of being restored.
fn config_for(cfg: &PasteConfig, blocked: bool) -> PasteConfig {
    PasteConfig {
        restore_clipboard: cfg.restore_clipboard && !blocked,
        ..cfg.clone()
    }
}

/// The text actually pasted: the transcript plus the optional trailing space.
fn final_text(text: &str, cfg: &PasteConfig) -> String {
    if cfg.append_trailing_space {
        format!("{text} ")
    } else {
        text.to_string()
    }
}

/// Clipboard paste with an injectable paste chord: the test seam for
/// "the keystroke failed, the text stays on the clipboard". Always uses the
/// legacy clipboard path.
pub fn paste_with(
    text: &str,
    cfg: &PasteConfig,
    chord: &dyn Fn() -> Result<(), PasteError>,
) -> Result<(), PasteError> {
    let _paste = PASTE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    clipboard::paste_via_clipboard(&final_text(text, cfg), cfg, chord)
}

/// Owns the keystroke injector and the main-thread executor. Hold one for the
/// life of the app.
pub struct Output {
    /// Created lazily on the main thread (macOS keyboard APIs require it).
    enigo: Arc<Mutex<Option<Enigo>>>,
    main_thread: Arc<dyn MainThread>,
}

impl Output {
    pub fn new(main_thread: Arc<dyn MainThread>) -> Self {
        Self {
            enigo: Arc::new(Mutex::new(None)),
            main_thread,
        }
    }

    /// Runs `f` on the main thread and waits for its result; inline when the
    /// caller already is the main thread (see [`MainThread::is_current`]).
    fn hop<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> Result<T, PasteError> + Send + 'static,
    ) -> Result<T, PasteError> {
        if self.main_thread.is_current() {
            return f();
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.main_thread.run(Box::new(move || {
            let _ = tx.send(f());
        }));
        // A dropped closure (event loop shutting down) closes the channel.
        rx.recv()
            .map_err(|_| PasteError::Other("main thread dropped the input request".into()))?
    }

    /// Runs `f` with the shared Enigo on the main thread and waits for the
    /// result.
    fn with_enigo<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Enigo) -> Result<T, PasteError> + Send + 'static,
    ) -> Result<T, PasteError> {
        let enigo = self.enigo.clone();
        self.hop(move || {
            let mut guard = enigo.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.is_none() {
                *guard = Some(Enigo::new(&EnigoSettings::default()).map_err(|e| {
                    log::error!("Failed to initialize Enigo: {e}");
                    PasteError::KeystrokeFailed
                })?);
            }
            f(guard.as_mut().expect("initialized above"))
        })
    }

    /// Sends the paste chord (Ctrl+V / Cmd+V) from the main thread.
    fn send_chord(&self) -> Result<(), PasteError> {
        #[cfg(target_os = "linux")]
        if clipboard::linux::try_send_paste_chord() {
            return Ok(());
        }
        self.with_enigo(chord_via_enigo)
    }

    /// Pastes `text` into the focused app. Call from a worker thread: it sleeps
    /// between steps and waits for the main thread to inject keystrokes. If
    /// called from the main thread itself, [`MainThread::is_current`] must
    /// return `true` there so the work runs inline instead of deadlocking.
    pub fn paste(&self, text: &str, cfg: &PasteConfig) -> Result<PasteOutcome, PasteError> {
        let _paste = PASTE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);

        // Windows drops the keystrokes Medict sends to an elevated window and
        // may not say so, so ask before pasting instead of trusting the
        // result. The paste still runs as usual; only what we report changes.
        let blocked = elevated::foreground_window_is_elevated();
        // Windows swallows input sent to an elevated window while reporting
        // success, so restoring the clipboard would lose the transcript.
        let cfg = config_for(cfg, blocked);
        let result = self.paste_locked(&final_text(text, &cfg), &cfg);
        if !blocked {
            return result.map(|()| PasteOutcome::Pasted);
        }
        if let Err(e) = result {
            log::warn!("Paste into an elevated window failed: {e}");
        }
        Ok(PasteOutcome::Blocked)
    }

    fn paste_locked(&self, text: &str, cfg: &PasteConfig) -> Result<(), PasteError> {
        log::info!(
            "Using paste method: {:?}, delay before: {}ms, delay after: {}ms",
            cfg.method,
            cfg.restore_delay_ms,
            cfg.paste_delay_after_ms
        );

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if cfg.method == PasteMethod::Reliable {
            // Receipt-sequenced paste: restore the clipboard after the target
            // actually reads the transcript, not on a timer. Runs entirely on
            // the main thread, as macOS requires.
            let (owned_text, restore) = (text.to_string(), cfg.restore_clipboard);
            let main_thread = self.main_thread.clone();
            let reliable = self.with_enigo(move |enigo| {
                paste_tx::try_reliable_paste(&owned_text, restore, &main_thread, &mut || {
                    chord_via_enigo_hold(enigo, paste_tx::CHORD_HOLD_MS)
                })
            });
            match reliable {
                Ok(()) => return Ok(()),
                // The transcript was published; falling back would paste twice.
                Err(PasteError::KeystrokeFailed) => return Err(PasteError::KeystrokeFailed),
                Err(e) => {
                    log::warn!("Reliable paste unavailable ({e}); falling back to legacy paste")
                }
            }
        }

        clipboard::paste_via_clipboard(text, cfg, &|| self.send_chord())
    }
}

/// The legacy path cannot detect a mistimed chord, so it keeps the
/// conservative 100ms modifier hold.
fn chord_via_enigo(enigo: &mut Enigo) -> Result<(), PasteError> {
    chord_via_enigo_hold(enigo, 100)
}

fn chord_via_enigo_hold(enigo: &mut Enigo, hold_ms: u64) -> Result<(), PasteError> {
    input::send_paste_ctrl_v(enigo, hold_ms).map_err(|e| {
        log::error!("{e}");
        PasteError::KeystrokeFailed
    })
}

/// An identifier for the focused window, to notice when the user switches
/// away mid-dictation. Windows: the foreground `HWND`; macOS: the PID of the
/// frontmost app; Linux: not available yet (`None`).
pub fn active_window_id() -> Option<u64> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        // SAFETY: no arguments; returns a handle value or null.
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_invalid() {
            None
        } else {
            Some(hwnd.0 as usize as u64)
        }
    }
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::NSWorkspace;
        let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
        u64::try_from(app.processIdentifier()).ok()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        None
    }
}

/// Whether the window [`active_window_id`] returned belongs to this process
/// (medict's own windows). `false` when unknown.
pub fn window_is_own(id: u64) -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
        let mut pid = 0u32;
        // SAFETY: `pid` outlives the call; an invalid HWND leaves it 0.
        unsafe { GetWindowThreadProcessId(HWND(id as usize as *mut _), Some(&mut pid)) };
        // SAFETY: no arguments.
        pid != 0 && pid == unsafe { GetCurrentProcessId() }
    }
    #[cfg(target_os = "macos")]
    {
        id == u64::from(std::process::id())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = id;
        false
    }
}

/// The title of the window [`active_window_id`] returned, if it has one.
pub fn window_title(id: u64) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::GetWindowTextW;
        let mut buf = [0u16; 256];
        // SAFETY: the buffer outlives the call; an invalid HWND gives 0.
        let n = unsafe { GetWindowTextW(HWND(id as usize as *mut _), &mut buf) };
        let n = usize::try_from(n).ok().filter(|n| *n > 0)?;
        Some(String::from_utf16_lossy(&buf[..n.min(buf.len())]))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = id;
        None
    }
}

/// Brings the window [`active_window_id`] returned to the foreground, so a
/// paste lands there. Windows only lets the foreground process do that, so
/// this thread borrows the foreground thread's input state meanwhile (the
/// `AttachThreadInput` trick). `false` if it didn't end up in front.
pub fn focus_window(id: u64) -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
        use windows::Win32::UI::WindowsAndMessaging::{
            BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindow,
            SetForegroundWindow, ShowWindow, SW_RESTORE,
        };
        let hwnd = HWND(id as usize as *mut _);
        // SAFETY: plain Win32 calls on window handles; a stale handle makes
        // them fail, never crash. Attached input is detached before return.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return false;
            }
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let me = GetCurrentThreadId();
            let fg = GetWindowThreadProcessId(GetForegroundWindow(), None);
            let attached = fg != 0 && fg != me && AttachThreadInput(me, fg, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(me, fg, false);
            }
            GetForegroundWindow() == hwnd
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = id;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A distinctive payload so a stray clipboard from another program is
    /// never mistaken for ours.
    const MARKER: &str = "medict-paste-test-\u{00e1}\u{00e9}-4f1c";

    #[test]
    fn trailing_space_is_optional() {
        let mut cfg = PasteConfig::default();
        assert_eq!(final_text("hola", &cfg), "hola");
        cfg.append_trailing_space = true;
        assert_eq!(final_text("hola", &cfg), "hola ");
    }

    #[test]
    fn defaults_match_handy() {
        let cfg = PasteConfig::default();
        assert!(cfg.restore_clipboard);
        assert_eq!(cfg.restore_delay_ms, 60);
        assert!(!cfg.append_trailing_space);
    }

    #[test]
    fn inline_main_thread_runs_immediately() {
        let (tx, rx) = mpsc::channel();
        InlineMainThread.run(Box::new(move || tx.send(7).unwrap()));
        assert_eq!(rx.try_recv().unwrap(), 7);
    }

    struct FakeMainThread;

    impl MainThread for FakeMainThread {
        fn run(&self, _f: Box<dyn FnOnce() + Send>) {
            panic!("must run inline, not hop to the main thread");
        }
        fn is_current(&self) -> bool {
            true
        }
    }

    #[test]
    fn hop_runs_inline_when_already_on_the_main_thread() {
        let output = Output::new(Arc::new(FakeMainThread));
        assert_eq!(output.hop(|| Ok(42)), Ok(42));
        assert_eq!(
            output.hop(|| Err::<(), _>(PasteError::KeystrokeFailed)),
            Err(PasteError::KeystrokeFailed)
        );
    }

    #[test]
    fn blocked_window_disables_clipboard_restore() {
        let cfg = PasteConfig::default();
        assert!(cfg.restore_clipboard);
        assert!(!config_for(&cfg, true).restore_clipboard);
        assert!(config_for(&cfg, false).restore_clipboard);
        let keep = PasteConfig {
            restore_clipboard: false,
            ..cfg
        };
        assert!(!config_for(&keep, false).restore_clipboard);
    }

    #[test]
    fn errors_display() {
        assert!(PasteError::KeystrokeFailed
            .to_string()
            .contains("keystroke"));
        assert_eq!(PasteError::Other("x".into()).to_string(), "x");
    }

    /// Blocked (elevated) window: the chord "succeeds" but the transcript must
    /// remain on the clipboard. Needs a desktop session.
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn paste_into_blocked_window_keeps_text_in_clipboard() {
        let cfg = config_for(
            &PasteConfig {
                restore_delay_ms: 0,
                paste_delay_after_ms: 0,
                ..PasteConfig::default()
            },
            true,
        );
        let before = clipboard::read_text();
        let result = paste_with(MARKER, &cfg, &|| Ok(()));
        let after = clipboard::read_text();
        if let Some(previous) = before {
            let _ = clipboard::write_text(&previous);
        }
        assert_eq!(result, Ok(()));
        assert_eq!(after.as_deref(), Some(MARKER));
    }

    /// Needs a desktop session with a usable clipboard.
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn paste_failure_keeps_text_in_clipboard() {
        let cfg = PasteConfig {
            restore_delay_ms: 0,
            paste_delay_after_ms: 0,
            append_trailing_space: false,
            restore_clipboard: true,
            ..PasteConfig::default()
        };
        let before = clipboard::read_text();

        let result = paste_with(MARKER, &cfg, &|| Err(PasteError::KeystrokeFailed));
        assert_eq!(result, Err(PasteError::KeystrokeFailed));
        // Read before touching anything else.
        let after = clipboard::read_text();

        // Put the user's clipboard back for the next run.
        if let Some(previous) = before {
            let _ = clipboard::write_text(&previous);
        }
        assert_eq!(after.as_deref(), Some(MARKER));
    }
}
