//! Where dictated text goes (spec §5.3, §8.6).
//!
//! The focused window (the clipboard / simulated-keys paste path), medict's
//! own notepad (a [`TextTarget`] in the app, handed to the core with
//! [`Core::set_notepad`](crate::Core::set_notepad)), or a field anchored with
//! [`Core::anchor_focused`](crate::Core::anchor_focused) (a
//! [`focus::ControlTarget`]). The notepad wins over the anchor, the anchor
//! over the focused window.

use crate::events::NoticeCode;
use crate::store::{DictationRecord, TargetBackend, TargetInfo};
use std::fmt;

pub mod diagnose;
pub mod focus;
pub mod locate;
#[cfg(windows)]
mod win;
use std::sync::Arc;

/// Where dictated text goes now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The focused window, through the paste path.
    Active,
    /// medict's dictation notepad, written directly into its model.
    Notepad,
    /// A field anchored with [`Core::anchor_focused`](crate::Core::anchor_focused).
    Anchored(AnchorSummary),
}

/// What the pill and the tray show about an anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorSummary {
    /// The application's executable, e.g. `RIS.exe`.
    pub app: String,
    /// The field's UI Automation name; may be empty.
    pub field: String,
    pub backend: TargetBackend,
}

/// The destination with the notepad over the anchor over the focused window.
pub fn destination(notepad: bool, anchor: Option<&AnchorSummary>) -> Target {
    match (notepad, anchor) {
        (true, _) => Target::Notepad,
        (false, Some(a)) => Target::Anchored(a.clone()),
        (false, None) => Target::Active,
    }
}

/// Writing into the anchored field failed. The text was put on the
/// clipboard; `code` is the notice to raise (`AnchorLost` when the field is
/// gone, `AnchorInsertFailed` otherwise).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorFailure {
    pub code: NoticeCode,
    pub detail: String,
}

impl fmt::Display for AnchorFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "anchored field ({:?}): {}", self.code, self.detail)
    }
}

impl std::error::Error for AnchorFailure {}

/// Inserts `text` into an anchored `target`; on failure puts it on the
/// clipboard with `copy` and says which notice applies.
pub fn insert_anchored(
    target: &dyn TextTarget,
    text: &str,
    copy: impl Fn(&str),
) -> Result<InsertReport, AnchorFailure> {
    let result = if target.is_alive() {
        target.insert_at_caret(text)
    } else {
        Err(TargetError::Gone)
    };
    result.map_err(|e| {
        copy(text);
        AnchorFailure {
            code: if e == TargetError::Gone {
                NoticeCode::AnchorLost
            } else {
                NoticeCode::AnchorInsertFailed
            },
            detail: e.to_string(),
        }
    })
}

/// What an insertion did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InsertReport {
    /// Byte offset in the target's text where the text went.
    pub offset: usize,
}

/// Why a [`TextTarget`] call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    /// The target no longer exists (window closed).
    Gone,
    /// The control or platform doesn't offer this operation.
    Unsupported,
    /// Any other failure, with a description.
    Failed(String),
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TargetError::Gone => write!(f, "the text target is gone"),
            TargetError::Unsupported => write!(f, "not supported by this text target"),
            TargetError::Failed(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for TargetError {}

/// A text field medict writes into without the clipboard or the focus.
/// Called from the dictation threads, never the UI thread.
pub trait TextTarget: Send + Sync {
    /// Inserts `text` at the target's own caret (replacing its selection).
    fn insert_at_caret(&self, text: &str) -> Result<InsertReport, TargetError>;
    /// Restore the last dictation snapshot only when the document still matches.
    fn undo_dictation(&self) -> bool {
        false
    }
    /// Current document and insertion offset, when both are known.
    fn insertion_context(&self) -> Result<(String, usize), TargetError> {
        let caret = self.caret()?.ok_or(TargetError::Unsupported)?;
        Ok((self.read_text()?, caret))
    }
    /// The whole text (for corrections, §6).
    fn read_text(&self) -> Result<String, TargetError>;
    /// The caret's byte offset in [`read_text`](Self::read_text), if known.
    fn caret(&self) -> Result<Option<usize>, TargetError>;
    /// Whether the target still exists.
    fn is_alive(&self) -> bool;
    /// The dictation the insertions since the last call belong to, with its
    /// 16 kHz audio. Lets a target that tracks dictations (the notepad) link
    /// its text to the record. Must not block. The default ignores it.
    fn dictation_finished(&self, _record: &DictationRecord, _samples: Arc<[f32]>) {}
    /// The control's identity, for the dictation store. `None` by default.
    fn target_info(&self) -> Option<TargetInfo> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Fake {
        alive: bool,
        result: Result<InsertReport, TargetError>,
    }

    impl TextTarget for Fake {
        fn insert_at_caret(&self, _text: &str) -> Result<InsertReport, TargetError> {
            self.result.clone()
        }
        fn read_text(&self) -> Result<String, TargetError> {
            Err(TargetError::Unsupported)
        }
        fn caret(&self) -> Result<Option<usize>, TargetError> {
            Ok(None)
        }
        fn is_alive(&self) -> bool {
            self.alive
        }
    }

    #[test]
    fn notepad_wins_over_anchor_over_active() {
        let a = AnchorSummary {
            app: "RIS.exe".into(),
            field: String::new(),
            backend: TargetBackend::Win32Edit,
        };
        assert_eq!(destination(true, Some(&a)), Target::Notepad);
        assert_eq!(destination(false, Some(&a)), Target::Anchored(a.clone()));
        assert_eq!(destination(false, None), Target::Active);
    }

    #[test]
    fn anchor_failures_copy_the_text_and_pick_the_notice() {
        let copied = Mutex::new(Vec::<String>::new());
        let copy = |t: &str| copied.lock().expect("lock").push(t.to_string());
        let ok = Fake {
            alive: true,
            result: Ok(InsertReport { offset: 3 }),
        };
        assert_eq!(
            insert_anchored(&ok, "a", copy),
            Ok(InsertReport { offset: 3 })
        );
        let gone = Fake {
            alive: false,
            result: Ok(InsertReport { offset: 0 }),
        };
        let e = insert_anchored(&gone, "b", copy).expect_err("gone");
        assert_eq!(e.code, NoticeCode::AnchorLost);
        let broken = Fake {
            alive: true,
            result: Err(TargetError::Failed("refused".into())),
        };
        let e = insert_anchored(&broken, "c", copy).expect_err("failed");
        assert_eq!(e.code, NoticeCode::AnchorInsertFailed);
        assert_eq!(*copied.lock().expect("lock"), vec!["b", "c"]);
    }
}
