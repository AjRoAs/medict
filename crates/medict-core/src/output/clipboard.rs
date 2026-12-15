//! Clipboard access and the legacy clipboard paste.
//!
//! The legacy path saves the current clipboard, writes the transcript, sends
//! the paste chord, waits, and restores. On macOS/Windows the receipt-sequenced
//! `paste_tx` path is preferred; this one is also its fallback and the only
//! path on Linux.

use std::sync::Mutex;
use std::time::Duration;

use arboard::{Clipboard, ImageData};
use log::info;

use super::{PasteConfig, PasteError};

/// arboard serves X11 selections from a background context that lives as long
/// as a `Clipboard` does, so keep one for the life of the process.
static ARBOARD: Mutex<Option<Clipboard>> = Mutex::new(None);

fn with_arboard<T>(
    f: impl FnOnce(&mut Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, String> {
    let mut guard = ARBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(Clipboard::new().map_err(|e| format!("Failed to open clipboard: {e}"))?);
    }
    f(guard.as_mut().expect("initialized above")).map_err(|e| e.to_string())
}

/// The clipboard's plain text, if it holds any.
pub(crate) fn read_text() -> Option<String> {
    with_arboard(|c| c.get_text()).ok()
}

/// Writes plain text to the clipboard (via `wl-copy` on Wayland when present).
pub(crate) fn write_text(text: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if linux::is_wayland() && linux::is_wl_copy_available() {
        info!("Using wl-copy for clipboard write on Wayland");
        return linux::write_clipboard_via_wl_copy(text);
    }

    with_arboard(|c| c.set_text(text.to_owned()))
        .map_err(|e| format!("Failed to write to clipboard: {e}"))
}

/// Writes formatted text: `html` for apps that take it, `plain` for the rest.
/// The `wl-copy` path only carries text, so Wayland with it gets `plain`.
pub(crate) fn write_html(html: &str, plain: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if linux::is_wayland() && linux::is_wl_copy_available() {
        return write_text(plain);
    }

    with_arboard(|c| c.set_html(html, Some(plain)))
        .map_err(|e| format!("Failed to write to clipboard: {e}"))
}

/// What the clipboard held before a paste, so it can be put back.
pub(crate) struct SavedClipboard {
    text: Option<String>,
    image: Option<ImageData<'static>>,
}

impl SavedClipboard {
    pub(crate) fn capture() -> Self {
        let text = read_text().filter(|t| !t.is_empty());
        // Only probe for an image when there is no text to restore. Text is by
        // far the common case, and reading an image decodes the full bitmap.
        let image = if text.is_none() {
            with_arboard(|c| c.get_image()).ok()
        } else {
            None
        };
        Self { text, image }
    }

    /// Puts the saved content back. Text takes priority; an image is only
    /// restored when the clipboard held no text at all (the case that used to
    /// silently wipe screenshots). When there was nothing, the transcript is
    /// not left behind.
    pub(crate) fn restore(self) {
        if let Some(text) = self.text {
            let _ = write_text(&text);
        } else if let Some(image) = self.image {
            info!("Restoring image to clipboard");
            let _ = with_arboard(|c| c.set_image(image));
        } else {
            let _ = with_arboard(|c| c.clear());
        }
    }
}

/// Pastes through the clipboard: saves the current content (when restoring is
/// on), writes `text`, sends the paste chord, waits, restores.
///
/// If the chord fails the transcript is deliberately left on the clipboard so
/// the user can paste it by hand; nothing is restored in that case.
pub(crate) fn paste_via_clipboard(
    text: &str,
    cfg: &PasteConfig,
    chord: &dyn Fn() -> Result<(), PasteError>,
) -> Result<(), PasteError> {
    let saved = cfg.restore_clipboard.then(SavedClipboard::capture);

    // Nothing has changed yet if this fails.
    if let Err(e) = write_text(text) {
        log::warn!("{e}");
        return Err(PasteError::ClipboardUnavailable);
    }

    std::thread::sleep(Duration::from_millis(cfg.restore_delay_ms));

    chord()?;

    std::thread::sleep(Duration::from_millis(cfg.paste_delay_after_ms));
    if let Some(saved) = saved {
        saved.restore();
    }
    Ok(())
}

/// Linux-native paste tools: the first one that works sends Ctrl+V. A tool that
/// is installed but fails (ydotool without its daemon, wtype on a compositor
/// without the virtual-keyboard protocol) hands over to the next one.
#[cfg(target_os = "linux")]
pub(crate) mod linux {
    use log::info;
    use std::process::Command;
    use std::sync::OnceLock;

    pub(crate) fn is_wayland() -> bool {
        std::env::var("WAYLAND_DISPLAY").is_ok()
            || std::env::var("XDG_SESSION_TYPE")
                .map(|v| v.to_lowercase() == "wayland")
                .unwrap_or(false)
    }

    fn desktop_contains(name: &str) -> bool {
        std::env::var("XDG_CURRENT_DESKTOP")
            .map(|v| v.to_uppercase().contains(name))
            .unwrap_or(false)
    }

    fn is_kde_wayland() -> bool {
        is_wayland() && desktop_contains("KDE")
    }

    fn is_gnome_wayland() -> bool {
        is_wayland() && desktop_contains("GNOME")
    }

    fn is_available(tool: &str) -> bool {
        Command::new("which")
            .arg(tool)
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    pub(crate) fn is_wl_copy_available() -> bool {
        is_available("wl-copy")
    }

    /// Sends Ctrl+V with the first Linux-native tool that works. Returns
    /// `false` when none of them sent it, so the caller falls back to enigo.
    pub(crate) fn try_send_paste_chord() -> bool {
        type SendKeyCombo = fn() -> Result<(), String>;
        let mut tools: Vec<(&str, SendKeyCombo)> = Vec::new();
        if is_wayland() {
            // Wayland: prefer wtype (but not on KDE or GNOME), then dotool, then ydotool.
            // wtype doesn't work on KDE (no zwp_virtual_keyboard_manager_v1 support)
            // or on GNOME/Mutter (same reason: Mutter deliberately does not
            // implement the virtual-keyboard-v1 protocol).
            if !is_kde_wayland() && !is_gnome_wayland() && is_available("wtype") {
                tools.push(("wtype", send_via_wtype));
            }
            if is_available("dotool") {
                tools.push(("dotool", send_via_dotool));
            }
        } else if is_available("xdotool") {
            // X11: prefer xdotool, then ydotool
            tools.push(("xdotool", send_via_xdotool));
        }
        if is_available("ydotool") {
            tools.push(("ydotool", send_via_ydotool));
        }

        for (name, send) in tools {
            info!("Using {} for key combo", name);
            match send() {
                Ok(()) => return true,
                Err(e) => log::warn!("{} could not send the paste keys: {}", name, e),
            }
        }

        false
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum YdotoolKeySyntax {
        Symbolic,
        RawKeycodes,
    }

    pub(crate) const YDOTOOL_UNKNOWN_HELP_FALLBACK: YdotoolKeySyntax =
        YdotoolKeySyntax::RawKeycodes;

    static YDOTOOL_KEY_SYNTAX: OnceLock<YdotoolKeySyntax> = OnceLock::new();

    /// Classifies `ydotool key --help` output without relying on version or distro metadata.
    pub(crate) fn classify_ydotool_key_syntax(help: &str) -> Option<YdotoolKeySyntax> {
        let help = help.to_ascii_lowercase();

        // Check modern markers first in case a future help message mentions the legacy syntax.
        if help.contains("syntax: <keycode>:<pressed>")
            || help.contains("[keycodes]")
            || help.contains("using raw keycodes")
        {
            Some(YdotoolKeySyntax::RawKeycodes)
        } else if help.contains("separated by plus (+)")
            || (help.contains("<key sequence>") && help.contains("alt+r"))
        {
            Some(YdotoolKeySyntax::Symbolic)
        } else {
            None
        }
    }

    /// A `ydotool` command that can reach ydotoold when `YDOTOOL_SOCKET` is not set
    /// (autostart, desktop launcher): distro packages put the socket in different
    /// places, such as /tmp on Fedora and /run/ydotoold on NixOS.
    fn ydotool_command() -> Command {
        let mut command = Command::new("ydotool");
        if std::env::var_os("YDOTOOL_SOCKET").is_none_or(|v| v.is_empty()) {
            let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
            let candidates = [
                format!("{runtime_dir}/.ydotool_socket"),
                "/tmp/.ydotool_socket".to_string(),
                "/run/ydotoold/socket".to_string(),
            ];
            // Only trust sockets owned by root or by us: /tmp is world-writable.
            use std::os::unix::fs::MetadataExt;
            let uid = unsafe { libc::getuid() };
            if let Some(socket) = candidates
                .iter()
                .find(|p| std::fs::metadata(p).is_ok_and(|m| m.uid() == 0 || m.uid() == uid))
            {
                command.env("YDOTOOL_SOCKET", socket);
            }
        }
        command
    }

    /// Detects and caches a recognized ydotool key syntax. Unknown or failed probes are not cached,
    /// allowing a transient daemon or PATH problem to recover on a later paste attempt.
    fn detect_ydotool_key_syntax() -> YdotoolKeySyntax {
        if let Some(syntax) = YDOTOOL_KEY_SYNTAX.get() {
            return *syntax;
        }

        match ydotool_command().args(["key", "--help"]).output() {
            Ok(output) => {
                // ydotool 0.x writes help to stderr and its exit status varies by build.
                let mut help = String::from_utf8_lossy(&output.stdout).into_owned();
                if !help.is_empty() && !output.stderr.is_empty() {
                    help.push('\n');
                }
                help.push_str(&String::from_utf8_lossy(&output.stderr));

                if let Some(syntax) = classify_ydotool_key_syntax(&help) {
                    *YDOTOOL_KEY_SYNTAX.get_or_init(|| {
                        info!("Detected ydotool key syntax: {:?}", syntax);
                        syntax
                    })
                } else {
                    log::warn!(
                        "Could not recognize ydotool key --help output (exit status {:?}); using raw-keycode syntax",
                        output.status.code()
                    );
                    YDOTOOL_UNKNOWN_HELP_FALLBACK
                }
            }
            Err(error) => {
                log::warn!(
                    "Could not query ydotool key syntax: {}; using raw-keycode syntax",
                    error
                );
                YDOTOOL_UNKNOWN_HELP_FALLBACK
            }
        }
    }

    /// ydotool prints its errors, such as a missing ydotoold, on stdout rather than stderr.
    fn ydotool_error(output: &std::process::Output) -> String {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let message = [stderr.trim(), stdout.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        format!("ydotool failed ({}): {}", output.status, message)
    }

    /// Write text to clipboard via wl-copy (Wayland clipboard tool).
    /// Uses Stdio::null() to avoid blocking on repeated calls: wl-copy forks a
    /// daemon that inherits piped fds, causing read_to_end to hang indefinitely.
    pub(crate) fn write_clipboard_via_wl_copy(text: &str) -> Result<(), String> {
        use std::process::Stdio;
        let status = Command::new("wl-copy")
            .arg("--")
            .arg(text)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("Failed to execute wl-copy: {}", e))?;

        if !status.success() {
            return Err("wl-copy failed".into());
        }

        Ok(())
    }

    fn send_via_wtype() -> Result<(), String> {
        let output = Command::new("wtype")
            .args(["-M", "ctrl", "-k", "v", "-m", "ctrl"])
            .output()
            .map_err(|e| format!("Failed to execute wtype: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("wtype failed: {}", stderr));
        }

        Ok(())
    }

    fn send_via_dotool() -> Result<(), String> {
        use std::process::Stdio;
        let status = Command::new("sh")
            .arg("-c")
            .arg("echo key ctrl+v | dotool")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("Failed to execute dotool: {}", e))?;
        if !status.success() {
            return Err("dotool failed".into());
        }

        Ok(())
    }

    pub(crate) fn ydotool_ctrl_v_args(syntax: YdotoolKeySyntax) -> &'static [&'static str] {
        match syntax {
            YdotoolKeySyntax::Symbolic => &["key", "ctrl+v"],
            YdotoolKeySyntax::RawKeycodes => &["key", "29:1", "47:1", "47:0", "29:0"],
        }
    }

    fn send_via_ydotool() -> Result<(), String> {
        let args = ydotool_ctrl_v_args(detect_ydotool_key_syntax());

        let output = ydotool_command()
            .args(args)
            .output()
            .map_err(|e| format!("Failed to execute ydotool: {}", e))?;

        if !output.status.success() {
            return Err(ydotool_error(&output));
        }

        Ok(())
    }

    fn send_via_xdotool() -> Result<(), String> {
        let output = Command::new("xdotool")
            .arg("key")
            .arg("--clearmodifiers")
            .arg("ctrl+v")
            .output()
            .map_err(|e| format!("Failed to execute xdotool: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("xdotool failed: {}", stderr));
        }

        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const YDOTOOL_0_1_8_HELP: &str = r#"
Usage: key [--delay <ms>] [--key-delay <ms>] [--repeat <times>] [--repeat-delay <ms>] <key sequence> ...
Each key sequence can be any number of modifiers and keys, separated by plus (+)
For example: alt+r Alt+F4 CTRL+alt+f3 aLT+1+2+3 ctrl+Backspace
"#;

        const YDOTOOL_1_0_4_HELP: &str = r#"
Usage: key [OPTION]... [KEYCODES]...
Since there's no way to know how many keyboard layouts are there in the world,
we're using raw keycodes now.
Syntax: <keycode>:<pressed>
e.g. 28:1 28:0 means pressing on the Enter button on a standard US keyboard.
"#;

        #[test]
        fn classifies_ydotool_0_1_8_symbolic_help() {
            assert_eq!(
                classify_ydotool_key_syntax(YDOTOOL_0_1_8_HELP),
                Some(YdotoolKeySyntax::Symbolic)
            );
        }

        #[test]
        fn classifies_ydotool_1_0_4_raw_keycode_help() {
            assert_eq!(
                classify_ydotool_key_syntax(YDOTOOL_1_0_4_HELP),
                Some(YdotoolKeySyntax::RawKeycodes)
            );
        }

        #[test]
        fn unknown_ydotool_help_falls_back_to_raw_keycodes() {
            let syntax = classify_ydotool_key_syntax("unrecognized help output")
                .unwrap_or(YDOTOOL_UNKNOWN_HELP_FALLBACK);

            assert_eq!(syntax, YdotoolKeySyntax::RawKeycodes);
        }

        #[test]
        fn generates_ydotool_ctrl_v_arguments_for_both_syntaxes() {
            assert_eq!(
                ydotool_ctrl_v_args(YdotoolKeySyntax::Symbolic),
                ["key", "ctrl+v"]
            );
            assert_eq!(
                ydotool_ctrl_v_args(YdotoolKeySyntax::RawKeycodes),
                ["key", "29:1", "47:1", "47:0", "29:0"]
            );
        }
    }
}
