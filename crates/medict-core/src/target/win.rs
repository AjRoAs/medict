//! Windows backends of the focus reader (spec §5.3): Win32 Edit/RichEdit
//! through window messages (works with the window covered or unfocused),
//! anything else through UI Automation (`TextPattern`, then `ValuePattern`).
//! Runs only on the focus reader thread.

use super::diagnose::{Capabilities, TargetDiagnosis, MAX_VALUE_CHARS};
use super::focus::{utf16_to_byte, Snapshot};
use super::{InsertReport, TargetError};
use crate::output::elevated::foreground_window_is_elevated;
use crate::store::{TargetBackend, TargetInfo};
use log::debug;
use std::ffi::c_void;
use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
    IUIAutomationTextPattern, IUIAutomationValuePattern, TextPatternRangeEndpoint_End,
    TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_ClassNamePropertyId, UIA_TextPatternId,
    UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowLongW, GetWindowThreadProcessId,
    IsWindow, SendMessageTimeoutW, GUITHREADINFO, GWL_STYLE, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    WM_GETTEXT,
};

const WM_GETTEXTLENGTH: u32 = 0x000E;
const EM_GETSEL: u32 = 0x00B0;
/// Per window message; `SMTO_ABORTIFHUNG` returns at once for a hung window.
const MESSAGE_TIMEOUT_MS: u32 = 1000;
/// UIA connection and transaction timeouts.
const UIA_TIMEOUT_MS: u32 = 1500;

/// The reader thread's state: COM initialised, UIA created on first use.
pub(crate) struct Session {
    com: bool,
    uia: Option<IUIAutomation>,
    /// Elements seen by `diagnose` (anchoring), by runtime id, newest last.
    elements: Vec<(Vec<i32>, IUIAutomationElement)>,
}

/// How many diagnosed elements `Session` keeps (anchors are few).
const KEEP_ELEMENTS: usize = 4;
const EM_REPLACESEL: u32 = 0x00C2;

impl Drop for Session {
    fn drop(&mut self) {
        self.elements.clear();
        self.uia = None;
        if self.com {
            // SAFETY: balances the successful CoInitializeEx in `new` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn failed(what: &str, e: impl std::fmt::Display) -> TargetError {
    TargetError::Failed(format!("{what}: {e}"))
}

fn to_u64(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

fn to_hwnd(v: u64) -> HWND {
    HWND(v as usize as *mut c_void)
}

impl Session {
    pub(crate) fn new() -> Self {
        // SAFETY: called once at the start of the reader thread.
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Session {
            com,
            uia: None,
            elements: Vec::new(),
        }
    }

    fn uia(&mut self) -> Result<&IUIAutomation, TargetError> {
        if self.uia.is_none() {
            // SAFETY: COM is initialised on this thread.
            let uia = unsafe {
                match CoCreateInstance::<_, IUIAutomation>(
                    &CUIAutomation8,
                    None,
                    CLSCTX_INPROC_SERVER,
                ) {
                    Ok(uia) => {
                        if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
                            let _ = uia2.SetConnectionTimeout(UIA_TIMEOUT_MS);
                            let _ = uia2.SetTransactionTimeout(UIA_TIMEOUT_MS);
                        }
                        uia
                    }
                    Err(_) => CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                        .map_err(|e| failed("creating UI Automation", e))?,
                }
            };
            self.uia = Some(uia);
        }
        self.uia
            .as_ref()
            .ok_or_else(|| TargetError::Failed("no UI Automation".into()))
    }

    pub(crate) fn focused(&mut self, with_text: bool) -> Result<Snapshot, TargetError> {
        if foreground_window_is_elevated() {
            return Err(TargetError::Failed(
                "the focused window runs elevated; Windows blocks reading it".into(),
            ));
        }
        let (top, pid, focus) = foreground()?;
        let mut snap = Snapshot {
            info: TargetInfo {
                process_name: process_name(pid).unwrap_or_default(),
                process_id: pid,
                top_hwnd: Some(to_u64(top)),
                control_hwnd: focus.map(to_u64),
                ..TargetInfo::default()
            },
            ..Snapshot::default()
        };
        if pid == std::process::id() {
            // One of medict's own windows (the notepad): never UIA into ourselves.
            return Ok(snap);
        }
        let class = focus.map(class_name).unwrap_or_default();
        let edit = focus.filter(|_| is_edit_class(&class));
        if edit.is_some() {
            // Otherwise the UIA element's class name says more.
            snap.info.class_name = class;
        }

        let element = {
            let uia = self.uia()?;
            // SAFETY: UIA calls on this COM thread; failures are errors.
            unsafe {
                match edit {
                    Some(h) => uia.ElementFromHandle(h),
                    None => uia.GetFocusedElement(),
                }
            }
        };
        let element = match element {
            Ok(e) => Some(e),
            Err(e) => {
                debug!("No UIA element for the focused control: {e}");
                None
            }
        };
        if let Some(el) = &element {
            describe(el, &mut snap.info);
        }

        if let Some(h) = edit {
            snap.info.backend = TargetBackend::Win32Edit;
            if with_text {
                match read_edit(h, &snap.info.class_name) {
                    Ok((text, caret)) => {
                        snap.text = Some(text);
                        snap.caret = caret;
                    }
                    Err(e) => debug!("Reading the edit control: {e}"),
                }
            }
        } else if let Some(el) = &element {
            snap.info.backend = uia_backend(el);
            if with_text {
                if let Ok((text, caret)) = read_uia(el, snap.info.backend) {
                    snap.text = Some(text);
                    snap.caret = caret;
                }
            }
        }
        Ok(snap)
    }

    pub(crate) fn diagnose(&mut self) -> Result<TargetDiagnosis, TargetError> {
        let (top, pid, focus) = foreground()?;
        let process_name = process_name(pid).unwrap_or_default();
        let control_class = focus.map(class_name).unwrap_or_default();
        let mut d = TargetDiagnosis {
            info: TargetInfo {
                process_name: process_name.clone(),
                process_id: pid,
                top_hwnd: Some(to_u64(top)),
                control_hwnd: focus.map(to_u64),
                ..TargetInfo::default()
            },
            window_class: class_name(top),
            caps: Capabilities {
                own_window: pid == std::process::id(),
                elevated: foreground_window_is_elevated(),
                word: process_name.eq_ignore_ascii_case("WINWORD.EXE") || control_class == "_WwG",
                ..Capabilities::default()
            },
            control_class,
            caret: None,
        };
        if d.caps.own_window || d.caps.elevated {
            return Ok(d);
        }
        let snap = self.focused(true)?;
        d.caps.win32_edit = snap.info.backend == TargetBackend::Win32Edit
            && focus.is_some_and(|h| !is_read_only(h));
        d.caps.text_readable = snap.text.is_some();
        d.caps.caret_readable = snap.caret.is_some();
        d.caps.text_len = snap.text.as_deref().map_or(0, |t| t.chars().count());
        d.info = snap.info;
        let uia = self.uia()?;
        // SAFETY: UIA calls on this COM thread; failures leave the defaults.
        let element = unsafe { uia.GetFocusedElement() }.ok();
        // SAFETY: UIA calls on this COM thread; failures leave the defaults.
        unsafe {
            if let Some(el) = &element {
                d.caps.uia_text = el
                    .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                    .is_ok();
                if let Ok(vp) =
                    el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                {
                    d.caps.value_pattern = true;
                    d.caps.value_read_only = vp.CurrentIsReadOnly().map_or(true, |b| b.as_bool());
                }
            }
        }
        d.caret = snap.caret;
        if let (Some(el), Some(id)) = (element, d.info.uia_runtime_id.clone()) {
            self.elements.retain(|(k, _)| *k != id);
            self.elements.push((id, el));
            let excess = self.elements.len().saturating_sub(KEEP_ELEMENTS);
            self.elements.drain(..excess);
        }
        Ok(d)
    }

    /// The UIA element `info` describes: the one seen when anchoring while
    /// it still answers, else found again by automation id and class in its
    /// top-level window.
    fn element(&mut self, info: &TargetInfo) -> Result<IUIAutomationElement, TargetError> {
        let cached = info.uia_runtime_id.as_ref().and_then(|id| {
            self.elements
                .iter()
                .find(|(k, _)| k == id)
                .map(|(_, el)| el.clone())
        });
        // SAFETY: UIA calls on this COM thread; failures are errors.
        unsafe {
            if let Some(el) = cached.filter(|el| el.CurrentProcessId().is_ok()) {
                return Ok(el);
            }
            if info.automation_id.is_empty() {
                return Err(TargetError::Gone);
            }
            let top = to_hwnd(info.top_hwnd.ok_or(TargetError::Gone)?);
            if !IsWindow(Some(top)).as_bool() {
                return Err(TargetError::Gone);
            }
            let uia = self.uia()?;
            let root = uia
                .ElementFromHandle(top)
                .map_err(|e| failed("the anchored window", e))?;
            let by_id = uia
                .CreatePropertyCondition(
                    UIA_AutomationIdPropertyId,
                    &VARIANT::from(info.automation_id.as_str()),
                )
                .map_err(|e| failed("a UIA condition", e))?;
            let by_class = uia
                .CreatePropertyCondition(
                    UIA_ClassNamePropertyId,
                    &VARIANT::from(info.class_name.as_str()),
                )
                .map_err(|e| failed("a UIA condition", e))?;
            let both = uia
                .CreateAndCondition(&by_id, &by_class)
                .map_err(|e| failed("a UIA condition", e))?;
            root.FindFirst(TreeScope_Descendants, &both)
                .map_err(|_| TargetError::Gone)
        }
    }

    pub(crate) fn insert(
        &mut self,
        mut info: TargetInfo,
        text: &str,
        caret: Option<usize>,
    ) -> Result<(InsertReport, TargetInfo), TargetError> {
        match info.backend {
            TargetBackend::Win32Edit => {
                let mut h = to_hwnd(info.control_hwnd.ok_or(TargetError::Gone)?);
                // SAFETY: IsWindow accepts any handle value.
                if !unsafe { IsWindow(Some(h)) }.as_bool() {
                    // The control was recreated: find it again in its window.
                    let el = self.element(&info)?;
                    // SAFETY: UIA property read on this COM thread.
                    h = unsafe { el.CurrentNativeWindowHandle() }
                        .ok()
                        .filter(|h| !h.is_invalid())
                        .ok_or(TargetError::Gone)?;
                    info.control_hwnd = Some(to_u64(h));
                }
                let offset = read_edit(h, &info.class_name)?.1.unwrap_or(0);
                // Edit controls break lines with CRLF.
                let crlf = text.replace("\r\n", "\n").replace('\n', "\r\n");
                let wide: Vec<u16> = crlf.encode_utf16().chain(Some(0)).collect();
                // wParam TRUE: the control's own Undo can take it back.
                send(h, EM_REPLACESEL, 1, wide.as_ptr() as isize).ok_or_else(|| {
                    TargetError::Failed("the edit control refused the text".into())
                })?;
                Ok((InsertReport { offset }, info))
            }
            TargetBackend::UiaValue => {
                let el = self.element(&info)?;
                // SAFETY: UIA calls on this COM thread; failures are errors.
                unsafe {
                    let vp: IUIAutomationValuePattern = el
                        .GetCurrentPatternAs(UIA_ValuePatternId)
                        .map_err(|e| failed("ValuePattern", e))?;
                    if vp.CurrentIsReadOnly().is_ok_and(|b| b.as_bool()) {
                        return Err(TargetError::Failed("the field is read-only".into()));
                    }
                    let value = vp
                        .CurrentValue()
                        .map_err(|e| failed("reading the value", e))?
                        .to_string();
                    let at = caret
                        .filter(|&c| value.is_char_boundary(c))
                        .unwrap_or(value.len());
                    let new = format!("{}{text}{}", &value[..at], &value[at..]);
                    if new.chars().count() > MAX_VALUE_CHARS {
                        return Err(TargetError::Failed(format!(
                            "the field would exceed {MAX_VALUE_CHARS} characters"
                        )));
                    }
                    vp.SetValue(&BSTR::from(new.as_str()))
                        .map_err(|e| failed("writing the value", e))?;
                    Ok((InsertReport { offset: at }, info))
                }
            }
            _ => Err(TargetError::Unsupported),
        }
    }

    pub(crate) fn focus_control(&mut self, info: &TargetInfo) -> Result<(), TargetError> {
        let el = self.element(info)?;
        // SAFETY: UIA call on this COM thread.
        unsafe { el.SetFocus() }.map_err(|e| failed("focusing the control", e))
    }

    pub(crate) fn read(
        &mut self,
        info: &TargetInfo,
    ) -> Result<(String, Option<usize>), TargetError> {
        match info.backend {
            TargetBackend::Win32Edit => {
                let h = to_hwnd(info.control_hwnd.ok_or(TargetError::Gone)?);
                // SAFETY: IsWindow accepts any handle value.
                if !unsafe { IsWindow(Some(h)) }.as_bool() {
                    return Err(TargetError::Gone);
                }
                read_edit(h, &info.class_name)
            }
            TargetBackend::UiaText | TargetBackend::UiaValue => {
                // An anchored element works unfocused; otherwise the focused
                // one, if it is still the same control.
                let el = match self.element(info) {
                    Ok(el) => el,
                    Err(_) => {
                        let uia = self.uia()?;
                        // SAFETY: UIA call on this COM thread.
                        let el = unsafe { uia.GetFocusedElement() }
                            .map_err(|e| failed("the focused element", e))?;
                        if info.uia_runtime_id.is_some() && runtime_id(&el) != info.uia_runtime_id {
                            return Err(TargetError::Failed("the control lost the focus".into()));
                        }
                        el
                    }
                };
                read_uia(&el, info.backend)
            }
            TargetBackend::Unknown | TargetBackend::WordCom | TargetBackend::FocusHop => {
                Err(TargetError::Unsupported)
            }
        }
    }

    /// The control's window exists, or its top-level window does and the
    /// control can be found again there (automation id) or doesn't need to
    /// be (focus hop).
    pub(crate) fn is_alive(&mut self, info: &TargetInfo) -> bool {
        // SAFETY: IsWindow accepts any handle value.
        let alive =
            |h: Option<u64>| h.is_some_and(|h| unsafe { IsWindow(Some(to_hwnd(h))) }.as_bool());
        alive(info.control_hwnd)
            || (alive(info.top_hwnd)
                && (info.backend == TargetBackend::FocusHop || !info.automation_id.is_empty()))
    }
}

/// The foreground window, its process id and the focused control's window.
fn foreground() -> Result<(HWND, u32, Option<HWND>), TargetError> {
    // SAFETY: plain Win32 queries on handles checked before use.
    unsafe {
        let top = GetForegroundWindow();
        if top.is_invalid() {
            return Err(TargetError::Gone);
        }
        let mut pid = 0u32;
        let thread = GetWindowThreadProcessId(top, Some(&mut pid));
        let mut gui = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let focus = GetGUIThreadInfo(thread, &mut gui)
            .ok()
            .map(|()| gui.hwndFocus)
            .filter(|h| !h.is_invalid());
        Ok((top, pid, focus))
    }
}

/// Whether an edit control has `ES_READONLY`.
fn is_read_only(h: HWND) -> bool {
    const ES_READONLY: i32 = 0x0800;
    // SAFETY: GetWindowLongW accepts any handle value.
    unsafe { GetWindowLongW(h, GWL_STYLE) & ES_READONLY != 0 }
}

/// Edit, RichEdit and their WinForms/Delphi/MFC variants.
fn is_edit_class(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    c.contains("edit") || c == "tmemo"
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: the buffer outlives the call; the length is clamped below.
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..usize::try_from(n).unwrap_or(0).min(buf.len())])
}

fn process_name(pid: u32) -> Option<String> {
    // SAFETY: the handle is checked and closed; the buffer outlives the call.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
        path.rsplit(['\\', '/']).next().map(str::to_string)
    }
}

/// Sends `msg` with a timeout. `None` when it failed (hung, blocked by
/// UIPI, gone).
fn send(h: HWND, msg: u32, w: usize, l: isize) -> Option<usize> {
    let mut out = 0usize;
    // SAFETY: `out` outlives the call; pointer arguments are the caller's.
    let r = unsafe {
        SendMessageTimeoutW(
            h,
            msg,
            WPARAM(w),
            LPARAM(l),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            MESSAGE_TIMEOUT_MS,
            Some(&mut out),
        )
    };
    (r.0 != 0).then_some(out)
}

/// Text and caret of a Win32 Edit/RichEdit.
fn read_edit(h: HWND, class: &str) -> Result<(String, Option<usize>), TargetError> {
    let no_answer = || TargetError::Failed("the edit control did not answer".into());
    let len = send(h, WM_GETTEXTLENGTH, 0, 0).ok_or_else(no_answer)?;
    let mut buf = vec![0u16; len + 1];
    let n = send(h, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize).ok_or_else(no_answer)?;
    let text = String::from_utf16_lossy(&buf[..n.min(len)]);
    // Windows marshals EM_GETSEL's pointers across processes; the return
    // value (16-bit halves) is the fallback.
    let (mut start, mut end) = (u32::MAX, u32::MAX);
    let packed = send(
        h,
        EM_GETSEL,
        &mut start as *mut u32 as usize,
        &mut end as *mut u32 as isize,
    );
    let caret = match (end, packed) {
        (u32::MAX, Some(p)) if p as u32 != u32::MAX => Some((p >> 16) & 0xFFFF),
        (u32::MAX, _) => None,
        (end, _) => Some(end as usize),
    };
    let crlf_as_one = class.to_ascii_lowercase().contains("richedit");
    let caret = caret.map(|u| utf16_to_byte(&text, u, crlf_as_one));
    Ok((text, caret))
}

/// Fills `info` with the element's UIA properties.
fn describe(el: &IUIAutomationElement, info: &mut TargetInfo) {
    // SAFETY: property getters on this COM thread; failures leave defaults.
    unsafe {
        info.uia_runtime_id = runtime_id(el);
        info.automation_id = el
            .CurrentAutomationId()
            .map(|s| s.to_string())
            .unwrap_or_default();
        info.name = el.CurrentName().map(|s| s.to_string()).unwrap_or_default();
        if info.class_name.is_empty() {
            info.class_name = el
                .CurrentClassName()
                .map(|s| s.to_string())
                .unwrap_or_default();
        }
        info.control_type = el.CurrentControlType().map(|t| t.0).unwrap_or(0);
        if info.control_hwnd.is_none() {
            info.control_hwnd = el
                .CurrentNativeWindowHandle()
                .ok()
                .filter(|h| !h.is_invalid())
                .map(to_u64);
        }
    }
}

fn runtime_id(el: &IUIAutomationElement) -> Option<Vec<i32>> {
    // SAFETY: the SAFEARRAY UIA returns is read within its bounds and destroyed.
    unsafe {
        let sa = el.GetRuntimeId().ok()?;
        if sa.is_null() {
            return None;
        }
        let ids = (|| {
            let lo = SafeArrayGetLBound(sa, 1).ok()?;
            let hi = SafeArrayGetUBound(sa, 1).ok()?;
            (lo..=hi)
                .map(|i| {
                    let mut v = 0i32;
                    SafeArrayGetElement(sa, &i, &mut v as *mut i32 as *mut c_void)
                        .ok()
                        .map(|()| v)
                })
                .collect::<Option<Vec<i32>>>()
        })();
        let _ = SafeArrayDestroy(sa);
        ids
    }
}

fn uia_backend(el: &IUIAutomationElement) -> TargetBackend {
    // SAFETY: pattern queries on this COM thread.
    unsafe {
        if el
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .is_ok()
        {
            TargetBackend::UiaText
        } else if el
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .is_ok()
        {
            TargetBackend::UiaValue
        } else {
            TargetBackend::Unknown
        }
    }
}

/// Text (and, with `TextPattern`, the caret) of a UIA element.
fn read_uia(
    el: &IUIAutomationElement,
    backend: TargetBackend,
) -> Result<(String, Option<usize>), TargetError> {
    // SAFETY: UIA calls on this COM thread; every failure is an error.
    unsafe {
        match backend {
            TargetBackend::UiaText => {
                let tp: IUIAutomationTextPattern = el
                    .GetCurrentPatternAs(UIA_TextPatternId)
                    .map_err(|e| failed("TextPattern", e))?;
                let doc = tp.DocumentRange().map_err(|e| failed("DocumentRange", e))?;
                let text = doc
                    .GetText(-1)
                    .map_err(|e| failed("reading the text", e))?
                    .to_string();
                // The caret: the length of the text from the start to the
                // selection's end.
                let caret = (|| {
                    let sel = tp.GetSelection().ok()?;
                    if sel.Length().ok()? < 1 {
                        return None;
                    }
                    let range = sel.GetElement(0).ok()?;
                    let head = doc.Clone().ok()?;
                    head.MoveEndpointByRange(
                        TextPatternRangeEndpoint_End,
                        &range,
                        TextPatternRangeEndpoint_End,
                    )
                    .ok()?;
                    Some(head.GetText(-1).ok()?.len())
                })();
                let caret = caret.map(|u| utf16_to_byte(&text, u, false));
                Ok((text, caret))
            }
            TargetBackend::UiaValue => {
                let vp: IUIAutomationValuePattern = el
                    .GetCurrentPatternAs(UIA_ValuePatternId)
                    .map_err(|e| failed("ValuePattern", e))?;
                let text = vp
                    .CurrentValue()
                    .map_err(|e| failed("reading the value", e))?
                    .to_string();
                Ok((text, None))
            }
            _ => Err(TargetError::Unsupported),
        }
    }
}
