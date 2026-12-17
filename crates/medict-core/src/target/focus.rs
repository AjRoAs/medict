//! Reads the focused control of another application (spec §5.2, §5.3, §7.2):
//! who it is ([`TargetInfo`]), its text and its caret.
//!
//! UI Automation and COM run on one thread of their own (COM initialised
//! there), fed by a channel; callers wait for the answer with a timeout, so
//! a hung target app never blocks a dictation or the UI thread. Windows
//! only for now; other platforms answer [`TargetError::Unsupported`].

use super::diagnose::TargetDiagnosis;
use super::{InsertReport, TargetError, TextTarget};
use crate::store::TargetInfo;
use crossbeam_channel::{bounded, unbounded, Sender};
use log::warn;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[cfg(windows)]
use super::win::Session;

/// How long a caller waits for the reader thread. UIA calls have their own
/// (shorter) timeouts; this covers a thread stuck anyway.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);

/// The focused control: who it is and what it holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub info: TargetInfo,
    /// Its whole text, when asked for and readable.
    pub text: Option<String>,
    /// Caret byte offset in `text`, when known.
    pub caret: Option<usize>,
}

type Job = Box<dyn FnOnce(&mut Session) + Send>;

/// Handle to the reader thread, started at the first request.
#[derive(Default)]
pub struct FocusReader {
    jobs: OnceLock<Option<Sender<Job>>>,
}

impl FocusReader {
    /// A reader; its thread starts with the first request.
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `f` on the reader thread and waits for its answer.
    fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Session) -> Result<R, TargetError> + Send + 'static,
    ) -> Result<R, TargetError> {
        let jobs = self
            .jobs
            .get_or_init(start)
            .as_ref()
            .ok_or_else(|| TargetError::Failed("no focus reader thread".into()))?;
        let (tx, rx) = bounded(1);
        jobs.send(Box::new(move |s| {
            let _ = tx.send(f(s));
        }))
        .map_err(|_| TargetError::Failed("the focus reader stopped".into()))?;
        rx.recv_timeout(ANSWER_TIMEOUT)
            .map_err(|_| TargetError::Failed("the focused control did not answer".into()))?
    }

    /// The control with the keyboard focus, with its text and caret when
    /// `with_text`. Fails for an elevated target (Windows blocks reading
    /// it), with no focused window, or on timeout. For a window of medict
    /// itself only the process is filled in.
    pub fn focused(&self, with_text: bool) -> Result<Snapshot, TargetError> {
        self.call(move |s| s.focused(with_text))
    }

    /// Text and caret of the control `info` describes (a Win32 control by
    /// its handle, focused or not; a UIA control only while it has the focus).
    pub fn read(&self, info: &TargetInfo) -> Result<(String, Option<usize>), TargetError> {
        let info = info.clone();
        self.call(move |s| s.read(&info))
    }

    /// Whether the control (or at least its window) still exists.
    pub fn is_alive(&self, info: &TargetInfo) -> bool {
        let info = info.clone();
        self.call(move |s| Ok(s.is_alive(&info))).unwrap_or(false)
    }

    /// What medict can do with the focused field (spec §5.7).
    pub fn diagnose(&self) -> Result<TargetDiagnosis, TargetError> {
        self.call(|s| s.diagnose())
    }

    /// Inserts `text` into the control `info` describes at `caret` (a byte
    /// offset; `UiaValue` only, `None`: the end). Re-finds the control by
    /// automation id and class in its window when it was recreated; returns
    /// the identity it has now.
    pub fn insert(
        &self,
        info: &TargetInfo,
        text: &str,
        caret: Option<usize>,
    ) -> Result<(InsertReport, TargetInfo), TargetError> {
        let (info, text) = (info.clone(), text.to_string());
        self.call(move |s| s.insert(info, &text, caret))
    }

    /// Gives the control the keyboard focus (UI Automation), for the focus
    /// hop once its window is in front.
    pub fn focus_control(&self, info: &TargetInfo) -> Result<(), TargetError> {
        let info = info.clone();
        self.call(move |s| s.focus_control(&info))
    }

    /// The control as a [`TextTarget`]; `caret` is where a `UiaValue`
    /// backend inserts first.
    pub fn target(self: &Arc<Self>, info: TargetInfo, caret: Option<usize>) -> ControlTarget {
        ControlTarget {
            reader: Arc::clone(self),
            info: Mutex::new(info),
            caret: Mutex::new(caret),
        }
    }
}

fn start() -> Option<Sender<Job>> {
    let (tx, rx) = unbounded::<Job>();
    let spawned = std::thread::Builder::new()
        .name("focus-reader".into())
        .spawn(move || {
            let mut session = Session::new();
            for job in rx {
                job(&mut session);
            }
        });
    match spawned {
        Ok(_) => Some(tx),
        Err(e) => {
            warn!("Starting the focus reader thread: {e}");
            None
        }
    }
}

/// A control of another app, read and written through a [`FocusReader`]
/// with the backend in its [`TargetInfo`]. A `FocusHop` target can't write
/// by itself (the core pastes after bringing it to the front).
pub struct ControlTarget {
    reader: Arc<FocusReader>,
    info: Mutex<TargetInfo>,
    /// Where the next `UiaValue` insertion goes (bytes).
    caret: Mutex<Option<usize>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ControlTarget {
    /// The control's identity as last seen.
    pub fn info(&self) -> TargetInfo {
        lock(&self.info).clone()
    }
}

impl TextTarget for ControlTarget {
    fn insert_at_caret(&self, text: &str) -> Result<InsertReport, TargetError> {
        let caret = *lock(&self.caret);
        let (report, info) = self.reader.insert(&self.info(), text, caret)?;
        *lock(&self.info) = info;
        *lock(&self.caret) = Some(report.offset + text.len());
        Ok(report)
    }

    fn insertion_context(&self) -> Result<(String, usize), TargetError> {
        let (text, caret) = self.reader.read(&self.info())?;
        let at = caret
            .or(*lock(&self.caret))
            .ok_or(TargetError::Unsupported)?;
        Ok((text, at))
    }

    fn read_text(&self) -> Result<String, TargetError> {
        self.reader.read(&self.info()).map(|(text, _)| text)
    }

    fn caret(&self) -> Result<Option<usize>, TargetError> {
        self.reader.read(&self.info()).map(|(_, caret)| caret)
    }

    fn is_alive(&self) -> bool {
        self.reader.is_alive(&self.info())
    }

    fn target_info(&self) -> Option<TargetInfo> {
        Some(self.info())
    }
}

/// Byte offset in `text` of the UTF-16 offset `units`. With `crlf_as_one`
/// a `\r\n` counts as one unit: RichEdit's selection counts a paragraph
/// break as one character while `WM_GETTEXT` returns CRLF.
// Only the Windows backends (and the tests) convert UTF-16 offsets.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn utf16_to_byte(text: &str, units: usize, crlf_as_one: bool) -> usize {
    let mut n = 0;
    let mut prev_cr = false;
    for (i, c) in text.char_indices() {
        let skip = crlf_as_one && prev_cr && c == '\n';
        if !skip {
            if n >= units {
                return i;
            }
            n += c.len_utf16();
        }
        prev_cr = c == '\r';
    }
    text.len()
}

/// Stand-in for the platforms without a reader yet.
#[cfg(not(windows))]
pub(crate) struct Session;

#[cfg(not(windows))]
impl Session {
    fn new() -> Self {
        Session
    }

    fn focused(&mut self, _with_text: bool) -> Result<Snapshot, TargetError> {
        Err(TargetError::Unsupported)
    }

    fn read(&mut self, _info: &TargetInfo) -> Result<(String, Option<usize>), TargetError> {
        Err(TargetError::Unsupported)
    }

    fn is_alive(&mut self, _info: &TargetInfo) -> bool {
        false
    }

    fn diagnose(&mut self) -> Result<TargetDiagnosis, TargetError> {
        Err(TargetError::Unsupported)
    }

    fn insert(
        &mut self,
        _info: TargetInfo,
        _text: &str,
        _caret: Option<usize>,
    ) -> Result<(InsertReport, TargetInfo), TargetError> {
        Err(TargetError::Unsupported)
    }

    fn focus_control(&mut self, _info: &TargetInfo) -> Result<(), TargetError> {
        Err(TargetError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_offsets_to_bytes() {
        assert_eq!(utf16_to_byte("día", 2, false), 3);
        assert_eq!(utf16_to_byte("a😀b", 3, false), 5);
        assert_eq!(utf16_to_byte("ab", 9, false), 2);
        // RichEdit: the break is one character.
        assert_eq!(utf16_to_byte("a\r\nb", 2, true), 3);
        assert_eq!(utf16_to_byte("a\r\nb", 3, false), 3);
    }

    /// Manual: prints what the reader sees in the focused window.
    #[test]
    #[ignore = "reads the real desktop"]
    fn prints_the_focused_control() {
        let reader = FocusReader::new();
        let snap = reader.focused(true);
        println!("{snap:#?}");
        if let Ok(s) = snap {
            println!(
                "read back: {:?}",
                reader.read(&s.info).map(|(t, c)| (t.len(), c))
            );
        }
    }
}
