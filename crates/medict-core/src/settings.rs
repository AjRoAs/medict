//! Persistent user settings (`settings.json`).

use crate::events::{CoreEvent, Notice, NoticeCode};
use crate::host::Host;
use crate::prompts::PromptLibrary;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Activation {
    Hold,
    Toggle,
    #[default]
    HoldOrToggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum StreamingOutput {
    #[default]
    PreviewThenPaste,
    Progressive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ButtonAction {
    ToggleRecording,
    HoldToRecord,
    StopAndPaste,
    Cancel,
    /// The next mode of the active profile ("NextProfile" when each kind of
    /// dictation was a profile).
    #[serde(alias = "NextProfile")]
    NextMode,
    SetProfile(String),
    None,
    /// Opens or closes the dictation notepad.
    ToggleNotepad,
    /// Plays the dictation under the cursor; pressed again, pauses.
    PlayDictationAudio,
    StopPlayback,
    /// Moves the playback back by `playback.seek_ms`.
    SeekBack,
    /// Moves the playback forward by `playback.seek_ms`.
    SeekForward,
    /// Anchors dictation to the focused text field (spec §5.1).
    AnchorToFocused,
    /// Releases the anchor: dictation goes to the focused window again.
    ReleaseAnchor,
    /// Reads back the field of the last dictation now to log corrections.
    ReviewLastDictation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PasteMethod {
    Clipboard,
    Reliable,
}

impl Default for PasteMethod {
    fn default() -> Self {
        if cfg!(target_os = "linux") {
            PasteMethod::Clipboard
        } else {
            PasteMethod::Reliable
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChunkingSettings {
    pub target_secs: f32,
    pub min_secs: f32,
    pub max_secs: f32,
    pub min_pause_ms: u32,
}

impl Default for ChunkingSettings {
    fn default() -> Self {
        ChunkingSettings {
            target_secs: 30.0,
            min_secs: 5.0,
            max_secs: 40.0,
            min_pause_ms: 100,
        }
    }
}

impl ChunkingSettings {
    /// Forces every value into its allowed range: target 5-30, then
    /// min 2..=target, then max target..=60, pause 50-1000 ms.
    pub fn clamped(self) -> Self {
        let d = ChunkingSettings::default();
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        let target = finite(self.target_secs, d.target_secs).clamp(5.0, 30.0);
        let min = finite(self.min_secs, d.min_secs).clamp(2.0, target);
        let max = finite(self.max_secs, d.max_secs).clamp(target, 60.0);
        ChunkingSettings {
            target_secs: target,
            min_secs: min,
            max_secs: max,
            min_pause_ms: self.min_pause_ms.clamp(50, 1000),
        }
    }
}

/// The dictation store (spec §4.3). Off by default: nothing is kept until
/// the user turns it on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingStoreSettings {
    /// Keep each dictation's audio and text on this computer.
    pub enabled: bool,
    /// Dictations older than this are deleted (1-3650).
    pub retention_days: u32,
    /// Encrypt what is stored (Windows DPAPI, current user).
    pub encrypt: bool,
    /// After this long a dictation's field is read back for corrections (§6).
    pub review_after_minutes: u32,
}

impl Default for RecordingStoreSettings {
    fn default() -> Self {
        RecordingStoreSettings {
            enabled: false,
            retention_days: 30,
            encrypt: true,
            review_after_minutes: 15,
        }
    }
}

impl RecordingStoreSettings {
    /// Forces the retention into 1-3650 days.
    pub fn clamped(mut self) -> Self {
        self.retention_days = self.retention_days.clamp(1, 3650);
        self
    }
}

/// Audio playback of stored dictations (spec §7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackSettings {
    /// How far Rewind / FastForward move, in milliseconds.
    pub seek_ms: u32,
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        PlaybackSettings { seek_ms: 3000 }
    }
}

/// What the notepad does with its text after sending it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClearAfterSend {
    #[default]
    Ask,
    Always,
    Never,
}

/// The typeface the notepad's editor uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotepadFont {
    #[default]
    Sans,
    Serif,
    Mono,
}

/// How big the floating microphone is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlaySize {
    Small,
    #[default]
    Medium,
    Large,
}

/// The dictation notepad (spec §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotepadSettings {
    /// Global shortcut that opens and closes the notepad; `None`: no shortcut.
    pub shortcut: Option<String>,
    pub always_on_top: bool,
    pub clear_after_send: ClearAfterSend,
    /// Mode for dictations into the notepad; `None`, or one the active
    /// profile doesn't have: the mode in use.
    pub mode: Option<String>,
    /// Underline misspelled words in the notepad.
    pub spellcheck: bool,
    /// Editor typeface (only the look; the text stays plain).
    pub font: NotepadFont,
    /// Editor text size in pixels.
    pub font_size: u8,
    /// Keep lines to a readable column instead of the full window width.
    pub page_width: bool,
    /// "Copy all" puts formatted text (HTML with a plain fallback) on the
    /// clipboard; off, plain text without Markdown markers.
    pub rich_copy: bool,
}

impl Default for NotepadSettings {
    fn default() -> Self {
        NotepadSettings {
            shortcut: None,
            always_on_top: true,
            clear_after_send: ClearAfterSend::Ask,
            mode: None,
            spellcheck: true,
            font: NotepadFont::Sans,
            font_size: 15,
            page_width: false,
            rich_copy: true,
        }
    }
}

/// Anchoring dictation to a text field (spec §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnchorSettings {
    /// Global shortcut that anchors to the focused field; `None`: no shortcut.
    pub shortcut: Option<String>,
    /// Whether a field reachable only by bringing its window to the front
    /// (focus hop, visible flicker) may be anchored.
    pub allow_focus_hop: bool,
}

impl Default for AnchorSettings {
    fn default() -> Self {
        AnchorSettings {
            shortcut: None,
            allow_focus_hop: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub microphone: Option<String>,
    pub shortcut: String,
    pub activation: Activation,
    pub model: Option<String>,
    /// Where the model runs: "auto", "cpu" or a GPU's [`DeviceInfo::key`].
    ///
    /// [`DeviceInfo::key`]: crate::engine::DeviceInfo::key
    pub compute_device: String,
    /// Registry ids in the user's preferred order on the Models page.
    pub model_order: Vec<String>,
    /// "auto" | "es" | "en"
    pub language: String,
    pub active_profile: String,
    pub autostart: bool,
    pub start_hidden: bool,
    /// Dark colours in every window.
    pub dark_mode: bool,
    /// Look for new versions of medict once a day.
    pub check_updates: bool,
    /// The version the user does not want to be told about.
    pub skipped_update: Option<String>,
    /// Floating microphone centre in physical desktop coordinates.
    pub overlay_position: Option<(i32, i32)>,
    /// Show the floating microphone (its menu can close it).
    pub overlay_visible: bool,
    pub overlay_size: OverlaySize,
    pub mute_while_recording: bool,
    pub chunking: ChunkingSettings,
    pub streaming_output: StreamingOutput,
    pub use_device_microphone: bool,
    /// Keyed by the dictation button's name ("Record", "Trigger", ...).
    /// An unmapped button is stored as `ButtonAction::None`: a missing one
    /// gets its default action on load (see [`with_default_buttons`]).
    #[serde(deserialize_with = "with_default_buttons")]
    pub button_map: BTreeMap<String, ButtonAction>,
    pub paste_method: PasteMethod,
    pub recording_store: RecordingStoreSettings,
    pub playback: PlaybackSettings,
    pub notepad: NotepadSettings,
    pub anchor: AnchorSettings,
    /// Saved contexts and instructions, shared by the profiles.
    pub prompts: PromptLibrary,
}

impl Default for Settings {
    fn default() -> Self {
        let button_map = [
            ("Record", ButtonAction::ToggleRecording),
            ("Trigger", ButtonAction::HoldToRecord),
            ("EndOfLetter", ButtonAction::StopAndPaste),
            ("Insert", ButtonAction::StopAndPaste),
            ("F4", ButtonAction::Cancel),
            ("F1", ButtonAction::NextMode),
            ("Play", ButtonAction::PlayDictationAudio),
            ("Stop", ButtonAction::StopPlayback),
            ("Rewind", ButtonAction::SeekBack),
            ("FastForward", ButtonAction::SeekForward),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        Settings {
            microphone: None,
            shortcut: if cfg!(target_os = "macos") {
                "option+space"
            } else {
                "ctrl+space"
            }
            .to_string(),
            activation: Activation::default(),
            model: None,
            compute_device: "auto".to_string(),
            model_order: Vec::new(),
            language: "auto".to_string(),
            active_profile: "general".to_string(),
            autostart: false,
            start_hidden: false,
            dark_mode: false,
            check_updates: true,
            skipped_update: None,
            overlay_position: None,
            overlay_visible: true,
            overlay_size: OverlaySize::default(),
            mute_while_recording: false,
            chunking: ChunkingSettings::default(),
            streaming_output: StreamingOutput::default(),
            use_device_microphone: false,
            button_map,
            paste_method: PasteMethod::default(),
            recording_store: RecordingStoreSettings::default(),
            playback: PlaybackSettings::default(),
            notepad: NotepadSettings::default(),
            anchor: AnchorSettings::default(),
            prompts: PromptLibrary::default(),
        }
    }
}

/// Writes `bytes` to a temp file next to `path`, then renames it over `path`.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut tmp_name = path
        .file_name()
        .context("path has no file name")?
        .to_owned();
    tmp_name.push(".tmp");
    let tmp = dir.join(tmp_name);
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// The saved button map over the default one, so a button whose default
/// came after the file was written (Play, Rewind, ...) still works.
fn with_default_buttons<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, ButtonAction>, D::Error> {
    let mut map = Settings::default().button_map;
    map.extend(BTreeMap::<String, ButtonAction>::deserialize(d)?);
    Ok(map)
}

/// Copies every field `edited` changed from `base` into `current`, leaving
/// the others as `current` has them (a change saved meanwhile by someone else
/// is kept). Destructured so a new field can't be forgotten.
pub(crate) fn apply_changes(base: &Settings, edited: &Settings, current: &mut Settings) {
    let Settings {
        microphone,
        shortcut,
        activation,
        model,
        compute_device,
        model_order,
        language,
        active_profile,
        autostart,
        start_hidden,
        dark_mode,
        check_updates,
        skipped_update,
        overlay_position,
        overlay_visible,
        overlay_size,
        mute_while_recording,
        chunking,
        streaming_output,
        use_device_microphone,
        button_map,
        paste_method,
        recording_store,
        playback,
        notepad,
        anchor,
        prompts,
    } = edited;
    macro_rules! take {
        ($($field:ident),*) => {
            $(if *$field != base.$field {
                current.$field = $field.clone();
            })*
        };
    }
    take!(
        microphone,
        shortcut,
        activation,
        model,
        compute_device,
        model_order,
        language,
        active_profile,
        autostart,
        start_hidden,
        dark_mode,
        check_updates,
        skipped_update,
        overlay_position,
        overlay_visible,
        overlay_size,
        mute_while_recording,
        chunking,
        streaming_output,
        use_device_microphone,
        button_map,
        paste_method,
        recording_store,
        playback,
        notepad,
        anchor,
        prompts
    );
}

/// What reading `settings.json` gave.
enum Loaded {
    /// The file's settings, or the defaults when there is none (or it was
    /// not valid JSON and was moved aside): saving may replace the file.
    Writable(Box<Settings>),
    /// The file exists but could not be read: it must never be replaced by
    /// settings that didn't come from it. The error, for the notice.
    Unreadable(String),
}

/// Reads `path`. Only a missing file means "use the defaults"; a file that
/// can't be read (permissions, locked, not UTF-8) is copied to `.bad` when
/// its bytes can be read, reported, and left in place.
fn read_settings(host: &Host, path: &Path) -> Loaded {
    let mut bad = path.to_path_buf().into_os_string();
    bad.push(".bad");
    let bad = PathBuf::from(bad);
    let unreadable = |error: String| {
        log::error!("Settings file {} unreadable: {error}", path.display());
        host.notice(
            Notice::new(NoticeCode::InvalidConfig)
                .with_detail(format!("{}: {error}", path.display())),
        );
        Loaded::Unreadable(error)
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Loaded::Writable(Box::default())
        }
        Err(e) => return unreadable(e.to_string()),
    };
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => {
            if let Err(copy) = std::fs::write(&bad, e.as_bytes()) {
                log::warn!("Could not copy {} aside: {copy}", path.display());
            }
            return unreadable(format!("not valid UTF-8 ({e})"));
        }
    };
    match serde_json::from_str::<Settings>(&text) {
        Ok(mut s) => {
            s.chunking = s.chunking.clamped();
            s.recording_store = s.recording_store.clamped();
            Loaded::Writable(Box::new(s))
        }
        Err(_) => {
            let _ = std::fs::rename(path, &bad);
            host.notice(
                Notice::new(NoticeCode::InvalidConfig).with_detail(path.display().to_string()),
            );
            Loaded::Writable(Box::default())
        }
    }
}

struct Current {
    settings: Settings,
    /// Set while the file on disk couldn't be read: nothing is saved over it
    /// until a later read succeeds.
    unreadable: bool,
}

struct StoreInner {
    host: Host,
    path: PathBuf,
    current: Mutex<Current>,
}

/// Cheap to clone; all clones share the same settings.
#[derive(Clone)]
pub struct SettingsStore {
    inner: Arc<StoreInner>,
}

impl SettingsStore {
    pub fn load(host: &Host) -> SettingsStore {
        let path = host.paths().data_dir.join("settings.json");
        let current = match read_settings(host, &path) {
            Loaded::Writable(settings) => Current {
                settings: *settings,
                unreadable: false,
            },
            Loaded::Unreadable(_) => Current {
                settings: Settings::default(),
                unreadable: true,
            },
        };
        SettingsStore {
            inner: Arc::new(StoreInner {
                host: host.clone(),
                path,
                current: Mutex::new(current),
            }),
        }
    }

    pub fn get(&self) -> Settings {
        self.lock().settings.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Current> {
        self.inner.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Applies `f` to the current settings, clamps, saves atomically and
    /// emits `SettingsChanged`. If saving fails the in-memory settings are
    /// left unchanged. While the file on disk is unreadable, it is read
    /// again first; if it still can't be, nothing is saved (an
    /// `InvalidConfig` notice and an error).
    pub fn update(&self, f: impl FnOnce(&mut Settings)) -> Result<Settings> {
        let mut guard = self.lock();
        if guard.unreadable {
            match read_settings(&self.inner.host, &self.inner.path) {
                Loaded::Writable(settings) => {
                    *guard = Current {
                        settings: *settings,
                        unreadable: false,
                    };
                }
                Loaded::Unreadable(e) => {
                    anyhow::bail!(
                        "{} can't be read ({e}); not saving over it",
                        self.inner.path.display()
                    );
                }
            }
        }
        let mut next = guard.settings.clone();
        f(&mut next);
        next.chunking = next.chunking.clamped();
        next.recording_store = next.recording_store.clamped();
        let json = serde_json::to_vec_pretty(&next)?;
        atomic_write(&self.inner.path, &json)?;
        guard.settings = next.clone();
        drop(guard);
        self.inner.host.emit(CoreEvent::SettingsChanged);
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn floating_position_survives_restart_and_independent_edits() {
        let base: Settings = serde_json::from_str("{}").expect("legacy settings");
        assert_eq!(base.overlay_position, None);
        assert!(base.overlay_visible);
        assert_eq!(base.overlay_size, OverlaySize::Medium);
        let mut current = base.clone();
        let mut dragged = base.clone();
        dragged.overlay_position = Some((-750, 948));
        apply_changes(&base, &dragged, &mut current);
        let mut edited = base.clone();
        edited.dark_mode = true;
        apply_changes(&base, &edited, &mut current);
        let json = serde_json::to_string(&current).expect("save");
        let mut restored: Settings = serde_json::from_str(&json).expect("load");
        assert_eq!(restored.overlay_position, dragged.overlay_position);
        apply_changes(&dragged, &base, &mut restored);
        assert_eq!(restored.overlay_position, None);
        assert!(restored.dark_mode);
    }

    use super::*;

    #[test]
    fn old_settings_files_still_load() {
        // A file from before the notepad: no playback/notepad sections, and a
        // button map with only the old actions.
        let old = r#"{"shortcut":"ctrl+space","button_map":{"Record":"ToggleRecording",
            "F1":"NextProfile","F2":{"SetProfile":"cardio"},"F3":"None"}}"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert_eq!(s.button_map["Record"], ButtonAction::ToggleRecording);
        assert_eq!(
            s.button_map["F2"],
            ButtonAction::SetProfile("cardio".into())
        );
        assert_eq!(s.button_map["F1"], ButtonAction::NextMode);
        assert_eq!(s.playback.seek_ms, 3000);
        // Buttons the file doesn't name get their defaults; "None" stays.
        assert_eq!(s.button_map["Play"], ButtonAction::PlayDictationAudio);
        assert_eq!(s.button_map["FastForward"], ButtonAction::SeekForward);
        assert_eq!(s.button_map["F3"], ButtonAction::None);
        assert_eq!(s.notepad, NotepadSettings::default());
    }

    #[test]
    fn new_actions_round_trip() {
        let s = Settings::default();
        assert_eq!(s.button_map["Play"], ButtonAction::PlayDictationAudio);
        assert_eq!(s.button_map["Rewind"], ButtonAction::SeekBack);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"clear_after_send\":\"ask\""));
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }
}
