//! Persistent user settings (`settings.json`).

use crate::events::{CoreEvent, Notice, NoticeCode};
use crate::host::Host;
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
    NextProfile,
    SetProfile(String),
    None,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub microphone: Option<String>,
    pub shortcut: String,
    pub activation: Activation,
    pub model: Option<String>,
    /// "auto" | "es" | "en"
    pub language: String,
    pub active_profile: String,
    pub autostart: bool,
    pub start_hidden: bool,
    pub mute_while_recording: bool,
    pub chunking: ChunkingSettings,
    pub streaming_output: StreamingOutput,
    pub use_device_microphone: bool,
    /// Keyed by the dictation button's name ("Record", "Trigger", ...).
    pub button_map: BTreeMap<String, ButtonAction>,
    pub paste_method: PasteMethod,
}

impl Default for Settings {
    fn default() -> Self {
        let button_map = [
            ("Record", ButtonAction::ToggleRecording),
            ("Trigger", ButtonAction::HoldToRecord),
            ("EndOfLetter", ButtonAction::StopAndPaste),
            ("Insert", ButtonAction::StopAndPaste),
            ("F4", ButtonAction::Cancel),
            ("F1", ButtonAction::NextProfile),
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
            language: "auto".to_string(),
            active_profile: "general".to_string(),
            autostart: false,
            start_hidden: false,
            mute_while_recording: false,
            chunking: ChunkingSettings::default(),
            streaming_output: StreamingOutput::default(),
            use_device_microphone: false,
            button_map,
            paste_method: PasteMethod::default(),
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

struct StoreInner {
    host: Host,
    path: PathBuf,
    current: Mutex<Settings>,
}

/// Cheap to clone; all clones share the same settings.
#[derive(Clone)]
pub struct SettingsStore {
    inner: Arc<StoreInner>,
}

impl SettingsStore {
    pub fn load(host: &Host) -> SettingsStore {
        let path = host.paths().data_dir.join("settings.json");
        let settings = match std::fs::read_to_string(&path) {
            Err(_) => Settings::default(),
            Ok(text) => match serde_json::from_str::<Settings>(&text) {
                Ok(mut s) => {
                    s.chunking = s.chunking.clamped();
                    s
                }
                Err(_) => {
                    let mut bad = path.clone().into_os_string();
                    bad.push(".bad");
                    let _ = std::fs::rename(&path, PathBuf::from(bad));
                    host.notice(
                        Notice::new(NoticeCode::InvalidConfig)
                            .with_detail(path.display().to_string()),
                    );
                    Settings::default()
                }
            },
        };
        SettingsStore {
            inner: Arc::new(StoreInner {
                host: host.clone(),
                path,
                current: Mutex::new(settings),
            }),
        }
    }

    pub fn get(&self) -> Settings {
        self.inner.current.lock().unwrap().clone()
    }

    /// Applies `f`, clamps, saves atomically and emits `SettingsChanged`.
    /// If saving fails the in-memory settings are left unchanged.
    pub fn update(&self, f: impl FnOnce(&mut Settings)) -> Result<Settings> {
        let mut guard = self.inner.current.lock().unwrap();
        let mut next = guard.clone();
        f(&mut next);
        next.chunking = next.chunking.clamped();
        let json = serde_json::to_vec_pretty(&next)?;
        atomic_write(&self.inner.path, &json)?;
        *guard = next.clone();
        drop(guard);
        self.inner.host.emit(CoreEvent::SettingsChanged);
        Ok(next)
    }
}
