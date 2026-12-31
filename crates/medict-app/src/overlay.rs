//! The floating microphone (spec §6.2): what it shows, when, how big and where.
//!
//! [`OverlayModel`] is plain state (no Slint, no clock of its own) so the
//! rules are unit-tested. [`Controller`] lives on the UI thread, owns the
//! Slint [`Overlay`] window and applies the model to it; the wiring thread
//! reaches it through the `Send` [`OverlayHandle`].
//!
//! The visual layer passes clicks through. A second, non-activating window
//! receives clicks and drags only over the microphone itself. See
//! `overlay_native`. On Wayland there is no window; the state is in the tray
//! and notices become desktop notifications.

pub mod corona;

use crate::overlay_native::{self, Rect};
use crate::tray::notice_kind;
use crate::{NoticeKind, NoticeText, Overlay, OverlayInput, OverlayMode, Tray};
use log::{debug, warn};
use medict_core::{CoreEvent, DictationState, NoticeCode, OverlaySize, Settings};
use slint::{ComponentHandle, PhysicalPosition, PhysicalSize, Timer, TimerMode};
use std::cell::RefCell;
use std::time::{Duration, Instant};

/// How long a notice stays on the overlay, fade included.
pub const NOTICE_DURATION: Duration = Duration::from_secs(4);
/// The last part of [`NOTICE_DURATION`], spent fading out.
pub const NOTICE_FADE: Duration = Duration::from_millis(500);
/// Gap between the overlay and the bottom of the work area (logical px).
pub const BOTTOM_MARGIN: f32 = 48.0;
/// Half the widest halo, and half the click target, at scale 1 (logical px).
const HALF_HALO: f32 = 52.0;
const HALF_TARGET: f32 = 24.0;
/// Gap between the halo and a bubble, and the largest bubble.
const BUBBLE_GAP: f32 = 16.0;
const BUBBLE: (f32, f32) = (420.0, 160.0);
/// Most characters of live text the panel shows (its tail).
pub const PREVIEW_MAX_CHARS: usize = 200;

/// Logical bounds for both horizontal and vertical bubble placements, with
/// the microphone at `scale`.
fn window_size(scale: f32) -> (f32, f32) {
    let icon = 2.0 * HALF_HALO * scale + BUBBLE_GAP;
    (BUBBLE.0 + icon, BUBBLE.1 + icon)
}

fn icon_scale(size: OverlaySize) -> f32 {
    match size {
        OverlaySize::Small => 0.75,
        OverlaySize::Medium => 1.0,
        OverlaySize::Large => 1.5,
    }
}

/// What the overlay shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Hidden,
    /// Enabled, waiting for dictation.
    Standby,
    /// Recording with the audio-reactive halo.
    Recording,
    /// Transcribing or pasting, no text to show: the dots.
    Transcribing,
    /// Live text: the panel.
    Preview,
    Notice(NoticeCode),
}

impl View {
    pub fn visible(&self) -> bool {
        *self != View::Hidden
    }

    /// Bounds of the icon or the bubble above it, in logical pixels.
    pub fn size(&self) -> (f32, f32) {
        match self {
            View::Hidden | View::Standby | View::Recording | View::Transcribing => (104.0, 104.0),
            View::Preview => BUBBLE,
            View::Notice(_) => (320.0, 40.0),
        }
    }
}

/// Mic level for the notepad. The core's level is the mean of the
/// spectrum buckets, which reads low, so take the square root and add gain.
pub fn scale_level(raw: f32) -> f32 {
    if !raw.is_finite() {
        return 0.0;
    }
    (raw.max(0.0).sqrt() * 1.6).min(1.0)
}

/// The end of the live text that fits the panel: at most `max_chars`
/// characters between both parts, dropping `committed` first (from its front,
/// at a word boundary, marked with an ellipsis).
pub fn preview_tail(committed: &str, tentative: &str, max_chars: usize) -> (String, String) {
    let tentative_len = tentative.chars().count();
    if tentative_len >= max_chars {
        return (String::new(), text_tail(tentative, max_chars));
    }
    (
        text_tail(committed, max_chars - tentative_len),
        tentative.to_string(),
    )
}

/// The last `budget` characters of `text`, from a word boundary.
fn text_tail(text: &str, budget: usize) -> String {
    let total = text.chars().count();
    if total <= budget {
        return text.to_string();
    }
    let tail: String = text.chars().skip(total - budget).collect();
    // Drop a cut-off first word, unless the cut fell exactly between words.
    let cut_between_words = text
        .chars()
        .nth(total - budget - 1)
        .is_some_and(char::is_whitespace);
    let tail = if cut_between_words {
        tail
    } else {
        match tail.split_once(char::is_whitespace) {
            Some((_, rest)) => rest.to_string(),
            None => tail,
        }
    };
    format!("…{}", tail.trim_start())
}

/// Bottom-centre of `work`, `margin` above its bottom edge (all physical
/// pixels). Returns the window's top-left corner.
pub fn bottom_center(work: Rect, size: (i32, i32), margin: i32) -> (i32, i32) {
    (
        work.x + (work.width - size.0) / 2,
        work.y + work.height - margin - size.1,
    )
}

/// Everything the overlay needs to decide what to show.
#[derive(Debug, Clone)]
pub struct OverlayModel {
    enabled: bool,
    /// The user closed the microphone (a setting).
    closed: bool,
    notepad_open: bool,
    state: DictationState,
    committed: String,
    tentative: String,
    /// The newest notice and when its time on screen starts.
    notice: Option<(NoticeCode, Instant)>,
}

impl Default for OverlayModel {
    fn default() -> Self {
        OverlayModel {
            enabled: true,
            closed: false,
            notepad_open: false,
            state: DictationState::Idle,
            committed: String::new(),
            tentative: String::new(),
            notice: None,
        }
    }
}

impl OverlayModel {
    pub fn on_event(&mut self, event: &CoreEvent, now: Instant) {
        match event {
            CoreEvent::EnabledChanged(enabled) => self.enabled = *enabled,
            CoreEvent::State(next) => {
                let previous = self.state;
                self.state = *next;
                match next {
                    DictationState::Recording if previous == DictationState::Idle => {
                        // A new dictation replaces what was on screen.
                        self.committed.clear();
                        self.tentative.clear();
                        self.notice = None;
                    }
                    DictationState::Idle => {
                        self.committed.clear();
                        self.tentative.clear();
                        // A notice raised while busy only shows once the
                        // overlay is free: its 4 s start now.
                        if let Some((_, since)) = &mut self.notice {
                            if previous != DictationState::Idle {
                                *since = now;
                            }
                        }
                    }
                    _ => {}
                }
            }
            CoreEvent::LiveText {
                committed,
                tentative,
            } => {
                self.committed.clone_from(committed);
                self.tentative.clone_from(tentative);
            }
            CoreEvent::Notice(n) => self.notice = Some((n.code, now)),
            CoreEvent::NoticeCleared(code) if self.notice.is_some_and(|(c, _)| c == *code) => {
                self.notice = None;
            }
            _ => {}
        }
    }

    fn has_text(&self) -> bool {
        !self.committed.trim().is_empty() || !self.tentative.trim().is_empty()
    }

    fn active_notice(&self, now: Instant) -> Option<(NoticeCode, Instant)> {
        self.notice
            .filter(|(_, since)| now.saturating_duration_since(*since) < NOTICE_DURATION)
    }

    pub fn view(&self, now: Instant) -> View {
        if self.notepad_open || self.closed {
            return View::Hidden;
        }
        // Disabled: the crossed-out microphone and nothing else.
        if !self.enabled {
            return View::Standby;
        }
        match self.state {
            DictationState::Recording if self.has_text() => View::Preview,
            DictationState::Recording => View::Recording,
            DictationState::Transcribing | DictationState::Pasting if self.has_text() => {
                View::Preview
            }
            DictationState::Transcribing | DictationState::Pasting => View::Transcribing,
            DictationState::Idle => match self.active_notice(now) {
                Some((code, _)) => View::Notice(code),
                None => View::Standby,
            },
        }
    }

    /// The shown notice is in its fade-out.
    pub fn fading(&self, now: Instant) -> bool {
        self.state == DictationState::Idle
            && self.active_notice(now).is_some_and(|(_, since)| {
                now.saturating_duration_since(since) + NOTICE_FADE >= NOTICE_DURATION
            })
    }

    /// When the view next changes by itself (a notice starting to fade, then
    /// going away); `None` when it only changes with events.
    pub fn next_change(&self, now: Instant) -> Option<Duration> {
        if self.notepad_open || self.closed || !self.enabled || self.state != DictationState::Idle {
            return None;
        }
        let (_, since) = self.active_notice(now)?;
        let elapsed = now.saturating_duration_since(since);
        let fade_at = NOTICE_DURATION - NOTICE_FADE;
        Some(if elapsed < fade_at {
            fade_at - elapsed
        } else {
            NOTICE_DURATION - elapsed
        })
    }

    pub fn preview(&self) -> (String, String) {
        preview_tail(&self.committed, &self.tentative, PREVIEW_MAX_CHARS)
    }
}

/// Wayland compositors can't place or pin a window: no overlay window there.
fn wayland_session() -> bool {
    cfg!(all(unix, not(target_vendor = "apple")))
        && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

/// The UI-thread side: applies the model to the window.
struct Controller {
    window: Overlay,
    input: OverlayInput,
    input_created: bool,
    core: std::sync::Weak<medict_core::Core>,
    /// Size of the microphone; 1 is the 40px face.
    scale: f32,
    // Physical centre, work area and DPI of a manually placed microphone.
    position: Option<((i32, i32), Rect, f32)>,
    model: OverlayModel,
    corona: corona::Corona,
    timer: Timer,
    hide_timer: Timer,
    /// The Slint window was shown at least once (so it exists).
    created: bool,
    shown: bool,
    wayland: bool,
}

thread_local! {
    static CONTROLLER: RefCell<Option<Controller>> = const { RefCell::new(None) };
}

/// Reflect the actual notepad window, independently of its destination switch.
/// Called from the UI thread after showing or hiding the notepad.
pub fn set_notepad_open(open: bool) {
    with_controller(|c| {
        c.model.notepad_open = open;
        if !c.wayland {
            c.apply();
        }
    });
}

/// Creates the overlay controller and returns the handle for other threads.
pub fn install(
    window: Overlay,
    input: OverlayInput,
    tray: slint::Weak<Tray>,
    core: std::sync::Weak<medict_core::Core>,
) -> OverlayHandle {
    let settings = core.upgrade().map(|c| c.settings()).unwrap_or_default();
    let position = settings.overlay_position.and_then(|center| {
        let (work, dpi) = overlay_native::work_area_at(input.window(), Some(center))?;
        Some((center, work, dpi))
    });
    let update = {
        let core = core.clone();
        move |change: &dyn Fn(&mut Settings)| {
            let Some(core) = core.upgrade() else {
                return;
            };
            if let Err(e) = core.update_settings(change) {
                warn!("Saving the floating microphone: {e}");
            }
        }
    };
    let close = update.clone();
    // `SettingsChanged` hides it.
    input.on_close_icon(move || close(&|s| s.overlay_visible = false));
    let save = move |pos| update(&|s| s.overlay_position = pos);
    let save_drag = save.clone();
    input.on_save_position(move || with_controller(|c| save_drag(c.position.map(|p| p.0))));
    let toggle = tray.clone();
    input.on_toggle(move || {
        if let Some(tray) = toggle.upgrade() {
            tray.invoke_toggle_dictation();
        }
    });
    let active = tray.clone();
    input.on_toggle_active(move || {
        if let Some(tray) = active.upgrade() {
            tray.invoke_toggle_active();
        }
    });
    let anchor = tray.clone();
    input.on_anchor_field(move || {
        if let Some(tray) = anchor.upgrade() {
            tray.invoke_anchor_field();
        }
    });
    let release = tray.clone();
    input.on_release_anchor(move || {
        if let Some(tray) = release.upgrade() {
            tray.invoke_release_anchor();
        }
    });
    input.on_settings(move || {
        if let Some(tray) = tray.upgrade() {
            tray.invoke_open_settings();
        }
    });
    input.on_notepad(crate::notepad::toggle);
    input.on_reset_position(move || {
        with_controller(|c| {
            c.position = None;
            save(None);
            c.place();
        })
    });
    input.on_move_by(|x, y| {
        with_controller(|c| {
            let win = c.input.window();
            let origin = win.position();
            let scale = win.scale_factor();
            let center = (
                origin.x + ((HALF_TARGET * c.scale + x) * scale).round() as i32,
                origin.y + ((HALF_TARGET * c.scale + y) * scale).round() as i32,
            );
            if let Some((work, dpi)) = overlay_native::cursor_work_area(win) {
                c.position = Some((center, work, dpi));
                c.place();
            }
        })
    });
    let wayland = wayland_session();
    if wayland {
        debug!("Wayland session: no overlay window, notices go to the desktop");
    }
    CONTROLLER.with(|c| {
        let mut controller = Controller {
            window,
            input,
            input_created: false,
            core,
            scale: 1.0,
            position,
            model: OverlayModel::default(),
            corona: corona::Corona::default(),
            timer: Timer::default(),
            hide_timer: Timer::default(),
            created: false,
            shown: false,
            wayland,
        };
        controller.read_settings(&settings);
        *c.borrow_mut() = Some(controller);
    });
    OverlayHandle
}

/// What other threads use to feed the overlay.
#[derive(Debug, Clone, Copy)]
pub struct OverlayHandle;

impl OverlayHandle {
    /// Forwards a core event to the overlay (on the UI thread).
    pub fn event(&self, event: &CoreEvent) {
        let relevant = matches!(
            event,
            CoreEvent::State(_)
                | CoreEvent::EnabledChanged(_)
                | CoreEvent::SettingsChanged
                | CoreEvent::Spectrum(_)
                | CoreEvent::LiveText { .. }
                | CoreEvent::Notice(_)
                | CoreEvent::NoticeCleared(_)
                | CoreEvent::DestinationChanged(_)
        );
        if !relevant {
            return;
        }
        let event = event.clone();
        if let Err(e) = slint::invoke_from_event_loop(move || {
            with_controller(|c| c.on_event(&event));
        }) {
            warn!("Overlay event dropped: {e}");
        }
    }
}

fn with_controller(f: impl FnOnce(&mut Controller)) {
    CONTROLLER.with(|c| {
        if let Some(c) = c.borrow_mut().as_mut() {
            f(c);
        }
    });
}

impl Controller {
    fn read_settings(&mut self, settings: &Settings) {
        self.model.closed = !settings.overlay_visible;
        let scale = icon_scale(settings.overlay_size);
        self.window.set_icon_scale(scale);
        if scale != self.scale {
            self.scale = scale;
            if self.shown {
                self.place();
            }
        }
    }

    fn on_event(&mut self, event: &CoreEvent) {
        if let CoreEvent::DestinationChanged(target) = event {
            let app = match target {
                medict_core::target::Target::Anchored(a) => crate::tray::app_name(&a.app),
                _ => "",
            };
            self.window.set_anchor_app(app.into());
            self.input.set_anchor(app.into());
            return;
        }
        if matches!(event, CoreEvent::SettingsChanged) {
            if let Some(core) = self.core.upgrade() {
                self.read_settings(&core.settings());
            }
        }
        let starting = self.model.state != DictationState::Recording
            && matches!(event, CoreEvent::State(DictationState::Recording));
        self.model.on_event(event, Instant::now());
        if self.wayland {
            if let CoreEvent::Notice(n) = event {
                self.notify_desktop(notice_kind(n.code));
            }
            return;
        }
        // Standby keeps the window visible. Follow the cursor's monitor at
        // the start of dictation, then keep the icon and bubble anchored.
        if starting && self.shown {
            self.place();
        }
        if starting {
            self.corona = corona::Corona::default();
        }
        if let CoreEvent::Spectrum(bands) = event {
            if self.shown && self.model.state == DictationState::Recording {
                self.corona.update(bands);
                self.draw_corona();
            }
            return;
        }
        self.apply();
    }

    fn draw_corona(&self) {
        self.window.set_corona(self.corona.image());
    }

    /// Wayland: a notice is a desktop notification.
    fn notify_desktop(&self, kind: NoticeKind) {
        let title = self.window.global::<NoticeText>().invoke_title(kind);
        overlay_native::notify(&title);
    }

    fn apply(&mut self) {
        let now = Instant::now();
        let view = self.model.view(now);

        // Re-evaluate when a notice starts fading and when it ends.
        self.timer.stop();
        if let Some(wait) = self.model.next_change(now) {
            self.timer.start(
                TimerMode::SingleShot,
                wait + Duration::from_millis(5),
                || with_controller(|c| c.apply()),
            );
        }

        if !view.visible() {
            if self.shown {
                self.shown = false;
                if self.input_created {
                    overlay_native::dismiss(self.input.window());
                }
                // Blank the content first and hide the native window a
                // moment later, once that frame is out: a hidden window must
                // not keep the last frame to flash it at the next show.
                self.window.set_on_screen(false);
                self.window.window().request_redraw();
                self.hide_timer
                    .start(TimerMode::SingleShot, Duration::from_millis(80), || {
                        with_controller(|c| {
                            if !c.shown {
                                overlay_native::dismiss(c.window.window());
                            }
                        })
                    });
            }
            return;
        }

        self.window.set_mode(match view {
            View::Standby | View::Hidden => OverlayMode::Standby,
            View::Recording => OverlayMode::Recording,
            View::Transcribing => OverlayMode::Transcribing,
            View::Preview => OverlayMode::Preview,
            View::Notice(_) => OverlayMode::Notice,
        });
        let off = !self.model.enabled;
        self.window.set_off(off);
        self.input.set_off(off);
        let listening = !off && self.model.state == DictationState::Recording;
        if listening && (!self.shown || !self.window.get_listening()) {
            self.draw_corona();
        }
        self.window.set_listening(listening);
        self.input.set_listening(listening);
        self.input.set_busy(matches!(
            self.model.state,
            DictationState::Transcribing | DictationState::Pasting
        ));
        let (width, height) = view.size();
        self.window.set_content_width(width);
        self.window.set_content_height(height);
        let (committed, tentative) = self.model.preview();
        self.window.set_committed(committed.into());
        self.window.set_tentative(tentative.into());
        if let View::Notice(code) = view {
            self.window.set_notice(notice_kind(code));
        }
        self.window.set_notice_fading(self.model.fading(now));

        if !self.shown {
            self.hide_timer.stop();
            self.place();
            self.window.set_on_screen(true);
            let first = !self.created;
            match overlay_native::present(self.window.window(), first, false) {
                Ok(()) => {
                    self.created = true;
                    self.shown = true;
                    match overlay_native::present(self.input.window(), !self.input_created, true) {
                        Ok(()) => self.input_created = true,
                        Err(e) => warn!("Showing the microphone controls: {e}"),
                    }
                    if first {
                        // Outside Windows the monitor is only known once the
                        // native window exists.
                        self.place();
                    }
                }
                Err(e) => warn!("Showing the overlay: {e}"),
            }
        }
        self.window.window().request_redraw();
    }

    fn place(&self) {
        let win = self.window.window();
        let halo = HALF_HALO * self.scale;
        let (center, work, scale) = self.position.unwrap_or_else(|| {
            let (work, scale) = overlay_native::cursor_work_area(win).unwrap_or((
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                1.0,
            ));
            let center = bottom_center(
                work,
                (0, 0),
                ((BOTTOM_MARGIN + halo) * scale).round() as i32,
            );
            (center, work, scale)
        });
        let px = |v: f32| (v * scale).round() as i32;
        let bounds = window_size(self.scale);
        let w = px(bounds.0).min(work.width);
        let h = px(bounds.1).min(work.height);
        let x = center
            .0
            .clamp(work.x + px(halo), work.x + work.width - px(halo));
        let y = center
            .1
            .clamp(work.y + px(halo), work.y + work.height - px(halo));
        let side = bubble_side(
            (x - work.x) as f32 / scale,
            (y - work.y) as f32 / scale,
            work.width as f32 / scale,
            work.height as f32 / scale,
            halo + BUBBLE_GAP,
        );
        let left = (x - match side {
            2 => w - px(halo),
            3 => px(halo),
            _ => w / 2,
        })
        .clamp(work.x, work.x + work.width - w);
        let top = (y - match side {
            0 => h - px(halo),
            1 => px(halo),
            _ => h / 2,
        })
        .clamp(work.y, work.y + work.height - h);
        self.window.set_center_x((x - left) as f32 / scale);
        self.window.set_center_y((y - top) as f32 / scale);
        self.window.set_side(side);
        let target = HALF_TARGET * self.scale;
        for (window, left, top, width, height) in [
            (win, left, top, w, h),
            (
                self.input.window(),
                x - px(target),
                y - px(target),
                px(2.0 * target),
                px(2.0 * target),
            ),
        ] {
            let size = PhysicalSize::new(width as u32, height as u32);
            window.set_position(PhysicalPosition::new(left, top));
            if window.size() != size {
                window.set_size(size);
                window.set_position(PhysicalPosition::new(left, top));
            }
        }
    }
}

/// Pick a side that fits the largest bubble, `reach` away from the centre of
/// the microphone. Along a vertical edge prefer pointing horizontally into
/// the work area.
fn bubble_side(x: f32, y: f32, w: f32, h: f32, reach: f32) -> i32 {
    let (half, across, along) = (BUBBLE.0 / 2.0, BUBBLE.0 + reach, BUBBLE.1 + reach);
    if x < half && w - x >= across {
        3
    } else if w - x < half && x >= across {
        2
    } else if y >= along && y >= h - y {
        0
    } else if h - y >= along {
        1
    } else if x >= across {
        2
    } else if w - x >= across {
        3
    } else if y >= h - y {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medict_core::Notice;

    fn ev_state(s: DictationState) -> CoreEvent {
        CoreEvent::State(s)
    }

    fn text(c: &str, t: &str) -> CoreEvent {
        CoreEvent::LiveText {
            committed: c.into(),
            tentative: t.into(),
        }
    }

    fn notice(code: NoticeCode) -> CoreEvent {
        CoreEvent::Notice(Notice::new(code))
    }

    #[test]
    fn state_to_view_and_size() {
        let t0 = Instant::now();
        let mut m = OverlayModel::default();
        assert_eq!(m.view(t0), View::Standby);
        m.on_event(&ev_state(DictationState::Recording), t0);
        assert_eq!(m.view(t0), View::Recording);
        assert_eq!(m.view(t0).size(), (104.0, 104.0));
        m.on_event(&ev_state(DictationState::Transcribing), t0);
        assert_eq!(m.view(t0), View::Transcribing);
        m.on_event(&ev_state(DictationState::Pasting), t0);
        assert_eq!(m.view(t0), View::Transcribing);
        m.on_event(&ev_state(DictationState::Idle), t0);
        assert_eq!(m.view(t0), View::Standby);
        assert!(!View::Hidden.visible());
        assert!(View::Recording.visible());
    }

    #[test]
    fn live_text_opens_the_bubble() {
        let t0 = Instant::now();
        let mut m = OverlayModel::default();
        m.on_event(&ev_state(DictationState::Recording), t0);
        m.on_event(&text("", "  "), t0);
        assert_eq!(m.view(t0), View::Recording);
        m.on_event(&text("hola", " que"), t0);
        assert_eq!(m.view(t0), View::Preview);
        assert_eq!(m.view(t0).size(), (420.0, 160.0));
        // Still the panel while transcribing and pasting.
        m.on_event(&ev_state(DictationState::Transcribing), t0);
        assert_eq!(m.view(t0), View::Preview);
        // Idle clears it, and the next dictation starts without old text.
        m.on_event(&ev_state(DictationState::Idle), t0);
        assert_eq!(m.view(t0), View::Standby);
        m.on_event(&ev_state(DictationState::Recording), t0);
        assert_eq!(m.view(t0), View::Recording);
    }

    #[test]
    fn notepad_and_close_hide_it_and_disable_leaves_only_the_icon() {
        let now = Instant::now();
        let mut m = OverlayModel {
            notepad_open: true,
            ..Default::default()
        };
        assert_eq!(m.view(now), View::Hidden);
        m.on_event(&ev_state(DictationState::Recording), now);
        m.on_event(&text("test", "pending"), now);
        assert_eq!(m.view(now), View::Hidden);
        m.notepad_open = false;
        assert_eq!(m.view(now), View::Preview);
        m.closed = true;
        assert_eq!(m.view(now), View::Hidden);
        m.closed = false;
        m.on_event(&CoreEvent::EnabledChanged(false), now);
        assert_eq!(m.view(now), View::Standby);
        m.on_event(&ev_state(DictationState::Idle), now);
        assert_eq!(m.view(now), View::Standby);
        m.on_event(&CoreEvent::EnabledChanged(true), now);
        assert_eq!(m.view(now), View::Standby);
        assert_eq!(m.preview(), (String::new(), String::new()));
    }

    #[test]
    fn notice_shows_for_four_seconds_when_idle() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut m = OverlayModel::default();
        m.on_event(&notice(NoticeCode::PasteFailed), t0);
        assert_eq!(m.view(t0), View::Notice(NoticeCode::PasteFailed));
        assert!(!m.fading(at(3000)));
        assert!(m.fading(at(3600)));
        assert_eq!(m.view(at(3999)), View::Notice(NoticeCode::PasteFailed));
        assert_eq!(m.view(at(4000)), View::Standby);
        assert!(!m.fading(at(4000)));
        // Timer: first the fade start, then the end.
        assert_eq!(m.next_change(t0), Some(Duration::from_millis(3500)));
        assert_eq!(m.next_change(at(3600)), Some(Duration::from_millis(400)));
        assert_eq!(m.next_change(at(4000)), None);
    }

    #[test]
    fn notice_waits_for_the_dictation_to_end() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut m = OverlayModel::default();
        m.on_event(&ev_state(DictationState::Recording), t0);
        m.on_event(&ev_state(DictationState::Transcribing), t0);
        m.on_event(&notice(NoticeCode::TranscriptionFailed), at(100));
        // The busy state wins while it lasts, and the clock hasn't started.
        assert_eq!(m.view(at(200)), View::Transcribing);
        assert_eq!(m.next_change(at(200)), None);
        m.on_event(&ev_state(DictationState::Idle), at(9000));
        assert_eq!(
            m.view(at(9100)),
            View::Notice(NoticeCode::TranscriptionFailed)
        );
        assert_eq!(m.view(at(13100)), View::Standby);
    }

    #[test]
    fn new_dictation_and_clear_drop_the_notice() {
        let t0 = Instant::now();
        let mut m = OverlayModel::default();
        m.on_event(&notice(NoticeCode::MicrophoneSilent), t0);
        m.on_event(&ev_state(DictationState::Recording), t0);
        m.on_event(&ev_state(DictationState::Idle), t0);
        assert_eq!(m.view(t0), View::Standby);

        m.on_event(&notice(NoticeCode::PasteFailed), t0);
        // Another code's clear doesn't touch it.
        m.on_event(&CoreEvent::NoticeCleared(NoticeCode::NoModelSelected), t0);
        assert_eq!(m.view(t0), View::Notice(NoticeCode::PasteFailed));
        m.on_event(&CoreEvent::NoticeCleared(NoticeCode::PasteFailed), t0);
        assert_eq!(m.view(t0), View::Standby);
        assert_eq!(View::Notice(NoticeCode::PasteFailed).size(), (320.0, 40.0));
    }

    #[test]
    fn the_window_fits_every_view() {
        for view in [
            View::Recording,
            View::Transcribing,
            View::Preview,
            View::Notice(NoticeCode::PasteFailed),
        ] {
            for size in [OverlaySize::Small, OverlaySize::Medium, OverlaySize::Large] {
                let (w, h) = view.size();
                let bounds = window_size(icon_scale(size));
                assert!(w <= bounds.0 && h <= bounds.1, "{view:?} {size:?}");
            }
        }
    }

    #[test]
    fn level_scaling() {
        assert_eq!(scale_level(0.0), 0.0);
        assert_eq!(scale_level(-1.0), 0.0);
        assert_eq!(scale_level(f32::NAN), 0.0);
        assert_eq!(scale_level(1.0), 1.0);
        assert_eq!(scale_level(50.0), 1.0);
        // Low readings are lifted: a mean of 0.02 fills a fifth of the bar.
        assert!(scale_level(0.02) > 0.2);
        let mut last = 0.0;
        for i in 0..=100 {
            let v = scale_level(i as f32 / 100.0);
            assert!(v >= last && v <= 1.0);
            last = v;
        }
    }

    #[test]
    fn preview_keeps_the_tail() {
        assert_eq!(
            preview_tail("hola mundo", " y mas", 50),
            ("hola mundo".into(), " y mas".into())
        );
        // Over budget: drop from the front at a word boundary.
        let (c, t) = preview_tail("uno dos tres cuatro", " cinco", 15);
        assert_eq!(t, " cinco");
        assert_eq!(c, "…cuatro");
        // A cut right between words keeps the word.
        let (c, _) = preview_tail("uno dos tres", "", 4);
        assert_eq!(c, "…tres");
        // The tentative part alone over budget keeps its end.
        let (c, t) = preview_tail("abc", "0123456789", 4);
        assert_eq!((c.as_str(), t.as_str()), ("", "…6789"));
        let (_, t) = preview_tail("", "uno dos tres", 6);
        assert_eq!(t, "…tres");
        // Multibyte text isn't cut inside a character.
        let (c, _) = preview_tail("ñandú ñandú ñandú", "", 7);
        assert!(c.starts_with('…') && c.ends_with("ñandú"));
    }

    #[test]
    fn bubble_faces_inward_on_every_edge() {
        for (x, y, expected) in [
            (52., 52., 3),
            (1868., 900., 2),
            (900., 52., 1),
            (900., 980., 0),
            (52., 60., 1),
        ] {
            let w = if y == 60. { 500. } else { 1920. };
            assert_eq!(bubble_side(x, y, w, 1040., 68.), expected);
        }
    }

    #[test]
    fn position_is_bottom_centre_above_the_margin() {
        let work = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040, // 1080 minus a 40 px taskbar
        };
        assert_eq!(bottom_center(work, (160, 40), 48), (880, 952));
        // A second monitor to the left, with an offset origin and 150% scale.
        let work = Rect {
            x: -2560,
            y: 100,
            width: 2560,
            height: 1400,
        };
        assert_eq!(
            bottom_center(work, (240, 60), 72),
            (-2560 + 1160, 100 + 1400 - 72 - 60)
        );
    }
}
