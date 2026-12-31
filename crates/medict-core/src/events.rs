//! Events the core sends to the interface.

/// Stage of one dictation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationState {
    Idle,
    Recording,
    Transcribing,
    Pasting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// Nothing came out, or the app can't do its job.
    Error,
    /// The user got a result, but not the one they set up.
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoticeCode {
    NoModelSelected,
    ModelLoadFailed,
    MicrophoneUnavailable,
    MicrophoneSilent,
    TranscriptionFailed,
    PasteFailed,
    DownloadFailed,
    /// A model in the format of Hugging Face could not be converted. Detail: its folder and the error.
    ConversionFailed,
    DeviceDisconnected,
    UndoUnavailable,
    FocusChangedDuringProgressive,
    InvalidConfig,
    /// The global shortcut could not be registered (detail: shortcut and error).
    ShortcutUnavailable,
    /// A progressive dictation's final text did not extend what was already
    /// pasted: only part of it was pasted, the whole text is on the clipboard.
    ProgressiveIncomplete,
    /// A dictation could not be saved to the dictation store (it was still
    /// pasted). Detail: the error.
    StoreWriteFailed,
    /// The notepad's text could not be sent to the target window; it stays
    /// in the notepad and is on the clipboard. Detail: the error.
    NotepadSendFailed,
    /// Play found no dictation audio under the cursor.
    NoAudioForText,
    /// The anchored field is gone (window closed): the anchor was released
    /// and the text left on the clipboard.
    AnchorLost,
    /// Writing into the anchored field failed; the text is on the clipboard.
    /// Detail: the error.
    AnchorInsertFailed,
    /// The field to anchor belongs to an app running as administrator,
    /// which Windows does not let medict reach.
    AnchorElevated,
    /// The focused field can't be anchored (medict's own window, or it
    /// needs the focus hop and that is turned off).
    AnchorUnavailable,
    /// The model was loaded without its adapter, which can't be used with it.
    /// Detail: why.
    AdapterNotApplied,
    /// Training the model failed. Detail: the error.
    TrainingFailed,
}

impl NoticeCode {
    pub fn level(&self) -> NoticeLevel {
        match self {
            NoticeCode::MicrophoneSilent
            | NoticeCode::UndoUnavailable
            | NoticeCode::FocusChangedDuringProgressive
            | NoticeCode::ShortcutUnavailable
            | NoticeCode::ProgressiveIncomplete
            | NoticeCode::StoreWriteFailed
            | NoticeCode::NoAudioForText
            | NoticeCode::AnchorElevated
            | NoticeCode::AnchorUnavailable
            | NoticeCode::AdapterNotApplied => NoticeLevel::Warning,
            NoticeCode::NoModelSelected
            | NoticeCode::ModelLoadFailed
            | NoticeCode::MicrophoneUnavailable
            | NoticeCode::TranscriptionFailed
            | NoticeCode::PasteFailed
            | NoticeCode::DownloadFailed
            | NoticeCode::ConversionFailed
            // A disconnect cancels the dictation: nothing came out.
            | NoticeCode::DeviceDisconnected
            | NoticeCode::InvalidConfig
            | NoticeCode::NotepadSendFailed
            | NoticeCode::AnchorLost
            | NoticeCode::AnchorInsertFailed
            | NoticeCode::TrainingFailed => NoticeLevel::Error,
        }
    }
}

/// A background problem to show the user. Rust sends codes, never text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub code: NoticeCode,
    pub level: NoticeLevel,
    pub detail: Option<String>,
}

impl Notice {
    pub fn new(code: NoticeCode) -> Self {
        Notice {
            level: code.level(),
            code,
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Identifier of a model in the catalog.
pub type ModelId = String;

#[derive(Debug, Clone, PartialEq)]
pub enum CoreEvent {
    State(DictationState),
    Level(f32),
    /// Normalized frequency bands, low to high, from the microphone visualizer.
    Spectrum(Vec<f32>),
    LiveText {
        committed: String,
        tentative: String,
    },
    Pasted {
        text: String,
    },
    Notice(Notice),
    /// The notice with this code no longer applies: its source succeeded
    /// (a model loaded, or a dictation pasted).
    NoticeCleared(NoticeCode),
    DownloadProgress {
        model: ModelId,
        done: u64,
        total: u64,
    },
    ModelsChanged,
    SettingsChanged,
    ProfilesChanged,
    /// Where dictated text goes now (for the pill and the tray).
    DestinationChanged(crate::target::Target),
    /// medict was enabled or disabled (`Core::set_enabled`).
    EnabledChanged(bool),
    /// The daily check found a version the user has not skipped.
    UpdateFound(crate::update::Update),
    /// News of the training run.
    Training(crate::training::TrainingStatus),
}
