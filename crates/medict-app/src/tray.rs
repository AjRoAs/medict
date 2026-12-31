//! What the tray shows: the dictation state, the active notice and the
//! lists of profiles and modes. `TrayModel` is plain state the wiring thread updates; it is
//! pushed into the Slint `Tray` on the event loop.

use crate::{NoticeKind, ProfileItem, Tray, TrayState};
use medict_core::target::Target;
use medict_core::{CoreEvent, DictationState, NoticeCode, Profile};
use slint::{ModelRc, VecModel};
use std::rc::Rc;

/// The tray's state, kept off the UI thread.
#[derive(Debug, Clone)]
pub struct TrayModel {
    pub state: DictationState,
    /// Active notices, oldest first. The tray shows the newest.
    notices: Vec<NoticeCode>,
    /// Dictation goes into the notepad.
    pub notepad: bool,
    /// The anchored application, if any.
    pub anchor: Option<String>,
    /// medict reacts to shortcuts and devices.
    pub enabled: bool,
}

impl Default for TrayModel {
    fn default() -> Self {
        TrayModel {
            state: DictationState::Idle,
            notices: Vec::new(),
            notepad: false,
            anchor: None,
            enabled: true,
        }
    }
}

impl TrayModel {
    /// Applies an event; `true` when what the tray shows changed.
    pub fn on_event(&mut self, event: &CoreEvent) -> bool {
        match event {
            CoreEvent::State(s) => {
                let changed = tray_state(*s) != tray_state(self.state);
                self.state = *s;
                changed
            }
            CoreEvent::Notice(n) => {
                self.notices.retain(|c| *c != n.code);
                self.notices.push(n.code);
                true
            }
            CoreEvent::NoticeCleared(code) => {
                let before = self.notices.len();
                self.notices.retain(|c| c != code);
                before != self.notices.len()
            }
            CoreEvent::DestinationChanged(target) => {
                let notepad = *target == Target::Notepad;
                let anchor = match target {
                    Target::Anchored(a) => Some(app_name(&a.app).to_string()),
                    _ => None,
                };
                let changed = self.notepad != notepad || self.anchor != anchor;
                self.notepad = notepad;
                self.anchor = anchor;
                changed
            }
            CoreEvent::EnabledChanged(on) => {
                self.enabled = *on;
                true
            }
            _ => false,
        }
    }

    pub fn tray_state(&self) -> TrayState {
        tray_state(self.state)
    }

    pub fn notice(&self) -> NoticeKind {
        self.notices
            .last()
            .map_or(NoticeKind::None, |c| notice_kind(*c))
    }
}

fn tray_state(state: DictationState) -> TrayState {
    match state {
        DictationState::Idle => TrayState::Idle,
        DictationState::Recording => TrayState::Recording,
        DictationState::Transcribing | DictationState::Pasting => TrayState::Transcribing,
    }
}

/// Each code's entry in the Slint `NoticeKind` (which holds the titles).
pub fn notice_kind(code: NoticeCode) -> NoticeKind {
    match code {
        NoticeCode::NoModelSelected => NoticeKind::NoModelSelected,
        NoticeCode::ModelLoadFailed => NoticeKind::ModelLoadFailed,
        NoticeCode::MicrophoneUnavailable => NoticeKind::MicrophoneUnavailable,
        NoticeCode::MicrophoneSilent => NoticeKind::MicrophoneSilent,
        NoticeCode::TranscriptionFailed => NoticeKind::TranscriptionFailed,
        NoticeCode::PasteFailed => NoticeKind::PasteFailed,
        NoticeCode::DownloadFailed => NoticeKind::DownloadFailed,
        NoticeCode::ConversionFailed => NoticeKind::ConversionFailed,
        NoticeCode::DeviceDisconnected => NoticeKind::DeviceDisconnected,
        NoticeCode::UndoUnavailable => NoticeKind::UndoUnavailable,
        NoticeCode::FocusChangedDuringProgressive => NoticeKind::FocusChangedDuringProgressive,
        NoticeCode::InvalidConfig => NoticeKind::InvalidConfig,
        NoticeCode::ShortcutUnavailable => NoticeKind::ShortcutUnavailable,
        NoticeCode::ProgressiveIncomplete => NoticeKind::ProgressiveIncomplete,
        NoticeCode::StoreWriteFailed => NoticeKind::StoreWriteFailed,
        NoticeCode::NotepadSendFailed => NoticeKind::NotepadSendFailed,
        NoticeCode::NoAudioForText => NoticeKind::NoAudioForText,
        NoticeCode::AnchorLost => NoticeKind::AnchorLost,
        NoticeCode::AnchorInsertFailed => NoticeKind::AnchorInsertFailed,
        NoticeCode::AnchorElevated => NoticeKind::AnchorElevated,
        NoticeCode::AnchorUnavailable => NoticeKind::AnchorUnavailable,
        NoticeCode::AdapterNotApplied => NoticeKind::AdapterNotApplied,
        NoticeCode::TrainingFailed => NoticeKind::TrainingFailed,
    }
}

/// An executable's name without `.exe`, for the tray and the pill.
pub fn app_name(exe: &str) -> &str {
    let cut = exe.len().saturating_sub(4);
    match exe.get(cut..) {
        Some(ext) if ext.eq_ignore_ascii_case(".exe") => &exe[..cut],
        _ => exe,
    }
}

/// Rows for the "Profile ▸" submenu.
fn profile_items(profiles: &[Profile], active: &str) -> Vec<ProfileItem> {
    profiles
        .iter()
        .map(|p| ProfileItem {
            id: p.id.as_str().into(),
            name: p.name.as_str().into(),
            active: p.id == active,
        })
        .collect()
}

/// Rows for the "Mode ▸" submenu: a mode's name is its id.
fn mode_items(profile: &Profile) -> Vec<ProfileItem> {
    profile
        .modes()
        .iter()
        .map(|m| ProfileItem {
            id: m.name.as_str().into(),
            name: m.name.as_str().into(),
            active: m.name == profile.mode,
        })
        .collect()
}

/// Pushes the model into the tray. Runs on the UI thread.
pub fn apply(tray: &Tray, model: &TrayModel) {
    tray.set_state(model.tray_state());
    tray.set_notice(model.notice());
    tray.set_notepad(model.notepad);
    tray.set_active(model.enabled);
    tray.set_anchor(model.anchor.clone().unwrap_or_default().into());
    tray.set_light_taskbar(light_taskbar());
}

/// Replaces the profile and mode submenus. A fresh model recreates the menu
/// items, so each `checked` follows what is in use now.
pub fn apply_profiles(tray: &Tray, profiles: &[Profile], active: &Profile) {
    let rows = |items| ModelRc::from(Rc::new(VecModel::from(items)));
    tray.set_profiles(rows(profile_items(profiles, &active.id)));
    tray.set_modes(rows(mode_items(active)));
}

/// Whether the taskbar is light (dark tray glyphs). On Windows the tray sits
/// on the taskbar, which follows the *system* theme (`SystemUsesLightTheme`),
/// not the apps' theme.
#[cfg(windows)]
pub fn light_taskbar() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize")
        .and_then(|k| k.get_value::<u32, _>("SystemUsesLightTheme"))
        .is_ok_and(|v| v == 1)
}

/// Elsewhere the panel is assumed dark (light glyphs) until Task 16 adds a
/// theme setting.
#[cfg(not(windows))]
pub fn light_taskbar() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use medict_core::Notice;

    #[test]
    fn newest_notice_shows_until_cleared() {
        let mut m = TrayModel::default();
        assert_eq!(m.notice(), NoticeKind::None);
        assert!(m.on_event(&CoreEvent::Notice(Notice::new(NoticeCode::NoModelSelected))));
        assert!(m.on_event(&CoreEvent::Notice(Notice::new(NoticeCode::PasteFailed))));
        assert_eq!(m.notice(), NoticeKind::PasteFailed);
        assert!(m.on_event(&CoreEvent::NoticeCleared(NoticeCode::PasteFailed)));
        assert_eq!(m.notice(), NoticeKind::NoModelSelected);
        // Cleared twice: idempotent, nothing changes.
        assert!(!m.on_event(&CoreEvent::NoticeCleared(NoticeCode::PasteFailed)));
        assert!(m.on_event(&CoreEvent::NoticeCleared(NoticeCode::NoModelSelected)));
        assert_eq!(m.notice(), NoticeKind::None);
    }

    #[test]
    fn pasting_shows_as_transcribing() {
        let mut m = TrayModel::default();
        assert!(m.on_event(&CoreEvent::State(DictationState::Recording)));
        assert_eq!(m.tray_state(), TrayState::Recording);
        assert!(m.on_event(&CoreEvent::State(DictationState::Transcribing)));
        assert!(!m.on_event(&CoreEvent::State(DictationState::Pasting)));
        assert_eq!(m.tray_state(), TrayState::Transcribing);
        assert!(m.on_event(&CoreEvent::State(DictationState::Idle)));
        assert_eq!(m.tray_state(), TrayState::Idle);
    }

    #[test]
    fn profile_items_mark_the_active_one() {
        let mut cardio = Profile::general();
        cardio.id = "cardio".into();
        cardio.name = "Cardiología".into();
        let items = profile_items(&[Profile::general(), cardio], "cardio");
        assert_eq!(items.len(), 2);
        assert!(!items[0].active);
        assert!(items[1].active);
        assert_eq!(items[1].name, "Cardiología");

        let mut p = Profile::general();
        p.add_mode("Informes");
        let modes = mode_items(&p);
        assert!(!modes[0].active);
        assert!(modes[1].active);
        assert_eq!(modes[1].id, "Informes");
    }
}
