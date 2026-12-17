//! Connects the core, the dictation devices and the UI (spec §3.3).
//!
//! Two threads:
//! * `core-events` reads [`CoreEvent`]s, drives the device LEDs and pushes
//!   the tray's state onto the Slint event loop;
//! * `device-events` reads [`DeviceEvent`]s and turns buttons into
//!   dictation inputs with `Settings.button_map`.
//!
//! Both hold only weak references, so `main` keeps the sole strong
//! `Arc<Core>` and can call `Core::shutdown` at exit.

use crate::format_ui;
use crate::notepad;
use crate::overlay::OverlayHandle;
use crate::prompts_ui;
use crate::settings_ui;
use crate::tray::{self, TrayModel};
use crate::wizard_ui;
use crate::Tray;
use log::{debug, info, warn};
use medict_core::{
    ButtonAction, Core, CoreEvent, DictationInput, DictationState, InputSource, Notice, NoticeCode,
    Profile,
};
use medict_devices::{DeviceEvent, DeviceId, DeviceInfo, DeviceMonitor, DictationButton, Led};
use std::collections::BTreeMap;
use std::sync::{mpsc, Arc, Mutex, Weak};

/// What a device button asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ButtonCommand {
    Input(DictationInput),
    NextProfile,
    SetProfile(String),
    ToggleNotepad,
    Play,
    ReviewLast,
    StopPlayback,
    /// Seek back (`true`) or forward by `playback.seek_ms`.
    Seek {
        back: bool,
    },
}

/// Translates a button edge with `Settings.button_map` (keyed by the
/// button's `Display` name). Unmapped buttons give `None`.
///
/// `StopAndPaste` sends a `Toggle` while recording: a `Toggle` stops any
/// session, whereas a device `Release` is ignored by the locked session a
/// `ToggleRecording` button (the default `Record`) starts.
pub fn map_button(
    map: &BTreeMap<String, ButtonAction>,
    device: &DeviceId,
    button: DictationButton,
    pressed: bool,
    recording: bool,
) -> Option<ButtonCommand> {
    let source = || InputSource::Device(device.clone());
    let input = |i: DictationInput| Some(ButtonCommand::Input(i));
    match (map.get(&button.to_string())?, pressed) {
        (ButtonAction::HoldToRecord, true) => input(DictationInput::Press(source())),
        (ButtonAction::HoldToRecord, false) => input(DictationInput::Release(source())),
        (ButtonAction::ToggleRecording, true) => input(DictationInput::Toggle(source())),
        (ButtonAction::StopAndPaste, true) if recording => input(DictationInput::Toggle(source())),
        (ButtonAction::Cancel, true) => input(DictationInput::Cancel(source())),
        (ButtonAction::NextProfile, true) => Some(ButtonCommand::NextProfile),
        (ButtonAction::SetProfile(id), true) => Some(ButtonCommand::SetProfile(id.clone())),
        (ButtonAction::ToggleNotepad, true) => Some(ButtonCommand::ToggleNotepad),
        (ButtonAction::PlayDictationAudio, true) => Some(ButtonCommand::Play),
        (ButtonAction::StopPlayback, true) => Some(ButtonCommand::StopPlayback),
        (ButtonAction::SeekBack, true) => Some(ButtonCommand::Seek { back: true }),
        (ButtonAction::SeekForward, true) => Some(ButtonCommand::Seek { back: false }),
        (ButtonAction::AnchorToFocused, true) => input(DictationInput::Anchor(source())),
        (ButtonAction::ReleaseAnchor, true) => input(DictationInput::ReleaseAnchor(source())),
        (ButtonAction::ReviewLastDictation, true) => Some(ButtonCommand::ReviewLast),
        _ => None,
    }
}

/// The profile after `active` in list order, wrapping around (the first one
/// when `active` isn't in the list).
pub fn next_profile_id(profiles: &[Profile], active: &str) -> Option<String> {
    let next = match profiles.iter().position(|p| p.id == active) {
        Some(i) => (i + 1) % profiles.len(),
        None => 0,
    };
    profiles.get(next).map(|p| p.id.clone())
}

/// Which device owns the current recording, for the disconnect rule.
#[derive(Debug, Default)]
pub struct DeviceSession {
    recording: bool,
    /// The device whose button last asked to start a recording.
    starter: Option<DeviceId>,
    /// The device that started the recording in progress.
    owner: Option<DeviceId>,
}

impl DeviceSession {
    pub fn recording(&self) -> bool {
        self.recording
    }

    /// A device sent `input`.
    pub fn on_device_input(&mut self, device: &DeviceId, input: &DictationInput) {
        if !self.recording && matches!(input, DictationInput::Press(_) | DictationInput::Toggle(_))
        {
            self.starter = Some(device.clone());
        }
    }

    pub fn on_state(&mut self, state: DictationState) {
        match state {
            DictationState::Recording => {
                if !self.recording {
                    self.owner = self.starter.take();
                }
                self.recording = true;
            }
            DictationState::Idle => {
                self.recording = false;
                self.owner = None;
                self.starter = None;
            }
            DictationState::Transcribing | DictationState::Pasting => {
                self.recording = false;
                self.owner = None;
            }
        }
    }

    /// `device` went away: whether that cancels the recording.
    pub fn disconnect_cancels(&self, device: &DeviceId) -> bool {
        self.recording && self.owner.as_ref() == Some(device)
    }
}

/// Starts the wiring threads. They end when their channel closes.
pub fn run(
    core: Weak<Core>,
    core_events: crossbeam_channel::Receiver<CoreEvent>,
    monitor: Weak<DeviceMonitor>,
    device_events: mpsc::Receiver<DeviceEvent>,
    tray: slint::Weak<Tray>,
    overlay: OverlayHandle,
    (settings, wizard): (settings_ui::Handle, wizard_ui::Handle),
) {
    let session = Arc::new(Mutex::new(DeviceSession::default()));

    {
        let (core, monitor, session) = (core.clone(), monitor.clone(), Arc::clone(&session));
        let settings = Arc::clone(&settings);
        std::thread::Builder::new()
            .name("core-events".into())
            .spawn(move || {
                core_event_loop(
                    core,
                    core_events,
                    monitor,
                    session,
                    tray,
                    overlay,
                    (settings, wizard),
                )
            })
            .expect("spawning the core event thread");
    }
    std::thread::Builder::new()
        .name("device-events".into())
        .spawn(move || device_event_loop(core, device_events, monitor, session, settings))
        .expect("spawning the device event thread");
}

fn lock(session: &Mutex<DeviceSession>) -> std::sync::MutexGuard<'_, DeviceSession> {
    session.lock().unwrap_or_else(|e| e.into_inner())
}

fn core_event_loop(
    core: Weak<Core>,
    events: crossbeam_channel::Receiver<CoreEvent>,
    monitor: Weak<DeviceMonitor>,
    session: Arc<Mutex<DeviceSession>>,
    tray: slint::Weak<Tray>,
    overlay: OverlayHandle,
    (settings, wizard): (settings_ui::Handle, wizard_ui::Handle),
) {
    let mut model = TrayModel::default();
    for event in events {
        overlay.event(&event);
        settings.core_event(&event);
        wizard.core_event(&event);
        notepad::core_event(&event);
        prompts_ui::core_event(&event);
        format_ui::core_event(&event);
        match &event {
            CoreEvent::State(state) => {
                info!("Dictation state: {state:?}");
                lock(&session).on_state(*state);
                show_led(&core, &monitor, *state == DictationState::Recording);
            }
            CoreEvent::EnabledChanged(_) => {
                show_led(&core, &monitor, lock(&session).recording());
            }
            CoreEvent::Notice(n) => warn!("Notice {:?} ({:?}): {:?}", n.code, n.level, n.detail),
            CoreEvent::NoticeCleared(code) => debug!("Notice cleared: {code:?}"),
            CoreEvent::Pasted { text } => info!("Pasted {} characters", text.chars().count()),
            // Only the overlay uses these (it got them above).
            CoreEvent::Level(_) | CoreEvent::Spectrum(_) | CoreEvent::LiveText { .. } => {}
            CoreEvent::SettingsChanged | CoreEvent::ProfilesChanged => {
                if let Some(core) = core.upgrade() {
                    let items = tray::profile_items(&core.profiles(), &core.active_profile().id);
                    let _ = tray.upgrade_in_event_loop(move |t| tray::apply_profiles(&t, items));
                }
            }
            CoreEvent::DownloadProgress { .. }
            | CoreEvent::ModelsChanged
            | CoreEvent::Training(_) => {}
            CoreEvent::DestinationChanged(target) => info!("Dictation destination: {target:?}"),
        }
        if model.on_event(&event) {
            let snapshot = model.clone();
            let _ = tray.upgrade_in_event_loop(move |t| tray::apply(&t, &snapshot));
        }
    }
    debug!("Core event channel closed");
}

/// Red while listening, blinking green while medict is open, dark while it
/// is disabled.
fn led_for(recording: bool, enabled: bool) -> Led {
    match (enabled, recording) {
        (false, _) => Led::Off,
        (true, true) => Led::Record,
        (true, false) => Led::Standby,
    }
}

/// Shows the LED for the current state on every connected device.
fn show_led(core: &Weak<Core>, monitor: &Weak<DeviceMonitor>, recording: bool) {
    let (Some(core), Some(monitor)) = (core.upgrade(), monitor.upgrade()) else {
        return;
    };
    let led = led_for(recording, core.enabled());
    for device in monitor.connected() {
        monitor.set_led(&device.id, led);
    }
}

fn device_event_loop(
    core: Weak<Core>,
    events: mpsc::Receiver<DeviceEvent>,
    monitor: Weak<DeviceMonitor>,
    session: Arc<Mutex<DeviceSession>>,
    settings: settings_ui::Handle,
) {
    for event in events {
        settings.device_event(&event);
        let Some(core) = core.upgrade() else { break };
        match event {
            DeviceEvent::Connected(info) => {
                info!(
                    "Dictation device connected: {} ({:04x}:{:04x}, profile {}, verified {})",
                    info.name, info.vendor_id, info.product_id, info.profile, info.verified
                );
                let led = led_for(lock(&session).recording(), core.enabled());
                if let Some(monitor) = monitor.upgrade() {
                    monitor.set_led(&info.id, led);
                }
                if core.settings().use_device_microphone {
                    select_device_microphone(&core, &info);
                }
            }
            DeviceEvent::Disconnected(id) => {
                info!("Dictation device disconnected: {id}");
                if lock(&session).disconnect_cancels(&id) {
                    core.input(DictationInput::Cancel(InputSource::Device(id)));
                    core.notice(Notice::new(NoticeCode::DeviceDisconnected));
                }
            }
            DeviceEvent::Button {
                device,
                button,
                pressed,
            } => {
                debug!(
                    "Button {button} {} on {device}",
                    if pressed { "down" } else { "up" }
                );
                // Disabled: only releases count, to end what a press started.
                if pressed && !core.enabled() {
                    continue;
                }
                let recording = lock(&session).recording();
                let command = map_button(
                    &core.settings().button_map,
                    &device,
                    button,
                    pressed,
                    recording,
                );
                match command {
                    Some(ButtonCommand::Input(input)) => {
                        lock(&session).on_device_input(&device, &input);
                        core.input(input);
                    }
                    Some(ButtonCommand::NextProfile) => {
                        let active = core.active_profile().id;
                        if let Some(next) = next_profile_id(&core.profiles(), &active) {
                            set_profile(&core, &next);
                        }
                    }
                    Some(ButtonCommand::SetProfile(id)) => set_profile(&core, &id),
                    Some(ButtonCommand::ToggleNotepad) => notepad::toggle(),
                    Some(ButtonCommand::Play) => {
                        // Reading another app's field may wait on it: off this loop.
                        let core = Arc::downgrade(&core);
                        std::thread::spawn(move || {
                            if core.upgrade().is_some_and(|c| !c.play_at_focus()) {
                                notepad::play();
                            }
                        });
                    }
                    Some(ButtonCommand::StopPlayback) => core.playback().stop(),
                    Some(ButtonCommand::ReviewLast) => {
                        // Reads another app's field: off this loop.
                        let core = Arc::downgrade(&core);
                        std::thread::spawn(move || {
                            if let Some(core) = core.upgrade() {
                                core.review_last();
                            }
                        });
                    }
                    Some(ButtonCommand::Seek { back }) => {
                        let ms = i64::from(core.settings().playback.seek_ms);
                        core.playback().seek(if back { -ms } else { ms });
                    }
                    None => {}
                }
            }
            DeviceEvent::RawReport { device, bytes } => {
                debug!("Raw report from {device}: {bytes:02x?}");
            }
        }
    }
    debug!("Device event channel closed");
}

fn set_profile(core: &Core, id: &str) {
    match core.set_active_profile(id) {
        Ok(()) => info!("Active profile: {id}"),
        Err(e) => warn!("Selecting profile {id}: {e:#}"),
    }
}

/// Best effort: use the microphone whose name contains the device's name.
fn select_device_microphone(core: &Core, info: &DeviceInfo) {
    let wanted = info.name.to_lowercase();
    let found = core
        .audio_devices()
        .into_iter()
        .find(|d| d.name.to_lowercase().contains(&wanted));
    let Some(mic) = found else {
        info!(
            "No input device matches {:?}; keeping the current microphone",
            info.name
        );
        return;
    };
    if core.settings().microphone.as_deref() == Some(mic.name.as_str()) {
        return;
    }
    info!("Using the dictation device's microphone: {}", mic.name);
    if let Err(e) = core.update_settings(|s| s.microphone = Some(mic.name.clone())) {
        warn!("Selecting microphone {}: {e:#}", mic.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medict_core::Settings;

    fn dev() -> DeviceId {
        "0911:0c1d:abc".to_string()
    }

    fn map(button: DictationButton, pressed: bool, recording: bool) -> Option<ButtonCommand> {
        map_button(
            &Settings::default().button_map,
            &dev(),
            button,
            pressed,
            recording,
        )
    }

    fn input(i: DictationInput) -> Option<ButtonCommand> {
        Some(ButtonCommand::Input(i))
    }

    fn src() -> InputSource {
        InputSource::Device(dev())
    }

    #[test]
    fn button_mapping() {
        // Trigger is HoldToRecord: press and release.
        assert_eq!(
            map(DictationButton::Trigger, true, false),
            input(DictationInput::Press(src()))
        );
        assert_eq!(
            map(DictationButton::Trigger, false, true),
            input(DictationInput::Release(src()))
        );
        // Record is ToggleRecording: only the press counts.
        assert_eq!(
            map(DictationButton::Record, true, false),
            input(DictationInput::Toggle(src()))
        );
        assert_eq!(map(DictationButton::Record, false, true), None);
        // F4 cancels on press.
        assert_eq!(
            map(DictationButton::F4, true, true),
            input(DictationInput::Cancel(src()))
        );
        assert_eq!(map(DictationButton::F4, false, true), None);
        // F1 moves to the next profile.
        assert_eq!(
            map(DictationButton::F1, true, false),
            Some(ButtonCommand::NextProfile)
        );
        assert_eq!(map(DictationButton::F1, false, false), None);
    }

    #[test]
    fn stop_and_paste_only_stops_a_running_recording() {
        // A Toggle stops any session (a Release would be ignored by a
        // session a Toggle started).
        assert_eq!(
            map(DictationButton::EndOfLetter, true, true),
            input(DictationInput::Toggle(src()))
        );
        assert_eq!(map(DictationButton::EndOfLetter, true, false), None);
        assert_eq!(map(DictationButton::EndOfLetter, false, true), None);
    }

    #[test]
    fn playback_buttons_by_default() {
        assert_eq!(
            map(DictationButton::Play, true, false),
            Some(ButtonCommand::Play)
        );
        assert_eq!(map(DictationButton::Play, false, false), None);
        assert_eq!(
            map(DictationButton::Stop, true, false),
            Some(ButtonCommand::StopPlayback)
        );
        assert_eq!(
            map(DictationButton::Rewind, true, false),
            Some(ButtonCommand::Seek { back: true })
        );
        assert_eq!(
            map(DictationButton::FastForward, true, false),
            Some(ButtonCommand::Seek { back: false })
        );
    }

    #[test]
    fn unknown_and_unmapped_buttons_are_ignored() {
        assert_eq!(map(DictationButton::F3, true, false), None);
        assert_eq!(map(DictationButton::Other(7), true, false), None);
        let mut m = BTreeMap::new();
        m.insert("Record".to_string(), ButtonAction::None);
        m.insert("F2".to_string(), ButtonAction::SetProfile("cardio".into()));
        assert_eq!(
            map_button(&m, &dev(), DictationButton::Record, true, false),
            None
        );
        assert_eq!(
            map_button(&m, &dev(), DictationButton::F2, true, false),
            Some(ButtonCommand::SetProfile("cardio".into()))
        );
    }

    #[test]
    fn only_the_device_that_started_the_recording_cancels_it() {
        let other: DeviceId = "0554:1001:x".into();
        let mut s = DeviceSession::default();
        s.on_device_input(&dev(), &DictationInput::Toggle(src()));
        s.on_state(DictationState::Recording);
        assert!(s.disconnect_cancels(&dev()));
        assert!(!s.disconnect_cancels(&other));
        s.on_state(DictationState::Transcribing);
        assert!(!s.disconnect_cancels(&dev()));
        s.on_state(DictationState::Idle);

        // A keyboard-started recording belongs to no device.
        s.on_state(DictationState::Recording);
        assert!(!s.disconnect_cancels(&dev()));
        s.on_state(DictationState::Idle);

        // A device start that failed (Idle without Recording) is forgotten.
        s.on_device_input(&dev(), &DictationInput::Press(src()));
        s.on_state(DictationState::Idle);
        s.on_state(DictationState::Recording);
        assert!(!s.disconnect_cancels(&dev()));
    }

    #[test]
    fn led_follows_listening_and_enabled() {
        assert_eq!(led_for(true, true), Led::Record);
        assert_eq!(led_for(false, true), Led::Standby);
        assert_eq!(led_for(true, false), Led::Off);
        assert_eq!(led_for(false, false), Led::Off);
    }

    #[test]
    fn next_profile_cycles() {
        let p = |id: &str| Profile {
            id: id.into(),
            ..Profile::general()
        };
        let profiles = vec![p("a"), p("b"), p("c")];
        assert_eq!(next_profile_id(&profiles, "a").as_deref(), Some("b"));
        assert_eq!(next_profile_id(&profiles, "c").as_deref(), Some("a"));
        assert_eq!(next_profile_id(&profiles, "missing").as_deref(), Some("a"));
        assert_eq!(next_profile_id(&[], "a"), None);
    }
}
