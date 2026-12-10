//! Medict dictation core. UI-agnostic: talks to the outside through `Host`
//! (events out) and never depends on a windowing toolkit.

pub mod audio;
pub mod engine;
pub mod events;
pub mod host;
pub mod memory;
pub mod models;
pub mod output;
pub mod profiles;
pub mod settings;
pub mod text;
pub mod transcription;

pub use events::{CoreEvent, DictationState, Notice, NoticeCode, NoticeLevel};
pub use host::{Host, Paths};
pub use profiles::{Profile, ProfileStore, PunctuationMode, Replacement};
pub use settings::{
    Activation, ButtonAction, ChunkingSettings, PasteMethod, Settings, SettingsStore,
    StreamingOutput,
};
