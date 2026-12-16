//! Glass windows: medict paints a blurred picture of what is behind each
//! window and draws its own title bar over it (Windows only; elsewhere the
//! windows keep the system frame and opaque colours).
//!
//! Windows' own blur (`DWMWA_SYSTEMBACKDROP_TYPE`) is not used: on some
//! machines it comes out flat for every application. The picture is taken when
//! a window is activated or starts moving, is kept small and blurred, stays in
//! memory and is never written or sent anywhere. Moving the window only shifts
//! which part of it is drawn.

use crate::Glass;
use slint::{ComponentHandle, Global};
use std::cell::{Cell, RefCell};

type SetDark = Box<dyn Fn(bool)>;

thread_local! {
    static DARK: Cell<bool> = const { Cell::new(false) };
    /// Sets the mode of each installed window.
    static WINDOWS: RefCell<Vec<SetDark>> = const { RefCell::new(Vec::new()) };
}

/// Sets up the look of a window. Call it before the window is first shown.
pub fn install<C>(component: &C)
where
    C: ComponentHandle + 'static,
    for<'a> Glass<'a>: Global<'a, C>,
{
    let weak = component.as_weak();
    WINDOWS.with_borrow_mut(|w| {
        w.push(Box::new(move |dark| {
            if let Some(c) = weak.upgrade() {
                c.global::<Glass>().set_dark(dark);
            }
        }));
    });
    #[cfg(windows)]
    windows::install(component);
}

/// Light or dark colours, in every installed window (UI thread).
pub fn set_dark(dark: bool) {
    if DARK.replace(dark) == dark {
        return;
    }
    WINDOWS.with_borrow(|w| w.iter().for_each(|set| set(dark)));
    #[cfg(windows)]
    windows::sync_all();
}

#[cfg(windows)]
mod windows {
    use super::DARK;
    use crate::Glass;
    use log::{debug, warn};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::{EventResult, WinitWindowAccessor};
    use slint::{ComponentHandle, Global, Image, Rgb8Pixel, SharedPixelBuffer};
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::rc::Rc;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Dwm::DwmFlush;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    /// The picture is this many times smaller than the screen.
    const SHRINK: i32 = 8;
    /// Radius of each blur pass, in picture pixels.
    const BLUR: usize = 4;
    /// Black behind the window becomes this grey, so dark text stays readable.
    const FLOOR: f32 = 130.0;
    /// In dark mode the picture starts at black, and is dimmed this much more
    /// so light text stays readable over a white desktop.
    const DIM: f32 = 0.7;
    /// The title bar and its three buttons, in logical pixels (`frame.slint`).
    const BAR_HEIGHT: i32 = 36;
    const BUTTONS_WIDTH: i32 = 138;
    /// Width of the edge that resizes the window, in logical pixels.
    const EDGE: i32 = 5;
    const SUBCLASS_ID: usize = 1;
    /// Posted to ourselves: bring the window's picture and state up to date.
    const MSG_SYNC: u32 = WM_APP + 0x4D;
    /// Posted to ourselves: take a new picture.
    const MSG_REFRESH: u32 = WM_APP + 0x4E;

    /// The whole desktop without one window, shrunk and blurred.
    struct Picture {
        x: i32,
        y: i32,
        width: usize,
        height: usize,
        pixels: Vec<[u8; 3]>,
    }

    struct Frame {
        picture: Option<Picture>,
        /// Position, size and mode the current backdrop was cut for.
        shown: Option<(i32, i32, i32, i32, bool)>,
        show: Rc<dyn Fn(Option<Image>, bool)>,
        /// Inside the system's move or resize loop.
        moving: bool,
        capturing: bool,
    }

    thread_local! {
        static FRAMES: RefCell<HashMap<isize, Frame>> = RefCell::default();
    }

    /// Sets up the glass of a window. Call it before the window is first shown.
    pub fn install<C>(component: &C)
    where
        C: ComponentHandle + 'static,
        for<'a> Glass<'a>: Global<'a, C>,
    {
        let glass = component.global::<Glass>();
        glass.set_on(true);
        glass.set_titlebar(true);
        let command = |command: fn(HWND)| {
            let weak = component.as_weak();
            move || {
                if let Some(h) = weak.upgrade().and_then(|c| hwnd(c.window())) {
                    command(h);
                }
            }
        };
        // Posted, so the window acts after Slint is done with the click.
        glass.on_minimize(command(|h| post(h, WM_SYSCOMMAND, SC_MINIMIZE)));
        glass.on_toggle_maximize(command(|h| {
            let maximized = unsafe { IsZoomed(h) } != 0;
            post(
                h,
                WM_SYSCOMMAND,
                if maximized { SC_RESTORE } else { SC_MAXIMIZE },
            );
        }));
        glass.on_close(command(|h| post(h, WM_CLOSE, 0)));

        let weak = component.as_weak();
        let show: Rc<dyn Fn(Option<Image>, bool)> = Rc::new(move |backdrop, maximized| {
            if let Some(c) = weak.upgrade() {
                let glass = c.global::<Glass>();
                glass.set_maximized(maximized);
                if let Some(backdrop) = backdrop {
                    glass.set_backdrop(backdrop);
                }
            }
        });
        // The native window exists from its first event on.
        let attached = Cell::new(false);
        component.window().on_winit_window_event(move |window, _| {
            if !attached.get() {
                if let Some(h) = hwnd(window) {
                    attached.set(true);
                    attach(h, Rc::clone(&show));
                }
            }
            EventResult::Propagate
        });
    }

    fn hwnd(window: &slint::Window) -> Option<HWND> {
        window
            .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
                RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
                _ => None,
            })
            .flatten()
    }

    fn post(h: HWND, message: u32, w: u32) {
        unsafe { PostMessageW(h, message, w as WPARAM, 0) };
    }

    /// The mode changed: cut every backdrop again.
    pub fn sync_all() {
        let windows: Vec<isize> = FRAMES.with_borrow(|f| f.keys().copied().collect());
        for h in windows {
            post(h as HWND, MSG_SYNC, 0);
        }
    }

    fn attach(h: HWND, show: Rc<dyn Fn(Option<Image>, bool)>) {
        let frame = Frame {
            picture: None,
            shown: None,
            show,
            moving: false,
            capturing: false,
        };
        FRAMES.with_borrow_mut(|f| f.insert(h as isize, frame));
        if unsafe { SetWindowSubclass(h, Some(window_proc), SUBCLASS_ID, 0) } == 0 {
            warn!("The window frame could not be set up: it can't be dragged by its title bar");
        }
        post(h, MSG_REFRESH, 0);
    }

    fn with_frame<T>(h: HWND, f: impl FnOnce(&mut Frame) -> T) -> Option<T> {
        FRAMES.with(|frames| frames.try_borrow_mut().ok()?.get_mut(&(h as isize)).map(f))
    }

    /// Windows' "Transparency effects" setting (on when it can't be read).
    fn transparency_wanted() -> bool {
        winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
            .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
            .and_then(|k| k.get_value::<u32, _>("EnableTransparency"))
            .map_or(true, |v| v != 0)
    }

    /// Takes a new picture on another thread (it costs tens of milliseconds)
    /// and shows it when it is ready.
    fn refresh(h: HWND) {
        if unsafe { IsWindowVisible(h) == 0 || IsIconic(h) != 0 } || !transparency_wanted() {
            return;
        }
        let free = with_frame(h, |f| !std::mem::replace(&mut f.capturing, true));
        if free != Some(true) {
            return;
        }
        let id = h as isize;
        std::thread::spawn(move || {
            let picture = capture(id as HWND);
            if picture.is_none() {
                debug!("No picture of what is behind the window");
            }
            let delivered = slint::invoke_from_event_loop(move || {
                with_frame(id as HWND, |f| {
                    f.capturing = false;
                    if picture.is_some() {
                        f.picture = picture;
                        f.shown = None;
                    }
                });
                sync(id as HWND);
            });
            if let Err(e) = delivered {
                debug!("The window picture came too late: {e}");
            }
        });
    }

    /// Shows the part of the picture that is behind the window now. Returns
    /// whether the window has to be drawn again.
    fn sync(h: HWND) -> bool {
        let mut client = RECT::default();
        let mut origin = POINT::default();
        unsafe {
            if IsIconic(h) != 0 || GetClientRect(h, &mut client) == 0 {
                return false;
            }
            ClientToScreen(h, &mut origin);
        }
        let place = (origin.x, origin.y, client.right, client.bottom, DARK.get());
        if place.2 <= 0 || place.3 <= 0 {
            return false;
        }
        let Some((show, backdrop)) = with_frame(h, |f| {
            let backdrop = match &f.picture {
                Some(p) if f.shown != Some(place) => {
                    f.shown = Some(place);
                    Some(p.behind(place.0, place.1, place.2 as u32, place.3 as u32, place.4))
                }
                _ => None,
            };
            (Rc::clone(&f.show), backdrop)
        }) else {
            return false;
        };
        let changed = backdrop.is_some();
        // Not under the borrow: Slint may send this window messages.
        show(backdrop, unsafe { IsZoomed(h) } != 0);
        changed
    }

    /// Where the mouse is on a window that draws its own frame.
    fn hit_test(x: i32, y: i32, width: i32, height: i32, dpi: i32, maximized: bool) -> u32 {
        let px = |v: i32| v * dpi / 96;
        if !maximized {
            let (left, right) = (x < px(EDGE), x >= width - px(EDGE));
            let (top, bottom) = (y < px(EDGE), y >= height - px(EDGE));
            match (left, right, top, bottom) {
                (true, _, true, _) => return HTTOPLEFT,
                (_, true, true, _) => return HTTOPRIGHT,
                (true, _, _, true) => return HTBOTTOMLEFT,
                (_, true, _, true) => return HTBOTTOMRIGHT,
                (true, ..) => return HTLEFT,
                (_, true, ..) => return HTRIGHT,
                (_, _, true, _) => return HTTOP,
                (_, _, _, true) => return HTBOTTOM,
                _ => {}
            }
        }
        if y < px(BAR_HEIGHT) && x < width - px(BUTTONS_WIDTH) {
            HTCAPTION
        } else {
            HTCLIENT
        }
    }

    unsafe extern "system" fn window_proc(
        h: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        match message {
            WM_NCHITTEST => {
                let hit = DefSubclassProc(h, message, w, l);
                if hit != HTCLIENT as LRESULT {
                    return hit;
                }
                let mut p = POINT {
                    x: i32::from(l as i16),
                    y: i32::from((l >> 16) as i16),
                };
                let mut r = RECT::default();
                ScreenToClient(h, &mut p);
                GetClientRect(h, &mut r);
                let dpi = GetDpiForWindow(h) as i32;
                return hit_test(p.x, p.y, r.right, r.bottom, dpi, IsZoomed(h) != 0) as LRESULT;
            }
            WM_ENTERSIZEMOVE => {
                with_frame(h, |f| f.moving = true);
                refresh(h);
            }
            WM_EXITSIZEMOVE => {
                with_frame(h, |f| f.moving = false);
                post(h, MSG_SYNC, 0);
            }
            WM_WINDOWPOSCHANGED => {
                let result = DefSubclassProc(h, message, w, l);
                if with_frame(h, |f| f.moving) == Some(true) {
                    // In the system's move loop WM_PAINT waits for the mouse
                    // to rest, and the picture would move with the window.
                    if sync(h) {
                        RedrawWindow(
                            h,
                            std::ptr::null(),
                            std::ptr::null_mut(),
                            RDW_INTERNALPAINT | RDW_INVALIDATE | RDW_UPDATENOW,
                        );
                    }
                } else {
                    // Slint itself may be moving the window: not from in here.
                    post(h, MSG_SYNC, 0);
                }
                return result;
            }
            WM_ACTIVATE if w & 0xffff != WA_INACTIVE as usize => post(h, MSG_REFRESH, 0),
            WM_SHOWWINDOW if w != 0 => post(h, MSG_REFRESH, 0),
            WM_DISPLAYCHANGE => post(h, MSG_REFRESH, 0),
            MSG_SYNC => {
                sync(h);
                return 0;
            }
            MSG_REFRESH => {
                refresh(h);
                return 0;
            }
            WM_NCDESTROY => {
                FRAMES.with(|f| {
                    if let Ok(mut f) = f.try_borrow_mut() {
                        f.remove(&(h as isize));
                    }
                });
                RemoveWindowSubclass(h, Some(window_proc), SUBCLASS_ID);
            }
            _ => {}
        }
        DefSubclassProc(h, message, w, l)
    }

    /// Takes the picture. `None` when the window can't be left out of it
    /// (before Windows 10 2004) or the screen can't be read.
    fn capture(h: HWND) -> Option<Picture> {
        unsafe {
            if SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE) == 0 {
                return None;
            }
            // The window is gone from captures once the desktop is composed again.
            DwmFlush();
            DwmFlush();
            let picture = grab_desktop();
            SetWindowDisplayAffinity(h, WDA_NONE);
            let (x, y, width, height, mut pixels) = picture?;
            blur(&mut pixels, width, height, BLUR);
            Some(Picture {
                x,
                y,
                width,
                height,
                pixels: pixels.into_iter().map(|p| p.map(|v| v as u8)).collect(),
            })
        }
    }

    type Grab = (i32, i32, usize, usize, Vec<[f32; 3]>);

    /// The whole desktop, shrunk, with its tones adjusted.
    unsafe fn grab_desktop() -> Option<Grab> {
        let (x, y) = (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        );
        let (screen_width, screen_height) = (
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        );
        let (width, height) = (screen_width / SHRINK, screen_height / SHRINK);
        if width < 2 || height < 2 {
            return None;
        }
        let screen = GetDC(std::ptr::null_mut());
        let memory = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top row first
            biPlanes: 1,
            biBitCount: 32,
            ..std::mem::zeroed()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(
            memory,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        let mut pixels = None;
        if !bitmap.is_null() && !bits.is_null() {
            let old = SelectObject(memory, bitmap as HGDIOBJ);
            SetStretchBltMode(memory, HALFTONE);
            let copied = StretchBlt(
                memory,
                0,
                0,
                width,
                height,
                screen,
                x,
                y,
                screen_width,
                screen_height,
                SRCCOPY,
            );
            GdiFlush();
            if copied != 0 {
                let bgra =
                    std::slice::from_raw_parts(bits as *const [u8; 4], (width * height) as usize);
                pixels = Some(bgra.iter().map(|p| tone([p[2], p[1], p[0]])).collect());
            }
            SelectObject(memory, old);
        }
        if !bitmap.is_null() {
            DeleteObject(bitmap as HGDIOBJ);
        }
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), screen);
        Some((x, y, width as usize, height as usize, pixels?))
    }

    /// Livelier colour, on a range that starts at [`FLOOR`].
    fn tone(rgb: [u8; 3]) -> [f32; 3] {
        let c = rgb.map(f32::from);
        let luma = c[0] * 0.3 + c[1] * 0.59 + c[2] * 0.11;
        c.map(|v| FLOOR + (luma + (v - luma) * 1.5).clamp(0.0, 255.0) * (255.0 - FLOOR) / 255.0)
    }

    /// Three box blurs in each direction: close to a Gaussian one.
    fn blur(pixels: &mut [[f32; 3]], width: usize, height: usize, radius: usize) {
        let size = (2 * radius + 1) as f32;
        let mut source = pixels.to_vec();
        for _ in 0..3 {
            for (lines, length, line_step, step) in
                [(height, width, width, 1), (width, height, 1, width)]
            {
                source.copy_from_slice(pixels);
                for line in 0..lines {
                    let at = |i: isize| {
                        source[line * line_step + i.clamp(0, length as isize - 1) as usize * step]
                    };
                    let r = radius as isize;
                    let mut sum = [0f32; 3];
                    for i in -r..=r {
                        let p = at(i);
                        (0..3).for_each(|c| sum[c] += p[c]);
                    }
                    for i in 0..length {
                        pixels[line * line_step + i * step] = sum.map(|s| s / size);
                        let (next, last) = (at(i as isize + r + 1), at(i as isize - r));
                        (0..3).for_each(|c| sum[c] += next[c] - last[c]);
                    }
                }
            }
        }
    }

    impl Picture {
        /// The part behind a window at this screen position, at its size.
        fn behind(&self, x: i32, y: i32, width: u32, height: u32, dark: bool) -> Image {
            let mut out = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
            // Picture pixel and fraction for a screen coordinate.
            let place = |v: i32, length: usize| {
                let v = (v as f32 + 0.5) / SHRINK as f32 - 0.5;
                let v = v.clamp(0.0, (length - 1) as f32 - 0.001);
                (v as usize, v.fract())
            };
            let columns: Vec<_> = (0..width as i32)
                .map(|i| place(x - self.x + i, self.width))
                .collect();
            let rows = out.make_mut_slice().chunks_exact_mut(width as usize);
            for (j, row) in rows.enumerate() {
                let (py, fy) = place(y - self.y + j as i32, self.height);
                let top = &self.pixels[py * self.width..][..self.width];
                let bottom = &self.pixels[(py + 1) * self.width..][..self.width];
                for (pixel, &(px, fx)) in row.iter_mut().zip(&columns) {
                    let mix = |c: usize| {
                        let t = f32::from(top[px][c]) * (1.0 - fx) + f32::from(top[px + 1][c]) * fx;
                        let b = f32::from(bottom[px][c]) * (1.0 - fx)
                            + f32::from(bottom[px + 1][c]) * fx;
                        let v = t * (1.0 - fy) + b * fy;
                        (if dark { (v - FLOOR) * DIM } else { v }) as u8
                    };
                    *pixel = Rgb8Pixel::new(mix(0), mix(1), mix(2));
                }
            }
            Image::from_rgb8(out)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn blur_keeps_flat_areas_and_spreads_edges() {
            let mut flat = vec![[90.0; 3]; 20 * 10];
            blur(&mut flat, 20, 10, 4);
            assert!(flat.iter().all(|p| (p[0] - 90.0).abs() < 0.01));

            let mut edge: Vec<_> = (0..200)
                .map(|i| [if i % 20 < 10 { 0.0 } else { 200.0 }; 3])
                .collect();
            blur(&mut edge, 20, 10, 4);
            assert!(edge[0][0] < edge[9][0] && edge[9][0] < edge[10][0]);
            assert!(edge[10][0] < edge[19][0] && edge[19][0] <= 200.1);
        }

        #[test]
        fn the_backdrop_follows_the_window() {
            // Each picture column is 10 brighter than the one before.
            let picture = Picture {
                x: -80,
                y: 0,
                width: 20,
                height: 4,
                pixels: (0..80).map(|i| [(i % 20) as u8 * 10; 3]).collect(),
            };
            let first = |x: i32| {
                picture
                    .behind(x, 8, 4, 4, false)
                    .to_rgb8()
                    .unwrap()
                    .as_slice()[0]
                    .r
            };
            assert!(first(0).abs_diff(95) <= 1, "{}", first(0));
            assert!(first(16).abs_diff(115) <= 1, "{}", first(16));
            // Off the desktop on both sides: the nearest edge.
            assert_eq!(first(-500), 0);
            assert!(first(5000) >= 189);
        }

        #[test]
        fn dark_mode_dims_the_picture() {
            let flat = |v: u8| {
                let picture = Picture {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                    pixels: vec![[v; 3]; 4],
                };
                picture
                    .behind(0, 0, 4, 4, true)
                    .to_rgb8()
                    .unwrap()
                    .as_slice()[0]
                    .r
            };
            assert_eq!(flat(FLOOR as u8), 0);
            assert!((86..=88).contains(&flat(255)));
        }

        #[test]
        fn black_stays_light_enough_for_dark_text() {
            assert_eq!(tone([0; 3]), [FLOOR; 3]);
            assert!(tone([255; 3])[0] > 254.9);
        }

        #[test]
        fn the_frame_drags_resizes_and_leaves_the_buttons_alone() {
            let at = |x, y, maximized| hit_test(x, y, 1000, 700, 96, maximized);
            assert_eq!(at(300, 20, false), HTCAPTION);
            assert_eq!(at(950, 20, false), HTCLIENT);
            assert_eq!(at(300, 40, false), HTCLIENT);
            assert_eq!(at(0, 0, false), HTTOPLEFT);
            assert_eq!(at(999, 699, false), HTBOTTOMRIGHT);
            assert_eq!(at(0, 300, false), HTLEFT);
            assert_eq!(at(0, 0, true), HTCAPTION);
            // At 200 % the bar is twice as tall.
            assert_eq!(hit_test(300, 60, 2000, 1400, 192, false), HTCAPTION);
        }
    }
}
