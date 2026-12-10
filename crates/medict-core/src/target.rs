//! Where dictated text goes (spec §5.3, §8.6).
//!
//! Today: the focused window (the clipboard / simulated-keys paste path) or
//! medict's own notepad, which implements [`TextTarget`] in the app and is
//! handed to the core with [`Core::set_notepad`](crate::Core::set_notepad).
//! Anchored fields (phase 5) add their backends behind the same trait and a
//! `Target::Anchored` variant.

use crate::store::DictationRecord;
use std::fmt;

pub mod diagnose;
pub mod focus;
pub mod locate;
#[cfg(windows)]
mod win;
use std::sync::Arc;

/// Where dictated text goes now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The focused window, through the paste path.
    Active,
    /// medict's dictation notepad, written directly into its model.
    Notepad,
    // Phase 5: `Anchored(AnchorSummary)` for a field anchored with UIA/Win32.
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
}
