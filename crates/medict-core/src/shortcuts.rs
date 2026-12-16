//! Global keyboard shortcut (the `handy-keys` backend of the original app).
//!
//! One thread owns the `HotkeyManager` and runs every command sent to it, so
//! the manager is only touched from there:
//!
//! ```text
//!  caller threads --- commands (mpsc) ---> manager thread
//!                                          - owns HotkeyManager
//!                                          - polls hotkey events
//!                                          - calls `on_input`
//! ```
//!
//! Two hotkeys exist: the dictation shortcut (always registered; press and
//! release become `Press/Release(Keyboard)`) and Escape, registered only while
//! a dictation is in progress (the original's dynamic "cancel" binding) so the
//! key is not swallowed the rest of the time.

use crate::coordinator::{DictationInput, InputSource};
use anyhow::{anyhow, bail, Context, Result};
use handy_keys::{Hotkey, HotkeyId, HotkeyManager, HotkeyState, Key, KeyboardListener};
use log::{debug, error, info, warn};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long [`Shortcuts::capture_next`] waits for a key combination.
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

enum Command {
    /// Replace the dictation shortcut; fails (keeping the old one) if the OS
    /// refuses the new one.
    Rebind(Hotkey, Sender<Result<(), String>>),
    /// Register (true) or unregister (false) the Escape cancel hotkey.
    SetCancel(bool),
    /// Unregister everything while a shortcut is being captured.
    Suspend(Sender<()>),
    /// Register again what `Suspend` removed.
    Resume,
    /// `false` keeps everything unregistered, across captures, until `true`.
    SetEnabled(bool),
    /// Replace (or with `None` remove) an extra shortcut.
    SetExtra(Extra, Option<Hotkey>, Sender<Result<(), String>>),
    Shutdown,
}

type CommandSender = Arc<Mutex<Sender<Command>>>;

/// Shortcuts besides dictation and Escape, each running a hook on press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extra {
    Notepad = 0,
    Anchor = 1,
}

impl Extra {
    const ALL: [Extra; 2] = [Extra::Notepad, Extra::Anchor];

    fn name(self) -> &'static str {
        match self {
            Extra::Notepad => "notepad",
            Extra::Anchor => "anchor",
        }
    }
}

/// What each extra shortcut runs when pressed, by `Extra as usize`.
type ExtraHooks = Arc<Mutex<[Option<Box<dyn Fn() + Send>>; 2]>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The global dictation shortcut. Dropping it unregisters everything and
/// stops its thread.
pub struct Shortcuts {
    tx: CommandSender,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Held for the length of a capture: only one at a time.
    capturing: Mutex<()>,
    extras: ExtraHooks,
}

/// Checks that `raw` is a shortcut handy-keys accepts. Modifier-only combos
/// (and the fn key) are allowed.
pub fn validate_shortcut(raw: &str) -> Result<()> {
    parse(raw).map(|_| ())
}

fn parse(raw: &str) -> Result<Hotkey> {
    if raw.trim().is_empty() {
        bail!("Shortcut cannot be empty");
    }
    // handy-keys tolerates a dangling '+', which would register a different
    // shortcut than the one typed.
    if raw.split('+').any(|part| part.trim().is_empty()) {
        bail!("Invalid shortcut '{raw}': empty key name");
    }
    raw.parse::<Hotkey>()
        .map_err(|e| anyhow!("Invalid shortcut '{raw}': {e}"))
}

impl Shortcuts {
    /// Registers `shortcut` and starts delivering its presses and releases to
    /// `on_input` as `Press/Release(Keyboard)` (and Escape as
    /// `Cancel(Keyboard)` while [`cancel_switch`](Self::cancel_switch) is on).
    /// `on_input` runs on the manager thread: it must not block.
    ///
    /// Fails if the shortcut is invalid or the OS refuses the keyboard hook
    /// (e.g. no Accessibility permission on macOS).
    pub fn start(
        shortcut: &str,
        on_input: impl Fn(DictationInput) + Send + 'static,
    ) -> Result<Shortcuts> {
        let hotkey = parse(shortcut)?;
        let manager = HotkeyManager::new_with_blocking()
            .map_err(|e| anyhow!("Failed to create the keyboard hook: {e}"))?;
        let main = manager
            .register(hotkey)
            .map_err(|e| anyhow!("Failed to register '{shortcut}': {e}"))?;
        let (tx, rx) = mpsc::channel();
        let extras: ExtraHooks = Arc::new(Mutex::new([None, None]));
        let hook = Arc::clone(&extras);
        let thread = thread::Builder::new()
            .name("medict-shortcuts".into())
            .spawn(move || manager_thread(rx, manager, hotkey, main, Box::new(on_input), hook))
            .context("starting the shortcuts thread")?;
        Ok(Shortcuts {
            tx: Arc::new(Mutex::new(tx)),
            thread: Mutex::new(Some(thread)),
            capturing: Mutex::new(()),
            extras,
        })
    }

    /// Binds the notepad shortcut (`None` removes it); `on_press` runs on
    /// the manager thread at each press and must not block. On failure the
    /// old binding stays.
    pub fn set_notepad(
        &self,
        shortcut: Option<&str>,
        on_press: impl Fn() + Send + 'static,
    ) -> Result<()> {
        self.set_extra(Extra::Notepad, shortcut, Box::new(on_press))
    }

    /// Binds the "anchor to the current field" shortcut, like
    /// [`set_notepad`](Self::set_notepad).
    pub fn set_anchor(
        &self,
        shortcut: Option<&str>,
        on_press: impl Fn() + Send + 'static,
    ) -> Result<()> {
        self.set_extra(Extra::Anchor, shortcut, Box::new(on_press))
    }

    fn set_extra(
        &self,
        extra: Extra,
        shortcut: Option<&str>,
        on_press: Box<dyn Fn() + Send>,
    ) -> Result<()> {
        let hotkey = shortcut.map(parse).transpose()?;
        lock(&self.extras)[extra as usize] = Some(on_press);
        let (tx, rx) = mpsc::channel();
        self.send(Command::SetExtra(extra, hotkey, tx))?;
        rx.recv()
            .map_err(|_| anyhow!("the shortcuts thread stopped"))?
            .map_err(|e| anyhow!(e))
    }

    /// Replaces the dictation shortcut. On failure the old one stays.
    pub fn rebind(&self, shortcut: &str) -> Result<()> {
        let hotkey = parse(shortcut)?;
        let (tx, rx) = mpsc::channel();
        self.send(Command::Rebind(hotkey, tx))?;
        rx.recv()
            .map_err(|_| anyhow!("the shortcuts thread stopped"))?
            .map_err(|e| anyhow!(e))
    }

    /// A handle that turns the Escape cancel hotkey on or off. Cheap, never
    /// blocks (the registration happens on the manager thread).
    pub fn cancel_switch(&self) -> impl Fn(bool) + Send + Sync + 'static {
        let tx = Arc::clone(&self.tx);
        move |on| {
            let _ = lock(&tx).send(Command::SetCancel(on));
        }
    }

    /// Turns every shortcut off (the keys reach the other apps again) or back
    /// on. Never blocks.
    pub fn set_enabled(&self, on: bool) {
        let _ = self.send(Command::SetEnabled(on));
    }

    /// Waits for the user to press a key combination and returns it as a
    /// shortcut string. Blocks up to [`CAPTURE_TIMEOUT`]: call it off the UI
    /// thread. The dictation shortcut is suspended meanwhile, so it cannot
    /// fire. A lone Escape cancels the capture (an error).
    pub fn capture_next(&self) -> Result<String> {
        let _one_at_a_time = self
            .capturing
            .try_lock()
            .map_err(|_| anyhow!("already capturing a shortcut"))?;
        let (tx, rx) = mpsc::channel();
        self.send(Command::Suspend(tx))?;
        // Wait until the hotkeys are really unregistered.
        let _ = rx.recv();
        let result = capture(CAPTURE_TIMEOUT);
        let _ = self.send(Command::Resume);
        result
    }

    fn send(&self, cmd: Command) -> Result<()> {
        lock(&self.tx)
            .send(cmd)
            .map_err(|_| anyhow!("the shortcuts thread stopped"))
    }
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        let _ = self.send(Command::Shutdown);
        if let Some(handle) = lock(&self.thread).take() {
            let _ = handle.join();
        }
    }
}

/// Captures a combination without any registered shortcut to suspend (used
/// when the dictation shortcut could not be registered at startup). Blocks
/// up to [`CAPTURE_TIMEOUT`]: call it off the UI thread.
pub fn capture_unbound() -> Result<String> {
    capture(CAPTURE_TIMEOUT)
}

/// Reads key events until a combination is complete: a non-modifier key goes
/// down (with the modifiers held), or, for a modifier-only combo, the first
/// release after the modifiers went down.
fn capture(timeout: Duration) -> Result<String> {
    let listener = KeyboardListener::new().map_err(|e| anyhow!("keyboard listener: {e}"))?;
    let deadline = Instant::now() + timeout;
    let mut modifiers_only: Option<Hotkey> = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("timed out waiting for a shortcut");
        }
        let event = match listener.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok(e) => e,
            Err(handy_keys::Error::Timeout) => continue,
            Err(e) => bail!("keyboard listener: {e}"),
        };
        if event.is_key_down {
            let Ok(hotkey) = event.as_hotkey() else {
                continue;
            };
            if hotkey.key.is_some() {
                if hotkey.key == Some(Key::Escape) && hotkey.modifiers.is_empty() {
                    bail!("capture cancelled");
                }
                return Ok(hotkey.to_handy_string());
            }
            // Keep the latest (largest) modifier set seen.
            modifiers_only = Some(hotkey);
        } else if let Some(hotkey) = modifiers_only {
            return Ok(hotkey.to_handy_string());
        }
    }
}

struct Registered {
    hotkey: Hotkey,
    id: Option<HotkeyId>,
}

fn set_registered(manager: &HotkeyManager, r: &mut Registered, on: bool, what: &str) {
    if on == r.id.is_some() {
        return;
    }
    if on {
        match manager.register(r.hotkey) {
            Ok(id) => r.id = Some(id),
            Err(e) => error!("Failed to register the {what} shortcut: {e}"),
        }
    } else if let Some(id) = r.id.take() {
        if let Err(e) = manager.unregister(id) {
            error!("Failed to unregister the {what} shortcut: {e}");
        }
    }
}

/// Registers or unregisters every shortcut (Escape: only if `cancel_on`).
fn set_all(
    manager: &HotkeyManager,
    main: &mut Registered,
    cancel: &mut Option<Registered>,
    extras: &mut [Option<Registered>; 2],
    on: bool,
    cancel_on: bool,
) {
    set_registered(manager, main, on, "dictation");
    if let Some(c) = cancel.as_mut() {
        set_registered(manager, c, on && cancel_on, "cancel");
    }
    for e in Extra::ALL {
        if let Some(n) = extras[e as usize].as_mut() {
            set_registered(manager, n, on, e.name());
        }
    }
}

fn manager_thread(
    rx: Receiver<Command>,
    manager: HotkeyManager,
    hotkey: Hotkey,
    main_id: HotkeyId,
    on_input: Box<dyn Fn(DictationInput) + Send>,
    extra_hooks: ExtraHooks,
) {
    info!("shortcuts thread started");
    let mut main = Registered {
        hotkey,
        id: Some(main_id),
    };
    let mut cancel = Hotkey::new(handy_keys::Modifiers::empty(), Key::Escape)
        .ok()
        .map(|hotkey| Registered { hotkey, id: None });
    let mut extras: [Option<Registered>; 2] = [None, None];
    let mut cancel_wanted = false;
    let mut suspended = false;
    let mut enabled = true;

    loop {
        while let Some(event) = manager.try_recv() {
            let pressed = event.state == HotkeyState::Pressed;
            if Some(event.id) == main.id {
                debug!("dictation shortcut pressed={pressed}");
                on_input(if pressed {
                    DictationInput::Press(InputSource::Keyboard)
                } else {
                    DictationInput::Release(InputSource::Keyboard)
                });
            } else if pressed && cancel.as_ref().is_some_and(|c| Some(event.id) == c.id) {
                on_input(DictationInput::Cancel(InputSource::Keyboard));
            } else if pressed {
                let hit = extras
                    .iter()
                    .position(|e| e.as_ref().is_some_and(|n| Some(event.id) == n.id));
                if let Some(i) = hit {
                    if let Some(hook) = lock(&extra_hooks)[i].as_ref() {
                        hook();
                    }
                }
            }
        }

        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(Command::Rebind(new, reply)) => {
                let result = if suspended {
                    // Applied on resume.
                    main.hotkey = new;
                    Ok(())
                } else if new == main.hotkey {
                    Ok(())
                } else {
                    // Register first so a refusal keeps the old shortcut.
                    match manager.register(new) {
                        Ok(id) => {
                            if let Some(old) = main.id.take() {
                                if let Err(e) = manager.unregister(old) {
                                    warn!("Failed to unregister the old shortcut: {e}");
                                }
                            }
                            main = Registered {
                                hotkey: new,
                                id: Some(id),
                            };
                            Ok(())
                        }
                        Err(e) => Err(format!("Failed to register the shortcut: {e}")),
                    }
                };
                let _ = reply.send(result);
            }
            Ok(Command::SetCancel(on)) => {
                cancel_wanted = on;
                if !suspended {
                    if let Some(c) = cancel.as_mut() {
                        set_registered(&manager, c, on, "cancel");
                    }
                }
            }
            Ok(Command::Suspend(reply)) => {
                suspended = true;
                set_all(&manager, &mut main, &mut cancel, &mut extras, false, false);
                let _ = reply.send(());
            }
            Ok(Command::Resume) => {
                suspended = !enabled;
                set_all(
                    &manager,
                    &mut main,
                    &mut cancel,
                    &mut extras,
                    enabled,
                    cancel_wanted,
                );
            }
            Ok(Command::SetEnabled(on)) => {
                enabled = on;
                suspended = !on;
                set_all(
                    &manager,
                    &mut main,
                    &mut cancel,
                    &mut extras,
                    on,
                    cancel_wanted,
                );
            }
            Ok(Command::SetExtra(extra, new, reply)) => {
                let slot = &mut extras[extra as usize];
                let what = extra.name();
                let result = match new {
                    _ if slot.as_ref().map(|n| n.hotkey) == new => Ok(()),
                    None => {
                        if let Some(mut old) = slot.take() {
                            set_registered(&manager, &mut old, false, what);
                        }
                        Ok(())
                    }
                    // Applied on resume.
                    Some(hotkey) if suspended => {
                        *slot = Some(Registered { hotkey, id: None });
                        Ok(())
                    }
                    // Register first so a refusal keeps the old one.
                    Some(hotkey) => match manager.register(hotkey) {
                        Ok(id) => {
                            if let Some(mut old) = slot.take() {
                                set_registered(&manager, &mut old, false, what);
                            }
                            *slot = Some(Registered {
                                hotkey,
                                id: Some(id),
                            });
                            Ok(())
                        }
                        Err(e) => Err(format!("Failed to register the {what} shortcut: {e}")),
                    },
                };
                let _ = reply.send(result);
            }
            Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    info!("shortcuts thread stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_accepts_key_combos_modifier_only_and_function_keys() {
        assert!(validate_shortcut("ctrl+space").is_ok());
        assert!(validate_shortcut("option+space").is_ok());
        assert!(validate_shortcut("ctrl+shift+k").is_ok());
        assert!(validate_shortcut("f13").is_ok());
        assert!(validate_shortcut("ctrl+alt").is_ok());
        assert!(validate_shortcut("fn").is_ok());
    }

    #[test]
    fn validate_rejects_empty_and_garbage() {
        assert!(validate_shortcut("").is_err());
        assert!(validate_shortcut("   ").is_err());
        assert!(validate_shortcut("ctrl+").is_err());
        assert!(validate_shortcut("ctrl+nosuchkey").is_err());
    }

    #[test]
    fn captured_strings_parse_back() {
        let h = Hotkey::new(
            handy_keys::Modifiers::CTRL | handy_keys::Modifiers::SHIFT,
            Key::K,
        )
        .unwrap();
        assert_eq!(parse(&h.to_handy_string()).unwrap(), h);
        let m = Hotkey::new(
            handy_keys::Modifiers::CTRL | handy_keys::Modifiers::OPT,
            None,
        )
        .unwrap();
        assert_eq!(parse(&m.to_handy_string()).unwrap(), m);
    }

    #[test]
    fn start_rejects_invalid_shortcut_before_touching_the_keyboard() {
        assert!(Shortcuts::start("ctrl+", |_| {}).is_err());
        assert!(Shortcuts::start("", |_| {}).is_err());
    }

    #[test]
    fn rebind_rejects_invalid() {
        // Needs the OS keyboard hook; a headless machine can't run it.
        let Ok(s) = Shortcuts::start("ctrl+alt+shift+f23", |_| {}) else {
            eprintln!("no keyboard hook available; skipping");
            return;
        };
        assert!(s.rebind("ctrl+").is_err());
        assert!(s.rebind("").is_err());
        // The shortcut still works after a refused rebind.
        assert!(s.rebind("ctrl+alt+shift+f22").is_ok());
    }
}
