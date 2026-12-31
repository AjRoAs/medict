//! Medict dictation core. UI-agnostic: talks to the outside through `Host`
//! (events out) and never depends on a windowing toolkit.

pub mod adapters;
pub mod audio;
mod coordinator;
mod core;
pub mod dictation;
pub mod engine;
pub mod events;
pub mod host;
pub mod memory;
pub mod models;
pub mod output;
pub mod profiles;
pub mod prompts;
pub mod settings;
pub mod shortcuts;
pub mod store;
pub mod target;
pub mod text;
pub mod training;
pub mod transcription;
pub mod update;

pub use crate::core::{Core, CoreConfig};
pub use coordinator::{DictationInput, InputSource};
pub use events::{CoreEvent, DictationState, Notice, NoticeCode, NoticeLevel};
pub use host::{Host, Paths};
pub use output::{InlineMainThread, MainThread};
pub use profiles::{
    Capitals, CommandAction, DigitKinds, NumberStyle, OwnCommand, Profile, ProfileStore,
    PunctuationMode, Replacement,
};
pub use prompts::{PromptLibrary, PromptText};
pub use settings::{
    Activation, AnchorSettings, ButtonAction, ChunkingSettings, ClearAfterSend, NotepadFont,
    NotepadSettings, OverlaySize, PasteMethod, PlaybackSettings, RecordingStoreSettings, Settings,
    SettingsStore, StreamingOutput,
};
