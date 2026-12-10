//! Target diagnostic (spec §5.7): what medict can do with the focused text
//! field, to decide per application which anchoring backend is worth it.

use crate::events::NoticeCode;
use crate::store::{TargetBackend, TargetInfo};
use std::fmt;

/// Above this many characters, rewriting the whole value (`UiaValue`) is
/// too slow to be a backend (spec §5.3).
pub const MAX_VALUE_CHARS: usize = 50_000;

/// What the focused control offers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// The focus is in one of medict's own windows.
    pub own_window: bool,
    /// The app runs at a higher integrity level (Windows blocks medict).
    pub elevated: bool,
    /// A writable Win32 Edit/RichEdit (`EM_REPLACESEL` works unfocused).
    pub win32_edit: bool,
    /// UI Automation `TextPattern` is available.
    pub uia_text: bool,
    /// UI Automation `ValuePattern` is available...
    pub value_pattern: bool,
    /// ...but read-only.
    pub value_read_only: bool,
    /// Microsoft Word (process `WINWORD.EXE` or class `_WwG`).
    pub word: bool,
    pub text_readable: bool,
    pub caret_readable: bool,
    /// Characters in the text, when readable.
    pub text_len: usize,
}

/// Where dictation into this field can go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Anchoring works with the window covered or unfocused, with this backend.
    Anchor(TargetBackend),
    /// Only by bringing the window to the front (focus hop) and pasting.
    FocusHop,
    /// Neither: dictate into the notepad.
    NotepadOnly,
}

/// The best destination for a field with `caps`.
pub fn verdict(caps: &Capabilities) -> Verdict {
    if caps.own_window || caps.elevated {
        Verdict::NotepadOnly
    } else if caps.win32_edit {
        Verdict::Anchor(TargetBackend::Win32Edit)
    } else if caps.word {
        // shortcut: no Word COM backend yet (needs an STA thread and
        // IDispatch); Word is reached with the focus hop. Add `WordCom` if
        // the flicker matters to users.
        Verdict::FocusHop
    } else if caps.value_pattern && !caps.value_read_only && caps.text_len <= MAX_VALUE_CHARS {
        Verdict::Anchor(TargetBackend::UiaValue)
    } else {
        Verdict::FocusHop
    }
}

/// The backend to anchor a field with, or the notice explaining why it
/// can't be anchored.
pub fn anchor_backend(
    caps: &Capabilities,
    allow_focus_hop: bool,
) -> Result<TargetBackend, NoticeCode> {
    if caps.elevated {
        return Err(NoticeCode::AnchorElevated);
    }
    match verdict(caps) {
        Verdict::Anchor(b) => Ok(b),
        Verdict::FocusHop if allow_focus_hop => Ok(TargetBackend::FocusHop),
        Verdict::FocusHop | Verdict::NotepadOnly => Err(NoticeCode::AnchorUnavailable),
    }
}

/// Everything the diagnostic found about the focused field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetDiagnosis {
    pub info: TargetInfo,
    /// Class of the top-level window.
    pub window_class: String,
    /// Class of the focused control's own window (Win32).
    pub control_class: String,
    pub caps: Capabilities,
    /// Caret byte offset in the field's text, when readable.
    pub caret: Option<usize>,
}

impl TargetDiagnosis {
    /// See [`verdict`].
    pub fn verdict(&self) -> Verdict {
        verdict(&self.caps)
    }
}

/// A readable name for a UIA control type id.
pub fn control_type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50003 => "ComboBox",
        50004 => "Edit",
        50020 => "Text",
        50025 => "Custom",
        50030 => "Document",
        50032 => "Window",
        50033 => "Pane",
        0 => "unknown",
        _ => "other",
    }
}

impl fmt::Display for TargetDiagnosis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let yes = |b: bool| if b { "yes" } else { "no" };
        let (i, c) = (&self.info, &self.caps);
        writeln!(
            f,
            "Process:         {} (pid {})",
            i.process_name, i.process_id
        )?;
        writeln!(f, "Elevated:        {}", yes(c.elevated))?;
        writeln!(f, "Window class:    {}", self.window_class)?;
        writeln!(f, "Control class:   {}", self.control_class)?;
        writeln!(
            f,
            "Control type:    {} ({})",
            control_type_name(i.control_type),
            i.control_type
        )?;
        writeln!(f, "UIA class name:  {}", i.class_name)?;
        writeln!(f, "Automation id:   {}", i.automation_id)?;
        writeln!(f, "Name:            {}", i.name)?;
        writeln!(f, "Win32 Edit:      {}", yes(c.win32_edit))?;
        writeln!(f, "UIA TextPattern: {}", yes(c.uia_text))?;
        let value = match (c.value_pattern, c.value_read_only) {
            (false, _) => "no",
            (true, true) => "read-only",
            (true, false) => "settable",
        };
        writeln!(f, "UIA ValuePattern: {value}")?;
        writeln!(f, "Microsoft Word:  {}", yes(c.word))?;
        if c.text_readable {
            writeln!(f, "Text readable:   yes ({} characters)", c.text_len)?;
        } else {
            writeln!(f, "Text readable:   no")?;
        }
        writeln!(f, "Caret readable:  {}", yes(c.caret_readable))?;
        match self.verdict() {
            Verdict::Anchor(b) => write!(f, "Verdict:         anchor without focus ({b:?})"),
            Verdict::FocusHop => write!(f, "Verdict:         focus hop only"),
            Verdict::NotepadOnly => write!(f, "Verdict:         notepad only"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts() {
        let base = Capabilities::default();
        assert_eq!(verdict(&base), Verdict::FocusHop);
        let edit = Capabilities {
            win32_edit: true,
            uia_text: true,
            ..base.clone()
        };
        assert_eq!(verdict(&edit), Verdict::Anchor(TargetBackend::Win32Edit));
        let word = Capabilities {
            word: true,
            uia_text: true,
            ..base.clone()
        };
        assert_eq!(verdict(&word), Verdict::FocusHop);
        let value = Capabilities {
            value_pattern: true,
            text_len: 1000,
            ..base.clone()
        };
        assert_eq!(verdict(&value), Verdict::Anchor(TargetBackend::UiaValue));
        let read_only = Capabilities {
            value_read_only: true,
            ..value.clone()
        };
        assert_eq!(verdict(&read_only), Verdict::FocusHop);
        let huge = Capabilities {
            text_len: MAX_VALUE_CHARS + 1,
            ..value.clone()
        };
        assert_eq!(verdict(&huge), Verdict::FocusHop);
        let elevated = Capabilities {
            elevated: true,
            ..edit.clone()
        };
        assert_eq!(verdict(&elevated), Verdict::NotepadOnly);
        let own = Capabilities {
            own_window: true,
            ..base
        };
        assert_eq!(verdict(&own), Verdict::NotepadOnly);
    }

    #[test]
    fn anchor_backend_choice() {
        let base = Capabilities::default();
        let edit = Capabilities {
            win32_edit: true,
            ..base.clone()
        };
        assert_eq!(anchor_backend(&edit, false), Ok(TargetBackend::Win32Edit));
        assert_eq!(anchor_backend(&base, true), Ok(TargetBackend::FocusHop));
        assert_eq!(
            anchor_backend(&base, false),
            Err(NoticeCode::AnchorUnavailable)
        );
        let elevated = Capabilities {
            elevated: true,
            ..edit
        };
        assert_eq!(
            anchor_backend(&elevated, true),
            Err(NoticeCode::AnchorElevated)
        );
        let own = Capabilities {
            own_window: true,
            ..base
        };
        assert_eq!(
            anchor_backend(&own, true),
            Err(NoticeCode::AnchorUnavailable)
        );
    }
}
