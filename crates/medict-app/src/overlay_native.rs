//! Both overlay windows stay unfocused. Only the microphone target accepts
//! mouse input. Show and hide both without activating
//! anything, and finding the work area of the monitor under the cursor.
//!
//! The overlay must NEVER take focus: the paste goes to whatever window has
//! it. Windows and macOS are patched on the native window after Slint creates
//! it; X11 gets its type and level when the window is created
//! ([`window_attributes`]). Wayland has no overlay window at all.

use log::{debug, warn};
use slint::winit_030::winit::window::WindowAttributes;
use slint::winit_030::WinitWindowAccessor;
use std::sync::atomic::{AtomicBool, Ordering};

/// A rectangle in physical (screen) pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Set while `Overlay::new()` runs, so [`window_attributes`] only touches the
/// overlay's window and not the settings window's.
static CREATING_OVERLAY: AtomicBool = AtomicBool::new(false);

/// Runs `create` (which makes the overlay component) with the overlay's
/// window attributes enabled.
pub fn creating_overlay<T>(create: impl FnOnce() -> T) -> T {
    CREATING_OVERLAY.store(true, Ordering::SeqCst);
    let out = create();
    CREATING_OVERLAY.store(false, Ordering::SeqCst);
    out
}

static CREATING_UNFOCUSED: AtomicBool = AtomicBool::new(false);

/// Runs `create` (which makes a normal window) so that showing the window
/// does not take the focus.
pub fn creating_unfocused<T>(create: impl FnOnce() -> T) -> T {
    CREATING_UNFOCUSED.store(true, Ordering::SeqCst);
    let out = create();
    CREATING_UNFOCUSED.store(false, Ordering::SeqCst);
    out
}

/// The winit window attributes hook (`BackendSelector`): the overlay's
/// window is created unfocused, undecorated, always on top and (where the
/// platform lets us say so here) out of the taskbar.
pub fn window_attributes(attributes: WindowAttributes) -> WindowAttributes {
    if !CREATING_OVERLAY.load(Ordering::SeqCst) {
        let attributes = attributes.with_active(!CREATING_UNFOCUSED.load(Ordering::SeqCst));
        // The other windows draw their own title bar (`glass`): keep the
        // shadow and the round corners the system gives to a framed window.
        #[cfg(windows)]
        let attributes = {
            use slint::winit_030::winit::platform::windows::{
                CornerPreference, WindowAttributesExtWindows,
            };
            attributes
                .with_undecorated_shadow(true)
                .with_corner_preference(CornerPreference::Round)
        };
        return attributes;
    }
    use slint::winit_030::winit::window::WindowLevel;
    let attributes = attributes
        .with_active(false)
        .with_decorations(false)
        .with_resizable(false)
        .with_window_level(WindowLevel::AlwaysOnTop);
    #[cfg(windows)]
    let attributes = {
        use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
        attributes.with_skip_taskbar(true)
    };
    #[cfg(all(unix, not(target_vendor = "apple")))]
    let attributes = {
        use slint::winit_030::winit::platform::x11::{
            WindowAttributesExtX11, WindowType as XWindowType,
        };
        attributes.with_x11_window_type(vec![XWindowType::Notification])
    };
    attributes
}

/// Keep the window non-activating and pass clicks through the visual layer.
///
/// * Windows: `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW |
///   WS_EX_LAYERED`, then topmost without activating.
/// * macOS: non-activating, status-level, on every space.
/// * X11: always on top (the notification window type was
///   set at creation).
fn configure(window: &slint::Window, interactive: bool) {
    #[cfg(windows)]
    windows::configure(window, interactive);
    #[cfg(target_os = "macos")]
    macos::configure(window, interactive);
    #[cfg(all(unix, not(target_vendor = "apple")))]
    x11::configure(window, interactive);
    #[cfg(not(any(windows, unix)))]
    let _ = window;
}

/// Shows the window without activating it. `first` is the first time: the
/// Slint window is created then. After that, Windows only un-hides the
/// native window (Slint's own hide/show would rewrite the extended styles
/// and let the window take focus).
pub fn present(
    window: &slint::Window,
    first: bool,
    interactive: bool,
) -> Result<(), slint::PlatformError> {
    #[cfg(windows)]
    {
        if first {
            window.show()?;
        }
        configure(window, interactive);
        windows::reveal(window);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = first;
        window.show()?;
        configure(window, interactive);
        Ok(())
    }
}

/// Hides the window.
pub fn dismiss(window: &slint::Window) {
    #[cfg(windows)]
    windows::conceal(window);
    #[cfg(not(windows))]
    if let Err(e) = window.hide() {
        warn!("Hiding the overlay: {e}");
    }
}

/// Work area and scale factor of the monitor that has the mouse cursor.
/// `None` when it can't be found; the caller picks a default.
pub fn cursor_work_area(window: &slint::Window) -> Option<(Rect, f32)> {
    work_area_at(window, None)
}

/// Resolve a saved desktop point against the current display layout.
pub fn work_area_at(window: &slint::Window, point: Option<(i32, i32)>) -> Option<(Rect, f32)> {
    #[cfg(windows)]
    {
        let _ = window;
        windows::cursor_work_area(point)
    }
    #[cfg(not(windows))]
    {
        // winit can't read the global cursor position: use the monitor the
        // window is on, else the primary one (no panel/dock exclusion).
        window
            .with_winit_window(|w| {
                let m = point
                    .and_then(|(x, y)| {
                        w.available_monitors().find(|m| {
                            let p = m.position();
                            let s = m.size();
                            (p.x..p.x + s.width as i32).contains(&x)
                                && (p.y..p.y + s.height as i32).contains(&y)
                        })
                    })
                    .or_else(|| w.current_monitor())
                    .or_else(|| w.primary_monitor())?;
                let (p, s) = (m.position(), m.size());
                Some((
                    Rect {
                        x: p.x,
                        y: p.y,
                        width: s.width as i32,
                        height: s.height as i32,
                    },
                    m.scale_factor() as f32,
                ))
            })
            .flatten()
    }
}

/// A desktop notification (Wayland, where there is no overlay window).
pub fn notify(title: &str) {
    #[cfg(target_os = "linux")]
    {
        let title = title.to_string();
        // D-Bus can block: not on the UI thread.
        std::thread::spawn(move || {
            if let Err(e) = notify_rust::Notification::new()
                .summary("medict")
                .body(&title)
                .show()
            {
                warn!("Desktop notification failed: {e}");
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    debug!("Notice (no desktop notification here): {title}");
}

#[cfg(windows)]
pub mod windows {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, POINT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetWindowLongW, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPos,
        ShowWindow, GWL_EXSTYLE, HWND_TOPMOST, LWA_ALPHA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SW_HIDE, SW_SHOWNOACTIVATE, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    };

    /// The extended styles that make the overlay passive.
    pub const PASSIVE_EX_STYLE: u32 =
        WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED;

    /// The native handle of the Slint window, once winit has created it.
    pub fn hwnd(window: &slint::Window) -> Option<HWND> {
        window
            .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
                RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
                _ => None,
            })
            .flatten()
    }

    pub fn configure(window: &slint::Window, interactive: bool) {
        let Some(hwnd) = hwnd(window) else {
            warn!("Overlay: no native window to make passive");
            return;
        };
        // SAFETY: `hwnd` is the live window winit created for this overlay,
        // and these calls only read/set its styles and z-order.
        unsafe {
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            // WS_EX_APPWINDOW would put a taskbar button back.
            let ex = (ex | PASSIVE_EX_STYLE) & !WS_EX_APPWINDOW;
            let ex = if interactive {
                ex & !WS_EX_TRANSPARENT
            } else {
                ex
            };
            SetWindowLongW(hwnd, GWL_EXSTYLE, ex as i32);
            // A layered window draws nothing until it has its attributes.
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
        }
    }

    pub fn reveal(window: &slint::Window) {
        if let Some(hwnd) = hwnd(window) {
            // SAFETY: see `make_passive`.
            unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        }
    }

    pub fn conceal(window: &slint::Window) {
        if let Some(hwnd) = hwnd(window) {
            // SAFETY: see `make_passive`.
            unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
    }

    pub fn cursor_work_area(point: Option<(i32, i32)>) -> Option<(Rect, f32)> {
        // SAFETY: plain queries with out-parameters we own.
        unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            if let Some((x, y)) = point {
                pt = POINT { x, y };
            } else if GetCursorPos(&mut pt) == 0 {
                return None;
            }
            let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return None;
            }
            let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
            let scale = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) == 0
            {
                dpi_x as f32 / 96.0
            } else {
                1.0
            };
            let w = info.rcWork;
            Some((
                Rect {
                    x: w.left,
                    y: w.top,
                    width: w.right - w.left,
                    height: w.bottom - w.top,
                },
                scale,
            ))
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2_app_kit::{
        NSStatusWindowLevel, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    /// A non-activating, status-level, click-through window on every space.
    ///
    /// NOTE: written against the objc2-app-kit 0.3 sources; not compiled or
    /// run on a Mac yet. winit's `with_active(false)` (see
    /// [`window_attributes`]) makes it show with `orderFront`, not
    /// `makeKeyAndOrderFront`.
    pub fn configure(window: &slint::Window, interactive: bool) {
        let ns_window = window
            .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
                RawWindowHandle::AppKit(h) => {
                    // SAFETY: winit's NSView pointer is valid while the
                    // window lives, and we're on the main thread (the UI
                    // thread) with the window alive for this call.
                    let view: &NSView = unsafe { h.ns_view.cast::<NSView>().as_ref() };
                    view.window()
                }
                _ => None,
            })
            .flatten();
        let Some(ns_window) = ns_window else {
            warn!("Overlay: no NSWindow to make passive");
            return;
        };
        ns_window.setStyleMask(ns_window.styleMask() | NSWindowStyleMask::NonactivatingPanel);
        ns_window.setLevel(NSStatusWindowLevel);
        ns_window.setIgnoresMouseEvents(!interactive);
        ns_window.setHidesOnDeactivate(false);
        ns_window.setCanHide(false);
        ns_window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
mod x11 {
    use super::*;
    use slint::winit_030::winit::window::WindowLevel;

    pub fn configure(window: &slint::Window, interactive: bool) {
        let done = window.with_winit_window(|w| {
            w.set_window_level(WindowLevel::AlwaysOnTop);
            if let Err(e) = w.set_cursor_hittest(interactive) {
                debug!("Overlay: click-through unavailable: {e}");
            }
        });
        if done.is_none() {
            warn!("Overlay: no native window to make passive");
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn passive_style_has_the_four_flags() {
        use ::windows_sys::Win32::UI::WindowsAndMessaging::*;
        let s = windows::PASSIVE_EX_STYLE;
        for flag in [
            WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW,
            WS_EX_TRANSPARENT,
            WS_EX_LAYERED,
        ] {
            assert_eq!(s & flag, flag);
        }
    }

    #[test]
    fn overlay_attributes_only_apply_while_creating_it() {
        let plain = WindowAttributes::default();
        assert!(plain.active);
        assert!(window_attributes(plain.clone()).active);
        let ours = creating_overlay(|| window_attributes(plain));
        assert!(!ours.active);
        assert!(!ours.decorations);
    }
}
