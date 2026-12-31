//! The pure half of the settings window: conversions between the core's
//! types and what the pages show, with no Slint types (the Slint side is
//! `settings_ui`). Everything here is unit tested.

use medict_core::models::model::ModelSource;
use medict_core::models::ModelInfo;
use medict_core::{
    Activation, ButtonAction, ChunkingSettings, NumberStyle, OverlaySize, PasteMethod,
    PunctuationMode, Settings, StreamingOutput,
};
use std::collections::VecDeque;
use std::collections::{BTreeMap, HashMap};

/// `Settings` as the pages hold it: scalars and strings only. `from_settings`
/// then `apply_to` is lossless.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsData {
    /// Empty means the system default microphone.
    pub microphone: String,
    pub shortcut: String,
    pub activation: i32,
    /// Empty means no model selected.
    pub model: String,
    pub language: String,
    pub active_profile: String,
    pub autostart: bool,
    pub start_hidden: bool,
    pub dark_mode: bool,
    pub check_updates: bool,
    pub overlay_visible: bool,
    pub overlay_size: i32,
    pub mute_while_recording: bool,
    pub use_device_microphone: bool,
    pub chunking: ChunkingSettings,
    pub streaming_output: i32,
    pub paste_method: i32,
    pub button_map: BTreeMap<String, ButtonAction>,
    pub recording_store: medict_core::RecordingStoreSettings,
    /// Not shown by the window (the notepad edits its own); carried along.
    pub playback: medict_core::PlaybackSettings,
    pub notepad: medict_core::NotepadSettings,
    /// Not shown by the window yet (settings file only); carried along.
    pub anchor: medict_core::AnchorSettings,
}

impl SettingsData {
    pub fn from_settings(s: &Settings) -> SettingsData {
        SettingsData {
            microphone: s.microphone.clone().unwrap_or_default(),
            shortcut: s.shortcut.clone(),
            activation: activation_index(s.activation),
            model: s.model.clone().unwrap_or_default(),
            language: s.language.clone(),
            active_profile: s.active_profile.clone(),
            autostart: s.autostart,
            start_hidden: s.start_hidden,
            dark_mode: s.dark_mode,
            check_updates: s.check_updates,
            overlay_visible: s.overlay_visible,
            overlay_size: overlay_size_index(s.overlay_size),
            mute_while_recording: s.mute_while_recording,
            use_device_microphone: s.use_device_microphone,
            chunking: s.chunking,
            streaming_output: streaming_index(s.streaming_output),
            paste_method: paste_index(s.paste_method),
            button_map: s.button_map.clone(),
            recording_store: s.recording_store.clone(),
            playback: s.playback.clone(),
            notepad: s.notepad.clone(),
            anchor: s.anchor.clone(),
        }
    }

    /// Writes every field into `s`. The window never does this with live
    /// settings (it changes one field at a time, so concurrent changes
    /// survive); it is the inverse that proves nothing is lost.
    #[cfg(test)]
    pub fn apply_to(&self, s: &mut Settings) {
        s.microphone = (!self.microphone.is_empty()).then(|| self.microphone.clone());
        s.shortcut = self.shortcut.clone();
        s.activation = activation_from_index(self.activation);
        s.model = (!self.model.is_empty()).then(|| self.model.clone());
        s.language = self.language.clone();
        s.active_profile = self.active_profile.clone();
        s.autostart = self.autostart;
        s.start_hidden = self.start_hidden;
        s.dark_mode = self.dark_mode;
        s.check_updates = self.check_updates;
        s.overlay_visible = self.overlay_visible;
        s.overlay_size = overlay_size_from_index(self.overlay_size);
        s.mute_while_recording = self.mute_while_recording;
        s.use_device_microphone = self.use_device_microphone;
        s.chunking = self.chunking;
        s.streaming_output = streaming_from_index(self.streaming_output);
        s.paste_method = paste_from_index(self.paste_method);
        s.button_map = self.button_map.clone();
        s.recording_store = self.recording_store.clone();
        s.playback = self.playback.clone();
        s.notepad = self.notepad.clone();
        s.anchor = self.anchor.clone();
    }
}

// Combo box indices. The order is the order of the entries in the .slint pages.

pub fn activation_index(a: Activation) -> i32 {
    match a {
        Activation::Hold => 0,
        Activation::Toggle => 1,
        Activation::HoldOrToggle => 2,
    }
}

pub fn activation_from_index(i: i32) -> Activation {
    match i {
        0 => Activation::Hold,
        1 => Activation::Toggle,
        _ => Activation::HoldOrToggle,
    }
}

pub fn overlay_size_index(s: OverlaySize) -> i32 {
    match s {
        OverlaySize::Small => 0,
        OverlaySize::Medium => 1,
        OverlaySize::Large => 2,
    }
}

pub fn overlay_size_from_index(i: i32) -> OverlaySize {
    match i {
        0 => OverlaySize::Small,
        2 => OverlaySize::Large,
        _ => OverlaySize::Medium,
    }
}

pub fn streaming_index(s: StreamingOutput) -> i32 {
    match s {
        StreamingOutput::PreviewThenPaste => 0,
        StreamingOutput::Progressive => 1,
    }
}

pub fn streaming_from_index(i: i32) -> StreamingOutput {
    if i == 1 {
        StreamingOutput::Progressive
    } else {
        StreamingOutput::PreviewThenPaste
    }
}

pub fn paste_index(p: PasteMethod) -> i32 {
    match p {
        PasteMethod::Clipboard => 0,
        PasteMethod::Reliable => 1,
    }
}

pub fn paste_from_index(i: i32) -> PasteMethod {
    if i == 0 {
        PasteMethod::Clipboard
    } else {
        PasteMethod::Reliable
    }
}

/// Settings languages: Automatic, Español, English.
const LANGUAGES: [&str; 3] = ["auto", "es", "en"];

pub fn language_index(code: &str) -> i32 {
    LANGUAGES
        .iter()
        .position(|l| l.eq_ignore_ascii_case(code))
        .map_or(-1, |i| i as i32)
}

pub fn language_from_index(i: i32) -> Option<&'static str> {
    usize::try_from(i)
        .ok()
        .and_then(|i| LANGUAGES.get(i))
        .copied()
}

pub fn punctuation_index(p: PunctuationMode) -> i32 {
    match p {
        PunctuationMode::Auto => 0,
        PunctuationMode::Dictated => 1,
        PunctuationMode::Hybrid => 2,
    }
}

pub fn punctuation_from_index(i: i32) -> PunctuationMode {
    match i {
        1 => PunctuationMode::Dictated,
        2 => PunctuationMode::Hybrid,
        _ => PunctuationMode::Auto,
    }
}

pub fn numbers_index(n: NumberStyle) -> i32 {
    match n {
        NumberStyle::Digits => 0,
        NumberStyle::Words => 1,
        NumberStyle::Keep => 2,
    }
}

pub fn numbers_from_index(i: i32) -> NumberStyle {
    match i {
        0 => NumberStyle::Digits,
        1 => NumberStyle::Words,
        _ => NumberStyle::Keep,
    }
}

// Microphones: entry 0 is the system default.

pub fn microphone_index(names: &[String], chosen: &str) -> i32 {
    if chosen.is_empty() {
        return 0;
    }
    // A saved microphone that is unplugged still shows (appended last).
    names
        .iter()
        .position(|n| n == chosen)
        .map_or(names.len() as i32 + 1, |i| i as i32 + 1)
}

pub fn microphone_from_index(names: &[String], i: i32) -> Option<String> {
    usize::try_from(i)
        .ok()
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| names.get(i))
        .cloned()
}

// Button map editor.

/// The buttons every dictation microphone profile can name.
const NAMED_BUTTONS: [&str; 12] = [
    "Record",
    "Stop",
    "Play",
    "Rewind",
    "FastForward",
    "EndOfLetter",
    "Insert",
    "F1",
    "F2",
    "F3",
    "F4",
    "Trigger",
];

/// Every named button, then any other key already in the map (`Other(7)`).
pub fn button_names(map: &BTreeMap<String, ButtonAction>) -> Vec<String> {
    let mut names: Vec<String> = NAMED_BUTTONS.iter().map(|s| s.to_string()).collect();
    let extra: Vec<String> = map.keys().filter(|k| !names.contains(k)).cloned().collect();
    names.extend(extra);
    names
}

/// The fixed actions of the drop-down, in the order of the Slint
/// `fixed-action-labels` (which ends with `None`'s label).
const FIXED_ACTIONS: [ButtonAction; 13] = [
    ButtonAction::ToggleRecording,
    ButtonAction::HoldToRecord,
    ButtonAction::StopAndPaste,
    ButtonAction::Cancel,
    ButtonAction::NextMode,
    ButtonAction::ToggleNotepad,
    ButtonAction::PlayDictationAudio,
    ButtonAction::StopPlayback,
    ButtonAction::SeekBack,
    ButtonAction::SeekForward,
    ButtonAction::AnchorToFocused,
    ButtonAction::ReleaseAnchor,
    ButtonAction::ReviewLastDictation,
];

/// The choices of the action drop-down: the fixed actions, one
/// `SetProfile` per profile, then `None` (the last entry).
pub fn action_options(profile_ids: &[String]) -> Vec<ButtonAction> {
    let mut v = FIXED_ACTIONS.to_vec();
    v.extend(profile_ids.iter().cloned().map(ButtonAction::SetProfile));
    v.push(ButtonAction::None);
    v
}

/// The drop-down labels. `fixed` holds the translated labels of the fixed
/// actions and `None`, in that order.
pub fn action_labels(fixed: &[String], prefix: &str, profile_names: &[String]) -> Vec<String> {
    let at = |i: usize| fixed.get(i).cloned().unwrap_or_default();
    let n = FIXED_ACTIONS.len();
    let mut v: Vec<String> = (0..n).map(at).collect();
    v.extend(profile_names.iter().map(|n| format!("{prefix}: {n}")));
    v.push(at(n));
    v
}

/// An action missing from the options (a deleted profile) shows as `None`.
pub fn action_index(action: Option<&ButtonAction>, options: &[ButtonAction]) -> i32 {
    let target = action.unwrap_or(&ButtonAction::None);
    options
        .iter()
        .position(|o| o == target)
        .unwrap_or(options.len().saturating_sub(1)) as i32
}

/// Applies a drop-down choice. An unmapped button and `None` are the same
/// thing, so choosing `None` removes the entry.
pub fn set_button_action(
    map: &mut BTreeMap<String, ButtonAction>,
    button: &str,
    options: &[ButtonAction],
    index: i32,
) {
    let action = usize::try_from(index)
        .ok()
        .and_then(|i| options.get(i))
        .cloned()
        .unwrap_or(ButtonAction::None);
    // Kept as `None`, not removed: a missing button gets its default on load.
    map.insert(button.to_string(), action);
}

/// Move the chosen activation without changing the device firmware or the
/// press/hold behaviour. Explicit None prevents the old default returning.
pub fn move_activation(map: &mut BTreeMap<String, ButtonAction>, old: &str, new: &str) {
    if old == new || new.is_empty() {
        return;
    }
    let action = match map.get(old) {
        Some(a @ (ButtonAction::ToggleRecording | ButtonAction::HoldToRecord)) => a.clone(),
        None if old.is_empty() => ButtonAction::ToggleRecording,
        _ => return,
    };
    if !old.is_empty() {
        map.insert(old.into(), ButtonAction::None);
    }
    map.insert(new.into(), action);
}

// Chunking.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkField {
    Target,
    Min,
    Max,
    Pause,
}

/// Inclusive `(min, max)` the four spin boxes allow, in whole seconds (and
/// milliseconds for the pause), given the current values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkBounds {
    pub target: (i32, i32),
    pub min: (i32, i32),
    pub max: (i32, i32),
    pub pause: (i32, i32),
}

pub fn chunk_bounds(c: &ChunkingSettings) -> ChunkBounds {
    let c = c.clamped();
    let target = c.target_secs.floor() as i32;
    ChunkBounds {
        target: (5, 30),
        min: (2, target),
        max: (c.target_secs.ceil() as i32, 60),
        pause: (50, 1000),
    }
}

/// Sets one value and re-validates the others (target 5-30, min 2..=target,
/// max target..=60, pause 50-1000).
pub fn set_chunk(c: ChunkingSettings, field: ChunkField, value: i32) -> ChunkingSettings {
    let mut c = c;
    match field {
        ChunkField::Target => c.target_secs = value as f32,
        ChunkField::Min => c.min_secs = value as f32,
        ChunkField::Max => c.max_secs = value as f32,
        ChunkField::Pause => c.min_pause_ms = value.max(0) as u32,
    }
    c.clamped()
}

// Profiles.

/// A file-name safe id from a profile name, unique among `existing`.
pub fn profile_id_for(name: &str, existing: &[String]) -> String {
    let mut slug = String::new();
    for c in name.trim().chars() {
        if c.is_alphanumeric() {
            slug.extend(c.to_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    let base = if slug.is_empty() { "profile" } else { slug };
    let mut id = base.to_string();
    let mut n = 2;
    while existing.contains(&id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

/// Up to two initials of a person's name.
pub fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

// Models.

#[derive(Debug, Clone, PartialEq)]
pub struct ModelRowData {
    pub id: String,
    pub name: String,
    pub description: String,
    pub size_mb: i32,
    pub streaming: bool,
    pub languages: String,
    /// Every language code, for the language filter (`languages` is cut short).
    pub language_codes: Vec<String>,
    /// Architecture ("" when unknown).
    pub family: String,
    pub vocabulary: bool,
    pub trainable: bool,
    /// 0..1, higher is faster; 0 when not measured.
    pub speed: f32,
    pub error_percent: Option<f64>,
    pub downloaded: bool,
    pub downloading: bool,
    /// Not a download: a model the user put here is being converted.
    pub converting: bool,
    pub selected: bool,
    pub loaded: bool,
    pub progress: f32,
}

/// `progress` holds the last 0..1 fraction per downloading model.
pub fn model_rows(
    models: &[ModelInfo],
    selected: Option<&str>,
    loaded: Option<&str>,
    progress: &HashMap<String, f32>,
) -> Vec<ModelRowData> {
    models
        .iter()
        .map(|m| ModelRowData {
            id: m.id.clone(),
            name: m.name.clone(),
            description: m.description.clone(),
            size_mb: i32::try_from(m.size_mb).unwrap_or(i32::MAX),
            streaming: m.supports_streaming,
            languages: languages_text(&m.supported_languages),
            language_codes: m.supported_languages.clone(),
            family: m.family.clone(),
            vocabulary: m.supports_vocabulary(),
            trainable: m.supports_lora_training(),
            speed: m.speed_score,
            error_percent: None,
            downloaded: m.is_downloaded,
            downloading: m.is_downloading,
            converting: m.is_downloading && matches!(m.source, ModelSource::Local),
            selected: selected == Some(m.id.as_str()),
            loaded: loaded == Some(m.id.as_str()),
            progress: if m.is_downloading {
                progress.get(&m.id).copied().unwrap_or_else(|| {
                    if m.size_mb > 0 {
                        (m.partial_size as f32 / (m.size_mb as f32 * 1_048_576.0)).clamp(0.0, 1.0)
                    } else {
                        0.0
                    }
                })
            } else {
                0.0
            },
        })
        .collect()
}

/// How the model list is ordered (the sort combo's index).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelSort {
    /// The catalog's editorial order.
    #[default]
    Recommended,
    SmallestFirst,
    LargestFirst,
    FastestFirst,
    MostLanguages,
    Family,
    LowestError,
    Name,
    Custom,
}

impl ModelSort {
    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::SmallestFirst,
            2 => Self::LargestFirst,
            3 => Self::FastestFirst,
            4 => Self::MostLanguages,
            5 => Self::Family,
            6 => Self::LowestError,
            7 => Self::Name,
            8 => Self::Custom,
            _ => Self::Recommended,
        }
    }
}

/// The model list's sort and filters; every filter set must match.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelQuery {
    pub sort: ModelSort,
    pub order: Vec<String>,
    /// A language code the model must hear ("" for any).
    pub language: String,
    /// The language whose errors are shown and compared.
    pub error_language: String,
    /// Every word must be in the name, the description or the type.
    pub search: String,
    pub downloaded: bool,
    pub streaming: bool,
    pub vocabulary: bool,
    pub trainable: bool,
}

impl ModelQuery {
    /// Whether every word searched for is in one of `texts`.
    pub fn finds(&self, texts: &[&str]) -> bool {
        let text = texts.join(" ").to_lowercase();
        let search = self.search.to_lowercase();
        search.split_whitespace().all(|word| text.contains(word))
    }

    /// Whether `r` has what the filters ask for; where it is and what was
    /// searched for don't count.
    pub fn suits(&self, r: &ModelRowData) -> bool {
        (self.language.is_empty() || r.language_codes.contains(&self.language))
            && (!self.streaming || r.streaming)
            && (!self.vocabulary || r.vocabulary)
            && (!self.trainable || r.trainable)
    }

    /// Whether a filter asks something of the model.
    pub fn asks_of_model(&self) -> bool {
        !self.language.is_empty() || self.streaming || self.vocabulary || self.trainable
    }
}

/// The rows `query` keeps, in its order (stable: ties keep catalog order).
pub fn query_models(rows: &[ModelRowData], query: &ModelQuery) -> Vec<ModelRowData> {
    let mut out: Vec<ModelRowData> = rows
        .iter()
        .filter(|r| {
            query.suits(r)
                && (!query.downloaded || r.downloaded || r.downloading)
                && query.finds(&[&r.name, &r.description, &r.family])
        })
        .cloned()
        .collect();
    for row in &mut out {
        row.error_percent =
            medict_core::models::catalog::fleurs_error(&row.id, &query.error_language);
    }
    match query.sort {
        ModelSort::LowestError => out.sort_by(|a, b| {
            a.error_percent
                .unwrap_or(f64::INFINITY)
                .total_cmp(&b.error_percent.unwrap_or(f64::INFINITY))
        }),
        ModelSort::Name => out.sort_by_cached_key(|r| r.name.to_lowercase()),
        ModelSort::Custom => out.sort_by_key(|r| {
            query
                .order
                .iter()
                .position(|id| id == &r.id)
                .unwrap_or(usize::MAX)
        }),
        ModelSort::Recommended => {}
        ModelSort::SmallestFirst => out.sort_by_key(|r| r.size_mb),
        ModelSort::LargestFirst => out.sort_by_key(|r| std::cmp::Reverse(r.size_mb)),
        // Unmeasured models (speed 0) go last.
        ModelSort::FastestFirst => out.sort_by(|a, b| b.speed.total_cmp(&a.speed)),
        ModelSort::MostLanguages => {
            out.sort_by_key(|r| std::cmp::Reverse(r.language_codes.len()));
        }
        ModelSort::Family => out.sort_by(|a, b| a.family.cmp(&b.family)),
    }
    // Stable partition keeps the chosen ordering inside each group.
    out.sort_by_key(|r| !r.downloaded);
    out
}

/// The distinct languages of `rows`, sorted, for the filter.
pub fn model_languages(rows: &[ModelRowData]) -> Vec<String> {
    let mut languages: Vec<String> = rows
        .iter()
        .flat_map(|r| r.language_codes.iter().cloned())
        .collect();
    languages.sort();
    languages.dedup();
    languages
}

/// The speed of the downloads, second by second.
#[derive(Debug, Default)]
pub struct SpeedMeter {
    seen: HashMap<String, u64>,
    /// Bytes per second, oldest first.
    speeds: VecDeque<f64>,
}

impl SpeedMeter {
    /// How many readings it keeps.
    const KEPT: usize = 60;

    /// Notes what each download has so far, `seconds` after the last time.
    /// What was there when a download is first seen doesn't count: it may
    /// have been resumed.
    pub fn read(&mut self, done: HashMap<String, u64>, seconds: f64) {
        let new: u64 = done
            .iter()
            .filter_map(|(id, now)| Some(now.saturating_sub(*self.seen.get(id)?)))
            .sum();
        self.seen = done;
        self.speeds.push_back(new as f64 / seconds.max(0.1));
        if self.speeds.len() > Self::KEPT {
            self.speeds.pop_front();
        }
    }

    /// Bytes per second over the last few readings.
    pub fn speed(&self) -> f64 {
        let last = self.speeds.iter().rev().take(5);
        last.clone().sum::<f64>() / last.len().max(1) as f64
    }

    /// Seconds for `left` bytes at this speed; `None` when nothing arrives.
    pub fn seconds_left(&self, left: u64) -> Option<i32> {
        let speed = self.speed();
        (speed >= 1.0).then(|| (left as f64 / speed).min(f64::from(i32::MAX)).ceil() as i32)
    }

    /// The readings as an SVG path, the newest at the right edge and the
    /// fastest at the top, and the area under them.
    pub fn paths(&self, width: f64, height: f64) -> (String, String) {
        if self.speeds.len() < 2 {
            return Default::default();
        }
        let top = self.speeds.iter().copied().fold(1.0, f64::max);
        let step = width / (Self::KEPT - 1) as f64;
        let start = width - step * (self.speeds.len() - 1) as f64;
        let points: Vec<String> = self
            .speeds
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let y = height - 1.0 - (height - 2.0) * v / top;
                format!("{:.1} {y:.1}", start + step * i as f64)
            })
            .collect();
        let line = format!("M{}", points.join("L"));
        let area = format!("{line}L{width:.1} {height:.1}L{start:.1} {height:.1}Z");
        (line, area)
    }
}

/// "cohere_v2" as people read it: "Cohere v2".
pub fn family_name(family: &str) -> String {
    let mut letters = family.chars();
    let first = letters.next().map(|c| c.to_uppercase().to_string());
    first.unwrap_or_default() + &letters.as_str().replace('_', " ")
}

/// "es, en, fr" (first six, then "+N").
pub fn languages_text(codes: &[String]) -> String {
    const SHOWN: usize = 6;
    if codes.len() <= SHOWN {
        codes.join(", ")
    } else {
        format!("{} +{}", codes[..SHOWN].join(", "), codes.len() - SHOWN)
    }
}

pub fn download_fraction(done: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0) as f32
    }
}

// Diagnostics.

/// Hex bytes of a raw report; a byte is `changed` when it differs from the
/// previous report of the same length (the first report marks nothing).
pub fn diagnostic_bytes(previous: Option<&[u8]>, bytes: &[u8]) -> Vec<(String, bool)> {
    bytes
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let changed = previous
                .filter(|p| p.len() == bytes.len())
                .is_some_and(|p| p[i] != *b);
            (format!("{b:02x}"), changed)
        })
        .collect()
}

/// Raw reports waiting for the UI: keeps the newest `cap` lines so a chatty
/// device cannot grow it, and hands them over as one batch.
#[derive(Debug)]
pub struct Coalescer<T> {
    lines: std::collections::VecDeque<T>,
    cap: usize,
}

impl<T> Coalescer<T> {
    pub fn new(cap: usize) -> Self {
        Coalescer {
            lines: std::collections::VecDeque::new(),
            cap,
        }
    }

    pub fn push(&mut self, line: T) {
        if self.lines.len() == self.cap {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    /// Everything waiting, oldest first; the buffer is empty afterwards.
    pub fn drain(&mut self) -> Vec<T> {
        self.lines.drain(..).collect()
    }
}

/// The drawing of a dictation microphone (`DeviceRow.art`), "" for the generic
/// one. The wired SpeechMikes share one product id, so only the name the device
/// reports tells a Premium apart.
pub fn device_art(vendor_id: u16, product_id: u16, name: &str) -> &'static str {
    match (vendor_id, product_id) {
        (0x0911, 0x0c1d) => "speechmike-premium",
        (0x0911, 0x0c1c) if name.to_lowercase().contains("premium") => "speechmike-premium",
        (0x0911, 0x0c1c) => "speechmike",
        (0x0554, _) => "powermic",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medict_devices::DictationButton;

    #[test]
    fn each_microphone_gets_its_own_drawing() {
        assert_eq!(device_art(0x0911, 0x0c1c, "SpeechMike III"), "speechmike");
        let premium = "speechmike-premium";
        assert_eq!(device_art(0x0911, 0x0c1c, "SpeechMike Premium"), premium);
        assert_eq!(device_art(0x0911, 0x0c1d, "SpeechMike"), premium);
        assert_eq!(device_art(0x0554, 0x1001, "PowerMicII-NS"), "powermic");
        assert_eq!(device_art(0x0554, 0x0064, "PowerMic 4"), "powermic");
        assert_eq!(device_art(0x0911, 0x0c1e, "SpeechOne"), "");
        assert_eq!(device_art(0x1234, 0x0c1c, "Other Premium"), "");
    }

    fn all_changed() -> Settings {
        let mut map = BTreeMap::new();
        map.insert("Record".to_string(), ButtonAction::HoldToRecord);
        map.insert(
            "Play".to_string(),
            ButtonAction::SetProfile("cardio".into()),
        );
        map.insert("F2".to_string(), ButtonAction::Cancel);
        Settings {
            microphone: Some("Mic (SpeechMike)".into()),
            shortcut: "ctrl+shift+f9".into(),
            activation: Activation::Hold,
            model: Some("some/model".into()),
            // Saved by the speech engine section on its own.
            compute_device: "auto".into(),
            model_order: Vec::new(),
            language: "es".into(),
            active_profile: "cardio".into(),
            autostart: true,
            start_hidden: true,
            dark_mode: true,
            check_updates: false,
            skipped_update: None,
            // Not on the settings window: dragging the microphone saves it.
            overlay_position: None,
            overlay_visible: false,
            overlay_size: OverlaySize::Large,
            mute_while_recording: true,
            chunking: ChunkingSettings {
                target_secs: 12.0,
                min_secs: 3.0,
                max_secs: 50.0,
                min_pause_ms: 250,
            },
            streaming_output: StreamingOutput::Progressive,
            use_device_microphone: true,
            button_map: map,
            paste_method: PasteMethod::Clipboard,
            recording_store: medict_core::RecordingStoreSettings {
                enabled: true,
                retention_days: 7,
                encrypt: false,
                review_after_minutes: 5,
            },
            playback: medict_core::PlaybackSettings { seek_ms: 5000 },
            notepad: medict_core::NotepadSettings {
                shortcut: Some("ctrl+alt+n".into()),
                always_on_top: false,
                clear_after_send: medict_core::ClearAfterSend::Never,
                mode: Some("Informes".into()),
                spellcheck: false,
                ..Default::default()
            },
            anchor: medict_core::AnchorSettings {
                shortcut: Some("ctrl+alt+a".into()),
                allow_focus_hop: false,
            },
            // Not on the settings window: prompts_ui saves it.
            prompts: Default::default(),
        }
    }

    fn round_trip(s: &Settings) -> Settings {
        let data = SettingsData::from_settings(s);
        // Apply onto something different, so a missed field shows.
        let mut out = all_changed();
        if *s == out {
            out = Settings::default();
        }
        data.apply_to(&mut out);
        out
    }

    #[test]
    fn settings_round_trip() {
        let default = Settings::default();
        assert_eq!(round_trip(&default), default);
        let changed = all_changed();
        assert_ne!(changed, default);
        assert_eq!(round_trip(&changed), changed);
    }

    #[test]
    fn combo_indices_round_trip() {
        for a in [
            Activation::Hold,
            Activation::Toggle,
            Activation::HoldOrToggle,
        ] {
            assert_eq!(activation_from_index(activation_index(a)), a);
        }
        for s in [
            StreamingOutput::PreviewThenPaste,
            StreamingOutput::Progressive,
        ] {
            assert_eq!(streaming_from_index(streaming_index(s)), s);
        }
        for p in [PasteMethod::Clipboard, PasteMethod::Reliable] {
            assert_eq!(paste_from_index(paste_index(p)), p);
        }
        for p in [
            PunctuationMode::Auto,
            PunctuationMode::Dictated,
            PunctuationMode::Hybrid,
        ] {
            assert_eq!(punctuation_from_index(punctuation_index(p)), p);
        }
        for n in [NumberStyle::Digits, NumberStyle::Words, NumberStyle::Keep] {
            assert_eq!(numbers_from_index(numbers_index(n)), n);
        }
        assert_eq!(language_index("auto"), 0);
        assert_eq!(language_index("EN"), 2);
        assert_eq!(language_index("fr"), -1);
        assert_eq!(language_from_index(1), Some("es"));
        assert_eq!(language_from_index(-1), None);
    }

    #[test]
    fn microphone_choice() {
        let names = vec!["A".to_string(), "B".to_string()];
        assert_eq!(microphone_index(&names, ""), 0);
        assert_eq!(microphone_index(&names, "B"), 2);
        // Unplugged: shown after the plugged ones.
        assert_eq!(microphone_index(&names, "Gone"), 3);
        assert_eq!(microphone_from_index(&names, 0), None);
        assert_eq!(microphone_from_index(&names, 2).as_deref(), Some("B"));
        assert_eq!(microphone_from_index(&names, 9), None);
    }

    #[test]
    fn button_names_are_real_buttons_plus_extras() {
        for n in NAMED_BUTTONS {
            assert!(n.parse::<DictationButton>().is_ok(), "{n}");
        }
        let mut map = Settings::default().button_map;
        assert_eq!(button_names(&map).len(), 12);
        map.insert("Other(7)".into(), ButtonAction::Cancel);
        let names = button_names(&map);
        assert_eq!(names.len(), 13);
        assert_eq!(names.last().map(String::as_str), Some("Other(7)"));
    }

    #[test]
    fn moving_activation_preserves_mode_and_unmaps_old_key() {
        let mut map = Settings::default().button_map;
        move_activation(&mut map, "Record", "F2");
        assert_eq!(map["F2"], ButtonAction::ToggleRecording);
        assert_eq!(map["Record"], ButtonAction::None);
        move_activation(&mut map, "Trigger", "F3");
        assert_eq!(map["F3"], ButtonAction::HoldToRecord);
        assert_eq!(map["Trigger"], ButtonAction::None);
        assert_eq!(map["Play"], ButtonAction::PlayDictationAudio);
    }

    #[test]
    fn button_map_editor_conversions() {
        let profiles = vec!["general".to_string(), "cardio".to_string()];
        let options = action_options(&profiles);
        assert_eq!(options.len(), 16);
        assert_eq!(options[13], ButtonAction::SetProfile("general".into()));
        assert_eq!(options[15], ButtonAction::None);

        let fixed: Vec<String> = [
            "tog", "hold", "stop", "cancel", "next", "pad", "play", "halt", "rew", "ff", "anchor",
            "release", "review", "none",
        ]
        .map(String::from)
        .to_vec();
        let labels = action_labels(
            &fixed,
            "Profile",
            &["General".to_string(), "Cardio".to_string()],
        );
        assert_eq!(labels.len(), options.len());
        assert_eq!(labels[14], "Profile: Cardio");
        assert_eq!(labels[15], "none");

        let mut map = Settings::default().button_map;
        // Every default action is in the options and maps back to itself.
        for (button, action) in &map.clone() {
            let i = action_index(Some(action), &options);
            set_button_action(&mut map, button, &options, i);
        }
        assert_eq!(map, Settings::default().button_map);

        // Unmapped shows as None; a stale profile also shows as None.
        assert_eq!(action_index(None, &options), 15);
        let stale = ButtonAction::SetProfile("deleted".into());
        assert_eq!(action_index(Some(&stale), &options), 15);

        set_button_action(&mut map, "Play", &options, 14);
        assert_eq!(map["Play"], ButtonAction::SetProfile("cardio".into()));
        set_button_action(&mut map, "Play", &options, 15);
        assert_eq!(map["Play"], ButtonAction::None);
        set_button_action(&mut map, "Record", &options, 3);
        assert_eq!(map["Record"], ButtonAction::Cancel);
        // An index out of range clears.
        set_button_action(&mut map, "Record", &options, 99);
        assert_eq!(map["Record"], ButtonAction::None);
    }

    #[test]
    fn chunking_ranges_are_enforced() {
        let d = ChunkingSettings::default();
        assert_eq!(
            chunk_bounds(&d),
            ChunkBounds {
                target: (5, 30),
                min: (2, 30),
                max: (30, 60),
                pause: (50, 1000)
            }
        );
        // Target out of range is clamped, and drags min and max with it.
        let c = set_chunk(d, ChunkField::Target, 100);
        assert_eq!(c.target_secs, 30.0);
        let c = set_chunk(d, ChunkField::Target, 1);
        assert_eq!(c.target_secs, 5.0);
        let c = set_chunk(d, ChunkField::Target, 8);
        assert_eq!((c.target_secs, c.min_secs, c.max_secs), (8.0, 5.0, 40.0));
        let c = set_chunk(c, ChunkField::Target, 5);
        assert_eq!(c.min_secs, 5.0);
        // Min cannot pass the target; max cannot go below it or over 60.
        let c = set_chunk(
            ChunkingSettings {
                target_secs: 10.0,
                ..d
            },
            ChunkField::Min,
            25,
        );
        assert_eq!(c.min_secs, 10.0);
        let c = set_chunk(
            ChunkingSettings {
                target_secs: 10.0,
                ..d
            },
            ChunkField::Min,
            0,
        );
        assert_eq!(c.min_secs, 2.0);
        let c = set_chunk(
            ChunkingSettings {
                target_secs: 10.0,
                ..d
            },
            ChunkField::Max,
            5,
        );
        assert_eq!(c.max_secs, 10.0);
        let c = set_chunk(d, ChunkField::Max, 90);
        assert_eq!(c.max_secs, 60.0);
        // Pause 50..=1000.
        assert_eq!(set_chunk(d, ChunkField::Pause, 10).min_pause_ms, 50);
        assert_eq!(set_chunk(d, ChunkField::Pause, 5000).min_pause_ms, 1000);
        assert_eq!(set_chunk(d, ChunkField::Pause, 300).min_pause_ms, 300);
        // The bounds follow the target.
        let b = chunk_bounds(&ChunkingSettings {
            target_secs: 12.0,
            ..d
        });
        assert_eq!((b.min, b.max), ((2, 12), (12, 60)));
    }

    #[test]
    fn profile_ids_are_safe_and_unique() {
        let none: Vec<String> = vec![];
        assert_eq!(profile_id_for("Cardiología", &none), "cardiología");
        assert_eq!(profile_id_for("  Mi  perfil / 2 ", &none), "mi-perfil-2");
        assert_eq!(profile_id_for("../..", &none), "profile");
        assert_eq!(profile_id_for("", &none), "profile");
        let existing = vec!["general".to_string(), "general-2".to_string()];
        assert_eq!(profile_id_for("General", &existing), "general-3");
        for name in ["a.b", "c:d", "e\\f"] {
            let id = profile_id_for(name, &none);
            assert!(!id.contains(['/', '\\', '.', ':']));
        }
    }

    #[test]
    fn initials_of_a_name() {
        assert_eq!(initials("Ana Ruiz Soto"), "AR");
        assert_eq!(initials(" (élodie) "), "É");
        assert_eq!(initials(""), "");
    }

    #[test]
    fn coalescer_caps_and_drains_one_batch() {
        let mut c = Coalescer::new(50);
        for i in 0..1000 {
            c.push(i);
        }
        let batch = c.drain();
        assert_eq!(batch.len(), 50);
        assert_eq!((batch[0], batch[49]), (950, 999));
        assert!(c.drain().is_empty());
        c.push(1);
        assert_eq!(c.drain(), vec![1]);
    }

    #[test]
    fn diagnostic_marks_changed_bytes() {
        let first = diagnostic_bytes(None, &[1, 0x20, 0xff]);
        assert_eq!(
            first,
            vec![
                ("01".to_string(), false),
                ("20".to_string(), false),
                ("ff".to_string(), false)
            ]
        );
        let second = diagnostic_bytes(Some(&[1, 0x20, 0xff]), &[1, 0x21, 0xff]);
        assert_eq!(
            second.iter().map(|(_, c)| *c).collect::<Vec<_>>(),
            [false, true, false]
        );
        // A report of another length has nothing to compare with.
        assert!(diagnostic_bytes(Some(&[1]), &[1, 2])
            .iter()
            .all(|(_, c)| !c));
    }

    #[test]
    fn model_rows_mark_selected_loaded_and_progress() {
        let mut m = ModelInfo {
            id: "a".into(),
            name: "A".into(),
            description: "d".into(),
            filename: "f".into(),
            source: medict_core::models::model::ModelSource::Url {
                url: String::new(),
                sha256: None,
            },
            size_mb: 100,
            is_downloaded: false,
            is_downloading: true,
            partial_size: 52_428_800,
            accuracy_score: 0.0,
            speed_score: 0.0,
            supports_translation: false,
            is_recommended: false,
            supported_languages: vec!["es".into(), "en".into()],
            supports_language_selection: true,
            is_custom: false,
            supports_streaming: true,
            supports_language_detection: false,
            family: "whisper".into(),
        };
        let mut progress = HashMap::new();
        // Without a live event the partial size gives the fraction.
        let rows = model_rows(std::slice::from_ref(&m), Some("a"), None, &progress);
        assert!(rows[0].selected && !rows[0].loaded && rows[0].streaming);
        assert!((rows[0].progress - 0.5).abs() < 1e-6);
        assert_eq!(rows[0].languages, "es, en");
        progress.insert("a".to_string(), 0.75);
        let rows = model_rows(std::slice::from_ref(&m), None, Some("a"), &progress);
        assert!(rows[0].loaded && !rows[0].selected);
        assert_eq!(rows[0].progress, 0.75);
        m.is_downloading = false;
        m.is_downloaded = true;
        assert_eq!(model_rows(&[m], None, None, &progress)[0].progress, 0.0);
        assert_eq!(download_fraction(1, 4), 0.25);
        assert_eq!(download_fraction(1, 0), 0.0);
        assert_eq!(download_fraction(9, 4), 1.0);
        let many: Vec<String> = (0..9).map(|i| i.to_string()).collect();
        assert_eq!(languages_text(&many), "0, 1, 2, 3, 4, 5 +3");
    }
    #[test]
    fn model_query_filters_together_and_sorts() {
        let row = |id: &str, size_mb: i32, speed: f32, langs: &[&str], family: &str| ModelRowData {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            size_mb,
            streaming: family == "parakeet",
            languages: String::new(),
            language_codes: langs.iter().map(|l| l.to_string()).collect(),
            family: family.into(),
            vocabulary: family != "moonshine",
            trainable: family == "whisper",
            speed,
            error_percent: None,
            downloaded: id == "b",
            downloading: false,
            converting: false,
            selected: false,
            loaded: false,
            progress: 0.0,
        };
        let rows = vec![
            row("a", 300, 0.0, &["en"], "whisper"),
            row("b", 100, 0.9, &["en", "es"], "parakeet"),
            row("c", 200, 0.5, &["es", "de", "en"], "moonshine"),
        ];
        let ids = |q: &ModelQuery| -> Vec<String> {
            query_models(&rows, q).into_iter().map(|r| r.id).collect()
        };
        let mut q = ModelQuery::default();
        assert_eq!(ids(&q), ["b", "a", "c"]);
        q.sort = ModelSort::Custom;
        q.order = vec!["c".into(), "b".into(), "a".into()];
        assert_eq!(ids(&q), ["b", "c", "a"]);
        q.sort = ModelSort::Name;
        assert_eq!(ids(&q), ["b", "a", "c"]);
        q.sort = ModelSort::from_index(1);
        assert_eq!(ids(&q), ["b", "c", "a"]);
        q.sort = ModelSort::LargestFirst;
        assert_eq!(ids(&q), ["b", "a", "c"]);
        q.sort = ModelSort::FastestFirst;
        assert_eq!(ids(&q), ["b", "c", "a"]);
        q.sort = ModelSort::MostLanguages;
        assert_eq!(ids(&q), ["b", "c", "a"]);
        q.sort = ModelSort::Family;
        assert_eq!(ids(&q), ["b", "c", "a"]);
        let measured = "handy-computer/cohere-transcribe-2.0-gguf/cohere-transcribe-2.0-Q8_0.gguf";
        let candidates = [
            row("unknown", 200, 0.0, &["es"], "custom"),
            row(measured, 300, 0.0, &["es", "en"], "cohere"),
        ];
        q.sort = ModelSort::LowestError;
        q.error_language = "en".into();
        let ranked = query_models(&candidates, &q);
        assert_eq!(ranked[0].error_percent, Some(3.27));
        assert_eq!(ranked[1].error_percent, None);
        q.language = "es".into();
        q.error_language = "es".into();
        assert_eq!(query_models(&candidates, &q)[0].error_percent, Some(2.92));
        q.vocabulary = true;
        assert_eq!(ids(&q), ["b"]);
        q.downloaded = true;
        q.streaming = true;
        assert_eq!(ids(&q), ["b"]);
        q.trainable = true;
        assert!(ids(&q).is_empty());
        let q = ModelQuery {
            search: "WHISP".into(),
            ..Default::default()
        };
        assert_eq!(ids(&q), ["a"]);
        let q = ModelQuery {
            search: "a whisper parakeet".into(),
            ..Default::default()
        };
        assert!(ids(&q).is_empty());
        assert_eq!(model_languages(&rows), ["de", "en", "es"]);
    }

    #[test]
    fn download_speed() {
        let mut meter = SpeedMeter::default();
        let mut read = |a: u64, b: Option<u64>| {
            let b = b.map(|b| ("b".to_string(), b));
            meter.read([("a".to_string(), a)].into_iter().chain(b).collect(), 1.0);
        };
        // Resumed downloads: what was already there isn't speed.
        read(1000, None);
        read(1100, Some(5000));
        read(1200, Some(5100));
        assert_eq!(meter.speeds, [0.0, 100.0, 200.0]);
        assert_eq!(meter.speed(), 100.0);
        assert_eq!(meter.seconds_left(250), Some(3));
        let (line, area) = meter.paths(59.0, 12.0);
        assert_eq!(line, "M57.0 11.0L58.0 6.0L59.0 1.0");
        assert_eq!(area, format!("{line}L59.0 12.0L57.0 12.0Z"));
        assert_eq!(SpeedMeter::default().seconds_left(1), None);
    }
}
