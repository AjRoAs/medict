//! The floating pill (spec §6.2): what it shows, when, how big and where.
//!
//! [`OverlayModel`] is plain state (no Slint, no clock of its own) so the
//! rules are unit-tested. [`Controller`] lives on the UI thread, owns the
//! Slint [`Overlay`] window and applies the model to it; the wiring thread
//! reaches it through the `Send` [`OverlayHandle`].
//!
//! The window is passive (never takes focus, clicks go through it): see
//! `overlay_native`. On Wayland there is no window; the state is in the tray
//! and notices become desktop notifications.

use crate::overlay_native::{self, Rect};
use crate::tray::notice_kind;
use crate::{NoticeKind, NoticeText, Overlay, OverlayMode};
use log::{debug, warn};
use medict_core::{CoreEvent, DictationState, NoticeCode};
use slint::{ComponentHandle, PhysicalPosition, PhysicalSize, Timer, TimerMode};
use std::cell::RefCell;
use std::time::{Duration, Instant};

/// How long a notice stays on the overlay, fade included.
pub const NOTICE_DURATION: Duration = Duration::from_secs(4);
/// The last part of [`NOTICE_DURATION`], spent fading out.
pub const NOTICE_FADE: Duration = Duration::from_millis(500);
/// Gap between the overlay and the bottom of the work area (logical px).
pub const BOTTOM_MARGIN: f32 = 48.0;
/// The overlay window's logical size: the largest of the views. Smaller
/// views are drawn at its bottom centre.
pub const WINDOW_SIZE: (f32, f32) = (420.0, 160.0);
/// Most characters of live text the panel shows (its tail).
const PREVIEW_MAX_CHARS: usize = 200;

/// What the overlay shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Hidden,
    /// Recording, no text yet: the level bar.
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

    /// Window size in logical pixels.
    pub fn size(&self) -> (f32, f32) {
        match self {
            View::Hidden | View::Recording | View::Transcribing => (160.0, 40.0),
            View::Preview => (420.0, 160.0),
            View::Notice(_) => (320.0, 40.0),
        }
    }
}

/// Mic level as the bar shows it. The core's level is the mean of the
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
    state: DictationState,
    level: f32,
    committed: String,
    tentative: String,
    /// The newest notice and when its time on screen starts.
    notice: Option<(NoticeCode, Instant)>,
}

impl Default for OverlayModel {
    fn default() -> Self {
        OverlayModel {
            state: DictationState::Idle,
            level: 0.0,
            committed: String::new(),
            tentative: String::new(),
            notice: None,
        }
    }
}

impl OverlayModel {
    pub fn on_event(&mut self, event: &CoreEvent, now: Instant) {
        match event {
            CoreEvent::State(next) => {
                let previous = self.state;
                self.state = *next;
                match next {
                    DictationState::Recording if previous == DictationState::Idle => {
                        // A new dictation replaces what was on screen.
                        self.committed.clear();
                        self.tentative.clear();
                        self.level = 0.0;
                        self.notice = None;
                    }
                    DictationState::Idle => {
                        self.committed.clear();
                        self.tentative.clear();
                        self.level = 0.0;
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
            CoreEvent::Level(raw) => self.level = scale_level(*raw),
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
        match self.state {
            DictationState::Recording if self.has_text() => View::Preview,
            DictationState::Recording => View::Recording,
            DictationState::Transcribing | DictationState::Pasting if self.has_text() => {
                View::Preview
            }
            DictationState::Transcribing | DictationState::Pasting => View::Transcribing,
            DictationState::Idle => match self.active_notice(now) {
                Some((code, _)) => View::Notice(code),
                None => View::Hidden,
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
        if self.state != DictationState::Idle {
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

    pub fn level(&self) -> f32 {
        self.level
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
    model: OverlayModel,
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

/// Creates the overlay controller on the UI thread. The window stays hidden
/// until the first dictation. Returns the handle for other threads.
pub fn install(window: Overlay) -> OverlayHandle {
    let wayland = wayland_session();
    if wayland {
        debug!("Wayland session: no overlay window, notices go to the desktop");
    }
    CONTROLLER.with(|c| {
        *c.borrow_mut() = Some(Controller {
            window,
            model: OverlayModel::default(),
            timer: Timer::default(),
            hide_timer: Timer::default(),
            created: false,
            shown: false,
            wayland,
        });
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
                | CoreEvent::Level(_)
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
    fn on_event(&mut self, event: &CoreEvent) {
        if let CoreEvent::DestinationChanged(target) = event {
            self.window
                .set_notepad(*target == medict_core::target::Target::Notepad);
            let app = match target {
                medict_core::target::Target::Anchored(a) => crate::tray::app_name(&a.app),
                _ => "",
            };
            self.window.set_anchor_app(app.into());
            return;
        }
        self.model.on_event(event, Instant::now());
        if self.wayland {
            if let CoreEvent::Notice(n) = event {
                self.notify_desktop(notice_kind(n.code));
            }
            return;
        }
        self.apply();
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
            View::Recording | View::Hidden => OverlayMode::Recording,
            View::Transcribing => OverlayMode::Transcribing,
            View::Preview => OverlayMode::Preview,
            View::Notice(_) => OverlayMode::Notice,
        });
        let (width, height) = view.size();
        self.window.set_content_width(width);
        self.window.set_content_height(height);
        self.window.set_level(self.model.level());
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
            match overlay_native::present(self.window.window(), first) {
                Ok(()) => {
                    self.created = true;
                    self.shown = true;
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

    /// Bottom-centre of the work area of the monitor with the cursor. The
    /// window has one size ([`WINDOW_SIZE`]); the pill is drawn at its
    /// bottom.
    fn place(&self) {
        let win = self.window.window();
        let (work, scale) = overlay_native::cursor_work_area(win).unwrap_or((
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            1.0,
        ));
        let size = (
            (WINDOW_SIZE.0 * scale).round() as i32,
            (WINDOW_SIZE.1 * scale).round() as i32,
        );
        let margin = (BOTTOM_MARGIN * scale).round() as i32;
        let (x, y) = bottom_center(work, size, margin);
        win.set_position(PhysicalPosition::new(x, y));
        win.set_size(PhysicalSize::new(size.0 as u32, size.1 as u32));
        win.set_position(PhysicalPosition::new(x, y));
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
        assert_eq!(m.view(t0), View::Hidden);
        m.on_event(&ev_state(DictationState::Recording), t0);
        assert_eq!(m.view(t0), View::Recording);
        assert_eq!(m.view(t0).size(), (160.0, 40.0));
        m.on_event(&ev_state(DictationState::Transcribing), t0);
        assert_eq!(m.view(t0), View::Transcribing);
        m.on_event(&ev_state(DictationState::Pasting), t0);
        assert_eq!(m.view(t0), View::Transcribing);
        m.on_event(&ev_state(DictationState::Idle), t0);
        assert_eq!(m.view(t0), View::Hidden);
        assert!(!View::Hidden.visible());
        assert!(View::Recording.visible());
    }

    #[test]
    fn live_text_grows_the_pill_into_the_panel() {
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
        assert_eq!(m.view(t0), View::Hidden);
        m.on_event(&ev_state(DictationState::Recording), t0);
        assert_eq!(m.view(t0), View::Recording);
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
        assert_eq!(m.view(at(4000)), View::Hidden);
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
        assert_eq!(m.view(at(13100)), View::Hidden);
    }

    #[test]
    fn new_dictation_and_clear_drop_the_notice() {
        let t0 = Instant::now();
        let mut m = OverlayModel::default();
        m.on_event(&notice(NoticeCode::MicrophoneSilent), t0);
        m.on_event(&ev_state(DictationState::Recording), t0);
        m.on_event(&ev_state(DictationState::Idle), t0);
        assert_eq!(m.view(t0), View::Hidden);

        m.on_event(&notice(NoticeCode::PasteFailed), t0);
        // Another code's clear doesn't touch it.
        m.on_event(&CoreEvent::NoticeCleared(NoticeCode::NoModelSelected), t0);
        assert_eq!(m.view(t0), View::Notice(NoticeCode::PasteFailed));
        m.on_event(&CoreEvent::NoticeCleared(NoticeCode::PasteFailed), t0);
        assert_eq!(m.view(t0), View::Hidden);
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
            let (w, h) = view.size();
            assert!(w <= WINDOW_SIZE.0 && h <= WINDOW_SIZE.1, "{view:?}");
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
        let mut m = OverlayModel::default();
        m.on_event(&CoreEvent::Level(0.04), Instant::now());
        assert!((m.level() - scale_level(0.04)).abs() < f32::EPSILON);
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
