//! One dictation, start to paste. Replaces Handy's `actions.rs` (transcribe
//! action) for the MVP: no history, no LLM post-processing, no sounds, no
//! tray or overlay calls; the interface follows [`CoreEvent`]s instead.
//!
//! The coordinator decides when to start and stop; this module runs the
//! effects through a [`Pipeline`] (record → transcribe → paste) and turns the
//! raw text into what gets pasted with the active profile:
//!
//! * [`StreamingOutput::PreviewThenPaste`]: `LiveText` only feeds the
//!   interface; on stop the final raw text goes through [`text::process`] and
//!   is pasted once.
//! * [`StreamingOutput::Progressive`]: each new piece of committed live text
//!   goes through a [`StreamProcessor`] and is pasted as soon as it is final,
//!   in order, by one paste thread per dictation. If the focused window
//!   changes, pasting stops: the rest goes to the clipboard only and a
//!   `FocusChangedDuringProgressive` notice is raised.

use crate::coordinator::{Coordinator, DictationInput, Effects, InputSource, Mode};
use crate::events::{CoreEvent, DictationState, Notice, NoticeCode};
use crate::host::Host;
use crate::profiles::{Profile, ProfileStore};
use crate::settings::{Activation, Settings, SettingsStore, StreamingOutput};
use crate::text::{self, StreamProcessor};
use log::{debug, error, info, warn};
use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::{self, JoinHandle};

/// Why a pipeline step produced no text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationError {
    /// No model is selected: raises `NoModelSelected`.
    NoModel,
    /// The failure already raised its own notice (e.g. `ModelLoadFailed`).
    Reported,
    /// Recording could not start; this notice says why.
    StartFailed(Notice),
    /// The user cancelled: no notice.
    Cancelled,
    /// Transcription failed: raises `TranscriptionFailed` with this detail.
    Failed(String),
}

impl fmt::Display for DictationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DictationError::NoModel => write!(f, "no model is selected"),
            DictationError::Reported => write!(f, "the failure was already reported"),
            DictationError::StartFailed(n) => write!(f, "recording could not start: {n:?}"),
            DictationError::Cancelled => write!(f, "cancelled"),
            DictationError::Failed(e) => write!(f, "transcription failed: {e}"),
        }
    }
}

impl std::error::Error for DictationError {}

/// What a dictation drives: recording, transcription and output. The real
/// one wraps the audio, transcription and output modules; tests use a fake.
/// Every method is called off the main thread.
pub trait Pipeline: Send + Sync + 'static {
    /// Starts recording (and the live decode, if any).
    fn start(&self) -> Result<(), DictationError>;
    /// Stops recording and returns the raw transcript (may be empty).
    fn stop(&self) -> Result<String, DictationError>;
    /// Abandons the recording or transcription in progress.
    fn cancel(&self);
    /// Pastes into the focused window. On failure the text is left on the
    /// clipboard.
    fn paste(&self, text: &str) -> anyhow::Result<()>;
    /// Undo only a verified dictation in the selected Medict notepad.
    fn undo_notepad_dictation(&self) -> bool {
        false
    }
    /// Last non-space character before insertion (including line breaks),
    /// and whether there is already horizontal space after it.
    fn preceding_character(&self) -> Option<(char, bool)> {
        None
    }
    /// Puts text on the clipboard without pasting.
    fn copy_to_clipboard(&self, text: &str) -> anyhow::Result<()>;
    /// The focused window (`None` where unknown, e.g. Linux).
    fn active_window_id(&self) -> Option<u64>;
    /// The last recording's microphone sent only digital silence.
    fn input_silent(&self) -> bool;
    /// The last dictation produced `raw` (model text) and `inserted` (after
    /// the pipeline, with `profile`): keep it in the dictation store if that
    /// is enabled. Must not block. The default keeps nothing.
    fn record(&self, _raw: &str, _inserted: &str, _profile: &Profile) {}
    /// A profile to use instead of the active one (the notepad's own, while
    /// it is the destination). The default: none.
    fn profile_id(&self) -> Option<String> {
        None
    }
}

/// The profile the text pipeline uses: `Settings.active_profile`; if it is
/// missing, the first profile; with none, the built-in "General" profile.
pub fn active_profile(settings: &Settings, profiles: &ProfileStore) -> Profile {
    profiles
        .get(&settings.active_profile)
        .or_else(|| profiles.list().into_iter().next())
        .unwrap_or_else(Profile::general)
}

/// Notices about a dictation. One of them ends when a later dictation
/// pastes (spec: "a notice ends when its source next succeeds").
fn is_dictation_notice(code: NoticeCode) -> bool {
    matches!(
        code,
        NoticeCode::MicrophoneUnavailable
            | NoticeCode::MicrophoneSilent
            | NoticeCode::TranscriptionFailed
            | NoticeCode::PasteFailed
            | NoticeCode::DeviceDisconnected
            | NoticeCode::UndoUnavailable
            | NoticeCode::FocusChangedDuringProgressive
            | NoticeCode::ProgressiveIncomplete
            | NoticeCode::AnchorLost
            | NoticeCode::AnchorInsertFailed
    )
}

/// The notice for a failed paste: the anchor's own code when writing into
/// an anchored field failed, `PasteFailed` otherwise.
fn paste_notice(e: &anyhow::Error) -> Notice {
    match e.downcast_ref::<crate::target::AnchorFailure>() {
        Some(f) => Notice::new(f.code).with_detail(f.detail.clone()),
        None => Notice::new(NoticeCode::PasteFailed).with_detail(format!("{e:#}")),
    }
}

fn mode_for(source: &InputSource, activation: Activation) -> Mode {
    match source {
        InputSource::Keyboard => match activation {
            Activation::Hold => Mode::PushToTalk,
            Activation::Toggle => Mode::Toggle,
            Activation::HoldOrToggle => Mode::HoldOrToggle,
        },
        // Device buttons mapped to "hold to record" (and any other press /
        // release pair) record while held.
        _ => Mode::PushToTalk,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs dictations: owns the coordinator thread and executes its effects.
pub struct Dictation {
    inner: Arc<Inner>,
    /// The coordinator thread, joined by `shutdown`.
    thread: Mutex<Option<JoinHandle<()>>>,
    shut_down: AtomicBool,
    /// Off: no input starts a dictation.
    enabled: AtomicBool,
}

struct Inner {
    this: Weak<Inner>,
    host: Host,
    settings: SettingsStore,
    profiles: ProfileStore,
    pipeline: Arc<dyn Pipeline>,
    coordinator: OnceLock<Coordinator>,
    /// Bumped by every start and every cancel: work carrying an older value
    /// belongs to a cancelled dictation and must not paste.
    generation: Arc<AtomicU64>,
    /// A recording is running (for the coordinator's cancel bookkeeping).
    recording: AtomicBool,
    /// The progressive output of the dictation in progress, if any.
    live: Mutex<Option<Arc<Progressive>>>,
    /// Dictation notices raised and not yet cleared.
    raised: Mutex<HashSet<NoticeCode>>,
}

impl Dictation {
    /// Starts the coordinator thread and follows `host`'s live text (for
    /// progressive output).
    pub fn new(
        host: Host,
        settings: SettingsStore,
        profiles: ProfileStore,
        pipeline: Arc<dyn Pipeline>,
    ) -> Dictation {
        let inner = Arc::new_cyclic(|this| Inner {
            this: this.clone(),
            host: host.clone(),
            settings,
            profiles,
            pipeline,
            coordinator: OnceLock::new(),
            generation: Arc::new(AtomicU64::new(0)),
            recording: AtomicBool::new(false),
            live: Mutex::new(None),
            raised: Mutex::new(HashSet::new()),
        });
        let effects: Arc<dyn Effects> = inner.clone();
        let (coordinator, thread) = Coordinator::spawn(effects);
        let _ = inner.coordinator.set(coordinator);

        let weak = Arc::downgrade(&inner);
        host.set_tap(Some(Arc::new(move |event: &CoreEvent| {
            if let CoreEvent::LiveText { committed, .. } = event {
                if let Some(inner) = weak.upgrade() {
                    inner.live_text(committed);
                }
            }
        })));
        Dictation {
            inner,
            thread: Mutex::new(thread),
            shut_down: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
        }
    }

    /// Whether inputs may start a dictation.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Accepts or ignores the inputs that start a dictation. Turning it off
    /// cancels the one in progress. Returns whether it changed.
    pub fn set_enabled(&self, on: bool) -> bool {
        if self.enabled.swap(on, Ordering::AcqRel) == on {
            return false;
        }
        if !on {
            self.input(DictationInput::Cancel(InputSource::Tray));
        }
        true
    }

    /// One input from any source. Never blocks: the pipeline work runs on
    /// other threads.
    pub fn input(&self, input: DictationInput) {
        let inner = &self.inner;
        let Some(coordinator) = inner.coordinator.get() else {
            return;
        };
        match input {
            DictationInput::Press(_) | DictationInput::Toggle(_) if !self.enabled() => {
                info!("medict is disabled: {input:?} ignored");
            }
            DictationInput::Press(source) => {
                let mode = mode_for(&source, inner.settings.get().activation);
                coordinator.input(source, true, mode);
            }
            DictationInput::Release(source) => {
                let mode = mode_for(&source, inner.settings.get().activation);
                coordinator.input(source, false, mode);
            }
            DictationInput::Toggle(source) => coordinator.input(source, true, Mode::Toggle),
            DictationInput::Cancel(source) => {
                debug!("Cancel from {source:?}");
                // Synchronous: from here on nothing of this dictation pastes.
                let was_recording = inner.recording.swap(false, Ordering::AcqRel);
                inner.generation.fetch_add(1, Ordering::AcqRel);
                if let Some(live) = lock(&inner.live).take() {
                    live.abort();
                }
                // Stopping the recorder and the engine can take a while (mic
                // teardown), so the coordinator thread does it: off the
                // caller's thread, in order with every start, and only when
                // something is running. A stale cancel can never stop a
                // newer recording.
                coordinator.notify_cancel(was_recording);
            }
            DictationInput::Anchor(_) | DictationInput::ReleaseAnchor(_) => {
                debug!("Anchor inputs go to the core, not the dictation");
            }
        }
    }

    /// Raises a notice from outside the dictation flow (e.g. the app's
    /// `DeviceDisconnected`), so a later successful dictation clears it.
    pub fn notice(&self, notice: Notice) {
        self.inner.raise(notice);
    }

    /// Cancels anything in progress. Dropping the `Dictation` then stops the
    /// coordinator thread.
    ///
    /// Waits (up to 5 s) for the coordinator thread to finish, so no cancel
    /// is still running against the pipeline when this returns.
    pub fn shutdown(&self) {
        if self.shut_down.swap(true, Ordering::AcqRel) {
            return;
        }
        self.input(DictationInput::Cancel(InputSource::Cli));
        if let Some(coordinator) = self.inner.coordinator.get() {
            coordinator.shutdown();
        }
        let handle = lock(&self.thread).take();
        if let Some(handle) = handle {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                warn!("The dictation coordinator did not stop within 5 s");
            }
        }
        self.inner.host.set_tap(None);
    }
}

impl Drop for Dictation {
    fn drop(&mut self) {
        if !self.shut_down.swap(true, Ordering::AcqRel) {
            if let Some(coordinator) = self.inner.coordinator.get() {
                coordinator.shutdown();
            }
            self.inner.host.set_tap(None);
        }
    }
}

/// Ends the processing thread's dictation even if it panics, so the
/// coordinator never stays busy (Handy's `FinishGuard`).
struct FinishGuard(Arc<Inner>);

impl Drop for FinishGuard {
    fn drop(&mut self) {
        let inner = &self.0;
        inner.emit_state(DictationState::Idle);
        // The pipeline just freed its large buffers (captured PCM, engine
        // scratch); hand the pages back to the OS (#1792).
        crate::memory::trim_freed_memory();
        if let Some(c) = inner.coordinator() {
            c.notify_processing_finished();
        }
    }
}

impl Inner {
    fn coordinator(&self) -> Option<&Coordinator> {
        self.coordinator.get()
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }

    fn emit_state(&self, state: DictationState) {
        self.host.emit(CoreEvent::State(state));
    }

    /// Raises a notice, remembering dictation ones so success can clear them.
    fn raise(&self, notice: Notice) {
        if is_dictation_notice(notice.code) {
            lock(&self.raised).insert(notice.code);
        }
        self.host.notice(notice);
    }

    /// A dictation pasted: every dictation notice still showing has ended.
    fn clear_dictation_notices(&self) {
        let cleared: Vec<NoticeCode> = lock(&self.raised).drain().collect();
        for code in cleared {
            self.host.emit(CoreEvent::NoticeCleared(code));
        }
    }

    fn report(&self, error: DictationError) {
        match error {
            DictationError::NoModel => {
                warn!("Not starting a dictation: no model is selected");
                self.host.notice(Notice::new(NoticeCode::NoModelSelected));
            }
            DictationError::Reported | DictationError::Cancelled => {}
            DictationError::StartFailed(notice) => {
                warn!("Recording could not start: {notice:?}");
                self.raise(notice);
            }
            DictationError::Failed(detail) => {
                error!("Transcription failed: {detail}");
                self.raise(Notice::new(NoticeCode::TranscriptionFailed).with_detail(detail));
            }
        }
    }

    /// The pipeline's profile if it names one that exists, else the active one.
    fn active_profile(&self) -> Profile {
        self.pipeline
            .profile_id()
            .and_then(|id| self.profiles.get(&id))
            .unwrap_or_else(|| active_profile(&self.settings.get(), &self.profiles))
    }

    /// Committed live text from the transcription (via the host tap).
    fn live_text(&self, committed: &str) {
        let live = lock(&self.live).clone();
        if let Some(live) = live {
            live.live_text(committed);
        }
    }

    /// Nothing to paste. A microphone that sent only digital silence gets a
    /// notice, so it doesn't look like the model missed the speech (#1899).
    fn nothing_came_out(&self) {
        if self.pipeline.input_silent() {
            warn!("The microphone sent only digital silence; nothing was transcribed");
            self.raise(Notice::new(NoticeCode::MicrophoneSilent));
        } else {
            debug!("The dictation produced no text");
        }
    }

    /// Stop → transcribe → paste, on the processing thread.
    fn process(&self, generation: u64, stopped: std::time::Instant) {
        let result = self.pipeline.stop();
        debug!(
            "Dictation stop to transcript: {} ms",
            stopped.elapsed().as_millis()
        );
        let live = lock(&self.live).take();
        if !self.is_current(generation) {
            debug!("Dictation cancelled while transcribing");
            if let Some(live) = live {
                live.abort();
            }
            return;
        }
        let raw = match result {
            Ok(raw) => raw,
            Err(e) => {
                if let Some(live) = live {
                    live.abort();
                }
                self.report(e);
                return;
            }
        };
        match live {
            Some(live) => self.finish_progressive(&live, &raw, generation),
            None => self.finish_preview(&raw, generation, stopped),
        }
    }

    fn finish_preview(&self, raw: &str, generation: u64, stopped: std::time::Instant) {
        let formatting = std::time::Instant::now();
        let profile = self.active_profile();
        if text::voice_edit::undo(raw, &profile) {
            if self.is_current(generation) {
                if self.pipeline.undo_notepad_dictation() {
                    self.clear_dictation_notices();
                } else {
                    self.raise(Notice::new(NoticeCode::UndoUnavailable));
                }
            }
            return;
        }
        let edited = text::voice_edit::preview(raw, &profile);
        let text = text::process(&edited, &profile);
        debug!(
            "Dictation formatting: {} us",
            formatting.elapsed().as_micros()
        );
        if text.is_empty() {
            self.nothing_came_out();
            return;
        }
        let text = if profile.capitals == crate::profiles::Capitals::Sentence {
            text::cleanup::at_cursor(&text, self.pipeline.preceding_character())
        } else {
            text
        };
        self.emit_state(DictationState::Pasting);
        // A cancel landing between this check and the paste can't stop it:
        // an unavoidable, tiny race window.
        if !self.is_current(generation) {
            return;
        }
        let pasted = self.pipeline.paste(&text);
        debug!(
            "Dictation stop to paste return: {} ms, success={}",
            stopped.elapsed().as_millis(),
            pasted.is_ok()
        );
        // After the paste: the store's work must not delay it.
        self.pipeline.record(raw, &text, &profile);
        match pasted {
            Ok(()) => {
                self.clear_dictation_notices();
                self.host.emit(CoreEvent::Pasted { text });
            }
            Err(e) => {
                error!("Failed to paste the transcription: {e:#}");
                self.raise(paste_notice(&e));
            }
        }
    }

    fn finish_progressive(&self, live: &Progressive, raw: &str, generation: u64) {
        self.emit_state(DictationState::Pasting);
        let report = live.finish(raw);
        if !self.is_current(generation) {
            return;
        }
        // The final text didn't extend what was pasted: the whole processed
        // final text goes to the clipboard (never pasted, so no duplicate).
        // Otherwise what couldn't be pasted does.
        let for_clipboard = match &report.unmatched_final {
            Some(text) => text.as_str(),
            None => report.diverted.trim_start_matches(' '),
        };
        if report.pasted.is_empty() && for_clipboard.is_empty() {
            self.nothing_came_out();
            return;
        }
        // The whole final text, as `finish_preview` would have pasted it.
        if report.unmatched_final.is_none() && report.diverted.is_empty() {
            self.pipeline.record(raw, &report.pasted, &live.profile);
        } else {
            self.pipeline
                .record(raw, &text::process(raw, &live.profile), &live.profile);
        }
        if !for_clipboard.is_empty() {
            if let Err(e) = self.pipeline.copy_to_clipboard(for_clipboard) {
                error!("Could not put the rest of the dictation on the clipboard: {e:#}");
            }
        }
        if report.paste_error.is_none() {
            self.clear_dictation_notices();
        }
        if report.focus_changed {
            self.raise(Notice::new(NoticeCode::FocusChangedDuringProgressive));
        }
        if report.unmatched_final.is_some() {
            // Only part of the dictation was typed: the user has to paste
            // the whole text from the clipboard.
            self.raise(Notice::new(NoticeCode::ProgressiveIncomplete));
        }
        if let Some(notice) = report.paste_error {
            self.raise(notice);
        }
        if !report.pasted.is_empty() {
            self.host.emit(CoreEvent::Pasted {
                text: report.pasted,
            });
        }
    }
}

impl Effects for Inner {
    fn start(&self, source: &InputSource) -> bool {
        let settings = self.settings.get();
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if settings.streaming_output == StreamingOutput::Progressive {
            let live = Progressive::begin(
                Arc::clone(&self.pipeline),
                self.active_profile(),
                generation,
                Arc::clone(&self.generation),
            );
            *lock(&self.live) = Some(live);
        }
        match self.pipeline.start() {
            Ok(()) => {
                debug!("Dictation started from {source:?}");
                self.recording.store(true, Ordering::Release);
                self.emit_state(DictationState::Recording);
                true
            }
            Err(e) => {
                if let Some(live) = lock(&self.live).take() {
                    live.abort();
                }
                self.report(e);
                self.emit_state(DictationState::Idle);
                false
            }
        }
    }

    fn stop(&self, source: &InputSource) {
        let stopped = std::time::Instant::now();
        debug!("Dictation stopped from {source:?}");
        self.recording.store(false, Ordering::Release);
        self.emit_state(DictationState::Transcribing);
        let generation = self.generation.load(Ordering::Acquire);
        let Some(this) = self.this.upgrade() else {
            return;
        };
        // Moved into the thread: it finishes the dictation when the thread
        // ends (or panics), or when the closure is dropped unrun.
        let guard = FinishGuard(Arc::clone(&this));
        let spawned = thread::Builder::new()
            .name("dictation".into())
            .spawn(move || {
                let _guard = guard;
                this.process(generation, stopped);
            });
        if let Err(e) = spawned {
            error!("Failed to start the dictation thread: {e}");
        }
    }

    fn cancelled(&self) {
        // The only place the pipeline is cancelled: on the coordinator
        // thread, after any start queued before the cancel (so a cancel that
        // raced a start stops the recording that start opened) and before
        // any start queued after it.
        self.recording.store(false, Ordering::Release);
        self.pipeline.cancel();
        self.emit_state(DictationState::Idle);
    }
}

/// What a progressive dictation's paste thread did.
#[derive(Debug, Default)]
struct PasteReport {
    /// Text pasted into the window it started in.
    pasted: String,
    /// Text not pasted (focus changed, or a paste failed); goes to the
    /// clipboard.
    diverted: String,
    focus_changed: bool,
    paste_error: Option<Notice>,
    /// The processed final text, when it did not extend the committed text
    /// already fed (it goes to the clipboard only).
    unmatched_final: Option<String>,
}

struct LiveState {
    /// The prefix of the committed live text already fed to `processor`.
    fed: String,
    processor: StreamProcessor,
    /// The paste thread's queue; `None` once the dictation is finished.
    jobs: Option<Sender<String>>,
}

impl LiveState {
    fn send(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(text);
        }
    }
}

/// Progressive output of one dictation.
struct Progressive {
    /// The profile the dictation started with.
    profile: Profile,
    state: Mutex<LiveState>,
    worker: Mutex<Option<JoinHandle<PasteReport>>>,
}

impl Progressive {
    fn begin(
        pipeline: Arc<dyn Pipeline>,
        profile: Profile,
        generation: u64,
        current: Arc<AtomicU64>,
    ) -> Arc<Progressive> {
        let window = pipeline.active_window_id();
        let sentence = profile.capitals == crate::profiles::Capitals::Sentence;
        let (tx, rx) = mpsc::channel::<String>();
        let worker = thread::Builder::new()
            .name("progressive-paste".into())
            .spawn(move || {
                let mut report = PasteReport::default();
                for text in rx {
                    // A cancelled dictation pastes nothing more. (A cancel
                    // landing during the paste below can't stop that one:
                    // an unavoidable, tiny race window.)
                    if current.load(Ordering::Acquire) != generation {
                        continue;
                    }
                    if report.focus_changed || report.paste_error.is_some() {
                        report.diverted.push_str(&text);
                        continue;
                    }
                    let text = if sentence && report.pasted.is_empty() {
                        text::cleanup::at_cursor(&text, pipeline.preceding_character())
                    } else {
                        text
                    };
                    if current.load(Ordering::Acquire) != generation {
                        continue;
                    }
                    let now = pipeline.active_window_id();
                    if matches!((window, now), (Some(a), Some(b)) if a != b) {
                        warn!(
                            "The focused window changed during progressive output; pasting stops"
                        );
                        report.focus_changed = true;
                        report.diverted.push_str(&text);
                        continue;
                    }
                    match pipeline.paste(&text) {
                        Ok(()) => report.pasted.push_str(&text),
                        Err(e) => {
                            error!("Progressive paste failed: {e:#}");
                            report.paste_error = Some(paste_notice(&e));
                            report.diverted.push_str(&text);
                        }
                    }
                }
                report
            });
        let worker = match worker {
            Ok(handle) => Some(handle),
            Err(e) => {
                error!("Failed to start the progressive paste thread: {e}");
                None
            }
        };
        Arc::new(Progressive {
            profile: profile.clone(),
            state: Mutex::new(LiveState {
                fed: String::new(),
                processor: StreamProcessor::new(profile),
                jobs: worker.as_ref().map(|_| tx),
            }),
            worker: Mutex::new(worker),
        })
    }

    /// New committed live text. Only whole words (up to the last whitespace)
    /// are fed: a native stream can commit part of a word.
    fn live_text(&self, committed: &str) {
        let mut state = lock(&self.state);
        if state.jobs.is_none() {
            return;
        }
        let Some(rest) = committed.strip_prefix(state.fed.as_str()) else {
            warn!("Live committed text no longer extends what was fed; ignoring it");
            return;
        };
        let Some(cut) = rest.rfind(char::is_whitespace) else {
            return;
        };
        let piece = rest[..cut].to_string();
        state.fed.push_str(&rest[..cut]);
        if piece.trim().is_empty() {
            return;
        }
        let out = state.processor.push(&piece);
        state.send(out);
    }

    /// End of the dictation: feeds what the final text has beyond the fed
    /// committed text, flushes, and waits for the paste thread.
    fn finish(&self, raw: &str) -> PasteReport {
        let mut unmatched_final = None;
        {
            let mut state = lock(&self.state);
            let extra = match strip_prefix_ignoring_whitespace(raw, &state.fed) {
                Some(extra) => extra.to_string(),
                None => {
                    info!(
                        "The final text does not extend the committed live text; \
                         pasting nothing beyond it; it goes to the clipboard"
                    );
                    unmatched_final = Some(text::process(raw, &self.profile));
                    String::new()
                }
            };
            let mut out = state.processor.push(&extra);
            out.push_str(&state.processor.finish());
            state.send(out);
            state.jobs = None;
        }
        let worker = lock(&self.worker).take();
        let mut report = match worker.map(JoinHandle::join) {
            Some(Ok(report)) => report,
            Some(Err(_)) => PasteReport {
                paste_error: Some(
                    Notice::new(NoticeCode::PasteFailed).with_detail("the paste thread panicked"),
                ),
                ..PasteReport::default()
            },
            None => PasteReport::default(),
        };
        report.unmatched_final = unmatched_final.filter(|t| !t.is_empty());
        report
    }

    /// Stops feeding; the paste thread ends once its queue is drained (a
    /// cancelled dictation's queue is dropped unpasted).
    fn abort(&self) {
        lock(&self.state).jobs = None;
    }
}

/// `text` without its start `prefix`, comparing words only: whitespace runs
/// match whatever whitespace (including none at either end), so a final text
/// trimmed or spaced differently from the live text still continues it. The
/// rest keeps the whitespace that follows the prefix.
fn strip_prefix_ignoring_whitespace<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut rest = text;
    for word in prefix.split_whitespace() {
        rest = rest.trim_start().strip_prefix(word)?;
    }
    Some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Paths;

    #[test]
    fn prefix_match_ignores_whitespace() {
        let strip = strip_prefix_ignoring_whitespace;
        assert_eq!(strip(" la dosis  es de", "la dosis es"), Some(" de"));
        assert_eq!(strip("la dosis es", "la dosis es"), Some(""));
        assert_eq!(strip(" hola", ""), Some(" hola"));
        assert_eq!(strip("la dosis", "la dosis es"), None);
        assert_eq!(strip("otra cosa", "la dosis"), None);
    }

    fn stores() -> (tempfile::TempDir, SettingsStore, ProfileStore) {
        let tmp = tempfile::tempdir().unwrap();
        let (host, _rx) = Host::new(Paths::in_dir(tmp.path()));
        let settings = SettingsStore::load(&host);
        let profiles = ProfileStore::load(&host);
        (tmp, settings, profiles)
    }

    #[test]
    fn active_profile_is_the_selected_one() {
        let (_tmp, settings, profiles) = stores();
        let mut p = Profile::general();
        p.id = "cardio".into();
        p.name = "Cardio".into();
        profiles.save(p.clone()).unwrap();
        let s = settings
            .update(|s| s.active_profile = "cardio".into())
            .unwrap();
        assert_eq!(active_profile(&s, &profiles), p);
    }

    #[test]
    fn missing_active_profile_falls_back_to_the_first() {
        let (_tmp, settings, profiles) = stores();
        let mut p = Profile::general();
        p.id = "aaa".into();
        profiles.save(p.clone()).unwrap();
        let s = settings
            .update(|s| s.active_profile = "gone".into())
            .unwrap();
        assert_eq!(active_profile(&s, &profiles).id, "aaa");
    }

    #[test]
    fn no_profiles_falls_back_to_general() {
        let (_tmp, settings, profiles) = stores();
        profiles
            .save({
                let mut p = Profile::general();
                p.id = "other".into();
                p
            })
            .unwrap();
        profiles.delete("general").unwrap();
        profiles.delete("other").unwrap_err(); // the last one stays
        let s = settings.get();
        // "general" is gone, so the first remaining profile is used.
        assert_eq!(active_profile(&s, &profiles).id, "other");

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("profiles")).unwrap();
        // A profiles folder with only a broken file loads no profile.
        std::fs::write(tmp.path().join("profiles/bad.toml"), "not = [toml").unwrap();
        let (host, _rx) = Host::new(Paths::in_dir(tmp.path()));
        let empty = ProfileStore::load(&host);
        assert!(empty.list().is_empty());
        assert_eq!(active_profile(&s, &empty), Profile::general());
    }

    #[test]
    fn keyboard_follows_activation_and_devices_hold() {
        assert_eq!(
            mode_for(&InputSource::Keyboard, Activation::Hold),
            Mode::PushToTalk
        );
        assert_eq!(
            mode_for(&InputSource::Keyboard, Activation::Toggle),
            Mode::Toggle
        );
        assert_eq!(
            mode_for(&InputSource::Keyboard, Activation::HoldOrToggle),
            Mode::HoldOrToggle
        );
        assert_eq!(
            mode_for(&InputSource::Device("d".into()), Activation::Toggle),
            Mode::PushToTalk
        );
    }
}
