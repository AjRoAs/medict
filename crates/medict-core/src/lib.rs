//! Medict dictation core. UI-agnostic: talks to the outside through `Host`
//! (events out) and never depends on a windowing toolkit.

pub mod events;
pub mod host;

pub use events::{CoreEvent, DictationState, Notice, NoticeCode, NoticeLevel};
pub use host::{Host, Paths};
