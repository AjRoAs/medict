//! `Core`: the facade the interface talks to (spec §3.1). It builds every
//! manager, runs dictations, and reports everything as [`CoreEvent`]s on
//! the channel [`Core::start`] returns.

use crate::adapters::{Adapter, LoraEntry, LoraId, LoraSelection};
use crate::audio::playback::Playback;
use crate::audio::toolkit::VadPolicy;
use crate::audio::{list_input_devices, recording_notice_code, AudioDevice, AudioRecordingManager};
use crate::dictation::{self, Dictation, DictationError, Pipeline};
use crate::engine::{DeviceInfo, EngineSupervisor};
use crate::events::{CoreEvent, DictationState, Notice, NoticeCode};
use crate::host::{Host, Paths};
use crate::models::catalog;
use crate::models::{ModelInfo, ModelManager};
use crate::output::{
    active_window_id, clipboard, focus_window, MainThread, Output, PasteConfig, PasteOutcome,
};
use crate::profiles::{Profile, ProfileStore, Setup};
use crate::prompts::PromptCounter;
use crate::settings::{apply_changes, Settings, SettingsStore};
use crate::shortcuts::{self, Shortcuts};
use crate::store::{
    AudioRef, DictationRecord, DictationStore, RecordStatus, TargetBackend, TargetInfo,
    TrainingCounts, WordTiming,
};
use crate::target::diagnose::{anchor_backend, TargetDiagnosis};
use crate::target::focus::{FocusReader, Snapshot};
use crate::target::{
    destination, insert_anchored, locate, AnchorFailure, AnchorSummary, Target, TargetError,
    TextTarget,
};
use crate::training::{Training, TrainingProgress};
use crate::transcription::policy::{live_decode, LiveDecode, ModelTraits};
use crate::transcription::{
    report_compute_devices, transcribe_gpu_disabled_for_host, LoadingGuard, TranscriptionManager,
};
use crate::update::{self, Update};
use crate::DictationInput;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use crossbeam_channel::Receiver;
use hf_hub::api::tokio::CancellationToken;
use log::{debug, error, info, warn};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// What [`Core::start`] needs from the app.
pub struct CoreConfig {
    pub paths: Paths,
    /// Runs closures on the UI event loop (pasting needs it on macOS).
    pub main_thread: Arc<dyn MainThread>,
    /// `false` keeps transcription on the CPU.
    pub gpu_allowed: bool,
}

/// Where dictated text goes (spec §8.6), shared by the core and its pipeline.
#[derive(Default)]
struct Destination {
    notepad: RwLock<Option<Arc<dyn TextTarget>>>,
    /// The notepad's "dictate here" switch.
    notepad_on: AtomicBool,
    /// The last destination announced with `DestinationChanged`.
    announced: Mutex<Option<Target>>,
    /// The anchored field, if any (spec §5).
    anchor: RwLock<Option<Anchor>>,
}

/// An anchored field and what the interface shows about it.
#[derive(Clone)]
struct Anchor {
    target: Arc<dyn TextTarget>,
    summary: AnchorSummary,
}

impl Destination {
    /// The notepad, while it exists and is the destination.
    fn notepad(&self) -> Option<Arc<dyn TextTarget>> {
        if !self.notepad_on.load(Ordering::Acquire) {
            return None;
        }
        self.notepad
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|t| t.is_alive())
    }

    /// The anchor, unless the notepad takes the text.
    fn anchor(&self) -> Option<Anchor> {
        if self.notepad().is_some() {
            return None;
        }
        self.anchor
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_anchor(&self, anchor: Option<Anchor>) -> Option<Anchor> {
        std::mem::replace(
            &mut *self.anchor.write().unwrap_or_else(|e| e.into_inner()),
            anchor,
        )
    }

    fn current(&self) -> Target {
        let anchor = self.anchor.read().unwrap_or_else(|e| e.into_inner());
        destination(
            self.notepad().is_some(),
            anchor.as_ref().map(|a| &a.summary),
        )
    }

    /// Emits `DestinationChanged` if the destination differs from the last
    /// one announced.
    fn announce(&self, host: &Host) {
        let now = self.current();
        let mut last = lock(&self.announced);
        if last.as_ref() != Some(&now) {
            *last = Some(now.clone());
            drop(last);
            host.emit(CoreEvent::DestinationChanged(now));
        }
    }
}

/// The recorder's name for the dictation's recordings (Handy's binding id).
const RECORDING_ID: &str = "dictation";

/// The real [`Pipeline`]: audio → transcription → output.
struct CorePipeline {
    host: Host,
    settings: SettingsStore,
    models: Arc<ModelManager>,
    tm: TranscriptionManager,
    rm: Arc<AudioRecordingManager>,
    output: Output,
    /// The recorder's cancel generation when the recording started.
    cancel_generation: AtomicU64,
    store: Arc<DictationStore>,
    /// When the current recording started.
    started_at: Mutex<DateTime<Utc>>,
    /// The last transcription's audio and timings, held for
    /// [`Pipeline::record`] while the dictation store is enabled or the
    /// notepad is the destination.
    captured: Mutex<Option<Captured>>,
    destination: Arc<Destination>,
    playback: Arc<Playback>,
    /// Reads the focused control of other apps (spec §5.3, §7.2).
    focus: Arc<FocusReader>,
    /// The control the current dictation was pasted into (store enabled).
    pasted_into: Mutex<Option<TargetInfo>>,
    /// Dictations pasted into other apps whose final text isn't known yet.
    reviews: Arc<Mutex<Vec<Pending>>>,
}

/// A dictation waiting for review (spec §6.1).
struct Pending {
    id: uuid::Uuid,
    info: TargetInfo,
    inserted: String,
    insertion: Option<crate::store::Insertion>,
    at: std::time::Instant,
}

/// At most this many dictations wait for review (the oldest is dropped).
const MAX_PENDING_REVIEWS: usize = 50;
/// How often the review timer looks for dictations due for review.
const REVIEW_TICK: Duration = Duration::from_secs(30);

/// How long after pasting the field is read back for the insertion's
/// context: the target app processes the paste asynchronously.
const SETTLE_AFTER_PASTE: Duration = Duration::from_millis(400);
/// Playback outside the notepad looks at dictations this recent...
const PLAY_LOOKBACK_DAYS: i64 = 30;
/// ...and at most this many of them, newest first.
const PLAY_CANDIDATES: usize = 50;
/// Waits of the focus hop: for the window to take the focus, and for the
/// pasted keys to reach it before the previous window comes back.
const FOCUS_HOP_SETTLE: Duration = Duration::from_millis(150);

/// What the dictation store needs from a transcription besides its texts.
struct Captured {
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
    samples: Vec<f32>,
    words: Vec<WordTiming>,
    language: Option<String>,
    model_id: String,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Pipeline for CorePipeline {
    fn start(&self) -> Result<(), DictationError> {
        // Recording stops any playback (spec §7.3).
        self.playback.stop();
        *lock(&self.pasted_into) = None;
        let tm = &self.tm;
        // Load the model in the background (and the VAD) while the
        // microphone opens.
        let selected = self.settings.get().model.filter(|m| !m.is_empty());
        let load_started = tm.initiate_model_load();
        let rm = Arc::clone(&self.rm);
        std::thread::spawn(move || {
            if let Err(e) = rm.preload_vad() {
                debug!("VAD pre-load failed: {e}");
            }
        });

        // Don't open the mic if nothing can transcribe the recording. A load
        // started above reports its own failure; one already running doesn't.
        let Some(model) = selected else {
            return Err(DictationError::NoModel);
        };
        if !tm.is_model_loaded() {
            if let Err(e) = self.models.get_model_path(&model) {
                warn!("Not starting recording: no model can transcribe it ({e})");
                if !load_started {
                    tm.raise_model_load_failed(&model, &e);
                }
                return Err(DictationError::Reported);
            }
        }

        // The model's advertised capability decides the live decode before
        // it loads; the stream worker decides again with the loaded model.
        let streaming = self
            .models
            .get_model_info(&model)
            .is_some_and(|m| m.supports_streaming);
        let vad_policy = if streaming {
            VadPolicy::Streaming
        } else {
            VadPolicy::Offline
        };
        let expected = ModelTraits {
            streaming,
            long_form: false,
        };
        if live_decode(expected, true) != LiveDecode::None {
            tm.start_stream();
        }

        match self.rm.try_start_recording(RECORDING_ID, vad_policy) {
            Ok(readiness) => {
                *lock(&self.started_at) = Utc::now();
                self.cancel_generation
                    .store(self.rm.cancel_generation(), Ordering::Release);
                let generation = readiness.generation();
                let rm = Arc::clone(&self.rm);
                std::thread::spawn(move || {
                    // Mute only once the microphone delivers samples, and only
                    // for the recording that is still current.
                    if readiness.wait() && rm.is_recording_readiness_current(generation) {
                        rm.apply_mute();
                    }
                });
                Ok(())
            }
            Err(e) => {
                tm.cancel_stream();
                Err(DictationError::StartFailed(
                    Notice::new(recording_notice_code(&e)).with_detail(format!("{e:#}")),
                ))
            }
        }
    }

    fn stop(&self) -> Result<String, DictationError> {
        *lock(&self.captured) = None;
        let rm = &self.rm;
        rm.invalidate_recording_readiness();
        rm.remove_mute();
        let generation = self.cancel_generation.load(Ordering::Acquire);
        let Some(samples) = rm.stop_recording(RECORDING_ID, generation) else {
            // Tear down any live decode so its channel doesn't leak.
            self.tm.cancel_stream();
            return if rm.was_cancelled_since(generation) {
                Err(DictationError::Cancelled)
            } else {
                Ok(String::new())
            };
        };
        if rm.was_cancelled_since(generation) {
            self.tm.cancel_stream();
            return Err(DictationError::Cancelled);
        }
        if samples.is_empty() {
            self.tm.cancel_stream();
            return Ok(String::new());
        }
        let ended_at = Utc::now();
        // Only copied when it will be kept (the notepad keeps it in memory).
        let keep =
            self.settings.get().recording_store.enabled || self.destination.notepad().is_some();
        let kept = keep.then(|| samples.clone());
        let result = self.tm.transcribe_recording(samples);
        if rm.was_cancelled_since(generation) {
            return Err(DictationError::Cancelled);
        }
        let t = result.map_err(|e| DictationError::Failed(format!("{e:#}")))?;
        if let Some(samples) = kept {
            *lock(&self.captured) = Some(Captured {
                started_at: *lock(&self.started_at),
                ended_at,
                samples,
                words: t.words,
                language: t.language,
                model_id: self.tm.get_current_model().unwrap_or_default(),
            });
        }
        Ok(t.text)
    }

    fn cancel(&self) {
        self.rm.cancel_recording();
        self.rm.remove_mute();
        self.tm.cancel_stream();
        self.tm.cancel_transcription();
    }

    fn paste(&self, text: &str) -> Result<()> {
        // The notepad takes the text straight into its model, focused or not
        // (never the clipboard: it could be the focused window itself).
        if let Some(notepad) = self.destination.notepad() {
            return notepad
                .insert_at_caret(text)
                .map(|_| ())
                .map_err(|e| anyhow!(e));
        }
        if let Some(anchor) = self.destination.anchor() {
            return self.paste_anchored(&anchor, text);
        }
        self.paste_active(text)
    }

    fn undo_notepad_dictation(&self) -> bool {
        lock(&self.captured).take();
        self.destination
            .notepad()
            .is_some_and(|target| target.undo_dictation())
    }

    fn preceding_character(&self) -> Option<(char, bool)> {
        let (text, caret) = if let Some(notepad) = self.destination.notepad() {
            notepad.insertion_context().ok()?
        } else if let Some(anchor) = self.destination.anchor() {
            anchor.target.insertion_context().ok()?
        } else {
            let snap = self.focus.focused(true).ok()?;
            (snap.text?, snap.caret?)
        };
        let before = text.get(..caret)?;
        let trimmed = before.trim_end_matches([' ', '\t', '\u{a0}']);
        Some((trimmed.chars().next_back()?, trimmed.len() != before.len()))
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<()> {
        clipboard::write_text(text).map_err(|e| anyhow!(e))
    }

    fn active_window_id(&self) -> Option<u64> {
        // Focus doesn't matter while the notepad or an anchor takes the text.
        if self.destination.notepad().is_some() || self.destination.anchor().is_some() {
            return None;
        }
        active_window_id()
    }

    fn input_silent(&self) -> bool {
        self.rm.last_input_silent()
    }

    fn mode(&self) -> Option<String> {
        self.destination.notepad()?;
        self.settings.get().notepad.mode
    }

    fn record(&self, raw: &str, inserted: &str, profile: &Profile) {
        let Some(c) = lock(&self.captured).take() else {
            return;
        };
        let store = self.settings.get().recording_store.enabled;
        let notepad = self.destination.notepad();
        if !store && notepad.is_none() {
            return;
        }
        let record = DictationRecord {
            id: uuid::Uuid::new_v4(),
            started_at: c.started_at,
            ended_at: c.ended_at,
            profile_id: profile.id.clone(),
            model_id: c.model_id,
            language: c.language,
            audio: AudioRef::default(),
            raw_text: raw.to_string(),
            inserted_text: inserted.to_string(),
            words: c.words,
            raw_to_inserted: crate::text::trace(raw, inserted),
            target: None,
            insertion: None,
            status: RecordStatus::Fresh,
            for_training: false,
        };
        match (notepad, store) {
            (Some(notepad), true) => {
                notepad.dictation_finished(&record, Arc::from(c.samples.as_slice()));
                self.store.save(record, c.samples);
            }
            (Some(notepad), false) => notepad.dictation_finished(&record, Arc::from(c.samples)),
            (None, _) => self.save_external(record, c.samples),
        }
    }
}

impl CorePipeline {
    /// Pastes into the focused window with the paste path.
    fn paste_active(&self, text: &str) -> Result<()> {
        if self.settings.get().recording_store.enabled {
            self.note_paste_target();
        }
        let cfg = PasteConfig {
            method: self.settings.get().paste_method,
            ..PasteConfig::default()
        };
        match self.output.paste(text, &cfg) {
            Ok(PasteOutcome::Pasted) => Ok(()),
            Ok(PasteOutcome::Blocked) => Err(anyhow!(
                "the focused window does not accept input from Medict"
            )),
            Err(e) => Err(e.into()),
        }
    }
}

impl CorePipeline {
    /// Writes into the anchored field. On failure the text is on the
    /// clipboard and the error is an [`AnchorFailure`]; a field that is gone
    /// releases the anchor.
    fn paste_anchored(&self, anchor: &Anchor, text: &str) -> Result<()> {
        let copy = |t: &str| {
            if let Err(e) = clipboard::write_text(t) {
                warn!("Could not put the dictation on the clipboard: {e}");
            }
        };
        if self.settings.get().recording_store.enabled && lock(&self.pasted_into).is_none() {
            if let Some(info) = anchor.target.target_info() {
                self.review_where(|p| p.info.same_control(&info), false);
            }
        }
        let result = if anchor.summary.backend == TargetBackend::FocusHop {
            self.focus_hop(anchor, text).map_err(|e| {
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
        } else {
            insert_anchored(&*anchor.target, text, copy).map(|_| ())
        };
        match result {
            Ok(()) => {
                if self.settings.get().recording_store.enabled {
                    let mut into = lock(&self.pasted_into);
                    if into.is_none() {
                        *into = anchor.target.target_info();
                    }
                }
                Ok(())
            }
            Err(failure) => {
                warn!("Writing into the anchored field failed: {failure}");
                if failure.code == NoticeCode::AnchorLost {
                    self.release_anchor();
                }
                Err(failure.into())
            }
        }
    }

    /// The focus hop (spec §5.3): bring the anchored window to the front,
    /// focus the field, paste, give the front back to the previous window.
    fn focus_hop(&self, anchor: &Anchor, text: &str) -> Result<(), TargetError> {
        if !anchor.target.is_alive() {
            return Err(TargetError::Gone);
        }
        let info = anchor.target.target_info().ok_or(TargetError::Gone)?;
        let top = info.top_hwnd.ok_or(TargetError::Gone)?;
        let previous = active_window_id();
        if previous != Some(top) && !focus_window(top) {
            return Err(TargetError::Failed(
                "Windows did not bring the anchored window to the front".into(),
            ));
        }
        if let Err(e) = self.focus.focus_control(&info) {
            debug!("Focusing the anchored control: {e}");
        }
        // Let the window take the focus before the keys.
        std::thread::sleep(FOCUS_HOP_SETTLE);
        let pasted = self
            .paste_active(text)
            .map_err(|e| TargetError::Failed(format!("{e:#}")));
        if let Some(previous) = previous.filter(|&p| p != top) {
            // The pasted keys must reach the anchored window first.
            std::thread::sleep(FOCUS_HOP_SETTLE);
            if !focus_window(previous) {
                debug!("Could not give the front back to the previous window");
            }
        }
        pasted
    }

    /// Anchors dictation to the focused field (spec §5.1), or raises the
    /// notice saying why it can't. Waits on the focused app: off the UI thread.
    fn anchor_focused(&self) {
        let d = match self.focus.diagnose() {
            Ok(d) => d,
            Err(e) => {
                warn!("Anchoring: can't read the focused field: {e}");
                self.host
                    .notice(Notice::new(NoticeCode::AnchorUnavailable).with_detail(e.to_string()));
                return;
            }
        };
        let allow_hop = self.settings.get().anchor.allow_focus_hop;
        let backend = match anchor_backend(&d.caps, allow_hop) {
            Ok(b) => b,
            Err(code) => {
                info!("Not anchoring to {}: {code:?}", d.info.process_name);
                self.host
                    .notice(Notice::new(code).with_detail(d.info.process_name.clone()));
                return;
            }
        };
        let mut info = d.info;
        info.backend = backend;
        let summary = AnchorSummary {
            app: info.process_name.clone(),
            field: info.name.clone(),
            backend,
        };
        info!("Anchored to {} with {backend:?}", summary.app);
        let target: Arc<dyn TextTarget> = Arc::new(self.focus.target(info, d.caret));
        self.destination
            .set_anchor(Some(Anchor { target, summary }));
        self.destination.announce(&self.host);
    }

    fn release_anchor(&self) {
        let old = self.destination.set_anchor(None);
        self.destination.announce(&self.host);
        if let Some(old) = old {
            info!("Anchor to {} released", old.summary.app);
            // Releasing the anchor ends the review window of its dictations (§6.1).
            if let Some(info) = old.target.target_info() {
                self.review_where(|p| p.info.same_control(&info), false);
            }
        }
    }

    /// Reviews (spec §6.1) the pending dictations `pick` selects: reads
    /// their field back, locates each one's text and stores the final text.
    /// With `last_chance`, one whose field can't be read is marked reviewed
    /// without a final text; otherwise it stays pending.
    fn review_where(&self, pick: impl Fn(&Pending) -> bool, last_chance: bool) {
        let picked: Vec<Pending> = {
            let mut pending = lock(&self.reviews);
            let (picked, kept) = std::mem::take(&mut *pending).into_iter().partition(&pick);
            *pending = kept;
            picked
        };
        for p in picked {
            if !self.review(&p, last_chance) {
                lock(&self.reviews).push(p);
            }
        }
    }

    /// Reviews one dictation; `false` when it should stay pending.
    fn review(&self, p: &Pending, last_chance: bool) -> bool {
        match self.focus.read(&p.info) {
            Ok((text, _)) => match locate::locate(&text, &p.inserted, p.insertion.as_ref()) {
                Some(found) => self.store.mark_reviewed(p.id, &text[found.range]),
                // Rewritten beyond recognition: no correction pair (§6.2).
                None => self.store.mark_unreviewable(p.id),
            },
            Err(TargetError::Gone) => self.store.mark_unreviewable(p.id),
            Err(e) if last_chance => {
                debug!("Reviewing dictation {}: {e}; no final text", p.id);
                self.store.mark_unreviewable(p.id);
            }
            Err(e) => {
                debug!("Reviewing dictation {} later: {e}", p.id);
                return false;
            }
        }
        true
    }

    /// Remembers the focused control before the dictation's first paste.
    fn note_paste_target(&self) {
        let mut into = lock(&self.pasted_into);
        if into.is_some() {
            return;
        }
        match self.focus.focused(false) {
            Ok(s) if s.info.process_id != std::process::id() => *into = Some(s.info),
            Ok(_) => {}
            Err(e) => debug!("Not recording the paste target: {e}"),
        }
        let target = into.clone();
        drop(into);
        // Dictating again into a field ends the review of what it got before.
        if let Some(info) = target {
            self.review_where(
                |p| p.info.process_name == info.process_name && p.info.same_control(&info),
                false,
            );
        }
    }

    /// Saves a dictation pasted into another app: once the paste has
    /// settled, reads the field back for the insertion's position and
    /// context (spec §4.1), off the dictation's thread.
    fn save_external(&self, mut record: DictationRecord, samples: Vec<f32>) {
        let Some(info) = lock(&self.pasted_into).take() else {
            self.store.save(record, samples);
            return;
        };
        let focus = Arc::clone(&self.focus);
        let store = Arc::clone(&self.store);
        let reviews = Arc::clone(&self.reviews);
        let spawned = std::thread::Builder::new()
            .name("insertion-context".into())
            .spawn(move || {
                std::thread::sleep(SETTLE_AFTER_PASTE);
                record.insertion = match focus.read(&info) {
                    Ok((text, caret)) => locate::insertion(&text, &record.inserted_text, caret),
                    Err(e) => {
                        debug!("Reading the field back after pasting: {e}");
                        None
                    }
                };
                {
                    let mut pending = lock(&reviews);
                    if pending.len() >= MAX_PENDING_REVIEWS {
                        pending.remove(0);
                    }
                    pending.push(Pending {
                        id: record.id,
                        info: info.clone(),
                        inserted: record.inserted_text.clone(),
                        insertion: record.insertion.clone(),
                        at: std::time::Instant::now(),
                    });
                }
                record.target = Some(info);
                store.save(record, samples);
            });
        if let Err(e) = spawned {
            error!("Saving a dictation: no thread for it: {e}");
        }
    }
}

/// Starts the global shortcut, routing its keys to `dictation`, and follows
/// the dictation state so Escape cancels only while one is in progress.
fn start_shortcuts(
    host: &Host,
    dictation: &Arc<Dictation>,
    shortcut: &str,
) -> Result<Arc<Shortcuts>> {
    let target = Arc::clone(dictation);
    let shortcuts = Shortcuts::start(shortcut, move |input| target.input(input))?;
    let cancel_switch = shortcuts.cancel_switch();
    host.set_observer(Some(Arc::new(move |event: &CoreEvent| {
        if let CoreEvent::State(state) = event {
            cancel_switch(matches!(
                state,
                DictationState::Recording | DictationState::Transcribing
            ));
        }
    })));
    Ok(Arc::new(shortcuts))
}

/// What the notepad shortcut calls (set by the app).
type NotepadHook = Arc<RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>;

/// Binds the notepad shortcut (`None` unbinds) to call `hook`.
fn bind_notepad_shortcut(
    shortcuts: &Shortcuts,
    shortcut: Option<&str>,
    hook: &NotepadHook,
) -> Result<()> {
    let hook = Arc::clone(hook);
    shortcuts.set_notepad(shortcut.filter(|s| !s.trim().is_empty()), move || {
        let f = hook.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(f) = f {
            f();
        }
    })
}

/// Binds the anchor shortcut (`None` unbinds) to anchor to the focused field.
fn bind_anchor_shortcut(
    shortcuts: &Shortcuts,
    shortcut: Option<&str>,
    pipeline: &Arc<CorePipeline>,
) -> Result<()> {
    let pipeline = Arc::clone(pipeline);
    shortcuts.set_anchor(shortcut.filter(|s| !s.trim().is_empty()), move || {
        // The shortcut thread must not wait on the focused app.
        let pipeline = Arc::clone(&pipeline);
        if let Err(e) = std::thread::Builder::new()
            .name("anchor".into())
            .spawn(move || pipeline.anchor_focused())
        {
            warn!("Anchoring: no thread: {e}");
        }
    })
}

/// The dictation core. Every method may be called from the UI thread; slow
/// work (model loads, downloads, transcription, pasting) runs elsewhere.
pub struct Core {
    host: Host,
    settings: SettingsStore,
    profiles: ProfileStore,
    /// Held while the active profile changes, so the settings and the LoRAs
    /// in use always belong to it.
    switching: Arc<Mutex<()>>,
    models: Arc<ModelManager>,
    tm: TranscriptionManager,
    rm: Arc<AudioRecordingManager>,
    dictation: Arc<Dictation>,
    store: Arc<DictationStore>,
    training: Training,
    pipeline: Arc<CorePipeline>,
    destination: Arc<Destination>,
    playback: Arc<Playback>,
    notepad_hook: NotepadHook,
    /// `None` when the keyboard hook could not be registered (a notice was
    /// raised); a later shortcut change tries again.
    shortcuts: Mutex<Option<Arc<Shortcuts>>>,
    runtime: tokio::runtime::Runtime,
}

/// Looks for a new version now and once a day.
async fn watch_updates(host: Host, settings: SettingsStore) {
    loop {
        if settings.get().check_updates {
            match update::check().await {
                Ok(Some(found)) => {
                    let known = [settings.get().skipped_update, update::ready(host.paths())];
                    if !known.contains(&Some(found.version.clone())) {
                        host.emit(CoreEvent::UpdateFound(found));
                    }
                }
                Ok(None) => {}
                Err(e) => warn!("Looking for a new version: {e:#}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
    }
}

/// In a thread of its own: closing the app does not wait for it.
fn convert_folders(models: &Arc<ModelManager>) {
    let models = Arc::clone(models);
    let spawned = std::thread::Builder::new()
        .name("convert-models".into())
        .spawn(move || models.convert_folders());
    if let Err(e) = spawned {
        warn!("Converting models: {e}");
    }
}

impl Core {
    /// Builds every manager, starts loading the selected model in the
    /// background, and returns the core with its event channel.
    pub fn start(config: CoreConfig) -> Result<(Core, Receiver<CoreEvent>)> {
        let CoreConfig {
            paths,
            main_thread,
            gpu_allowed,
        } = config;
        std::fs::create_dir_all(&paths.data_dir)
            .with_context(|| format!("creating {}", paths.data_dir.display()))?;
        let (host, events) = Host::new(paths);
        let settings = SettingsStore::load(&host);
        let profiles = ProfileStore::load(&host);
        if let Err(e) = give_language_to_profiles(&settings, &profiles) {
            warn!("Moving the language to the profiles: {e:#}");
        }
        let models = Arc::new(ModelManager::new(host.clone(), settings.clone())?);
        let engine = Arc::new(EngineSupervisor::new(
            gpu_allowed && !transcribe_gpu_disabled_for_host(),
        ));
        let tm = TranscriptionManager::new(
            host.clone(),
            settings.clone(),
            profiles.clone(),
            Arc::clone(&models),
            engine,
        )?;
        let rm = Arc::new(AudioRecordingManager::new(
            host.clone(),
            settings.clone(),
            tm.stream_router(),
        )?);
        tm.attach_recorder(Arc::clone(&rm));

        let store = {
            let settings = settings.clone();
            let host = host.clone();
            Arc::new(DictationStore::open(
                &host.paths().data_dir.clone(),
                move || settings.get().recording_store,
                move |e| {
                    host.notice(
                        Notice::new(NoticeCode::StoreWriteFailed).with_detail(format!("{e:#}")),
                    )
                },
            ))
        };
        let training = Training::new(host.clone(), Arc::clone(&store), Arc::clone(tm.adapters()));
        let destination = Arc::new(Destination::default());
        let playback = Arc::new(Playback::new());
        let pipeline = Arc::new(CorePipeline {
            host: host.clone(),
            settings: settings.clone(),
            models: Arc::clone(&models),
            tm: tm.clone(),
            rm: Arc::clone(&rm),
            output: Output::new(main_thread),
            cancel_generation: AtomicU64::new(0),
            store: Arc::clone(&store),
            started_at: Mutex::new(Utc::now()),
            captured: Mutex::new(None),
            destination: Arc::clone(&destination),
            playback: Arc::clone(&playback),
            focus: Arc::new(FocusReader::new()),
            pasted_into: Mutex::new(None),
            reviews: Arc::new(Mutex::new(Vec::new())),
        });
        let dictation = Arc::new(Dictation::new(
            host.clone(),
            settings.clone(),
            profiles.clone(),
            Arc::clone(&pipeline) as Arc<dyn crate::dictation::Pipeline>,
        ));
        let notepad_hook: NotepadHook = Arc::new(RwLock::new(None));
        let shortcut = settings.get().shortcut;
        let shortcuts = match start_shortcuts(&host, &dictation, &shortcut) {
            Ok(s) => Some(s),
            Err(e) => {
                warn!("Shortcut {shortcut:?} unavailable: {e:#}");
                host.notice(
                    Notice::new(NoticeCode::ShortcutUnavailable)
                        .with_detail(format!("{shortcut}: {e:#}")),
                );
                None
            }
        };
        if let (Some(s), Some(np)) = (&shortcuts, settings.get().notepad.shortcut) {
            if let Err(e) = bind_notepad_shortcut(s, Some(&np), &notepad_hook) {
                warn!("Notepad shortcut {np:?} unavailable: {e:#}");
                host.notice(
                    Notice::new(NoticeCode::ShortcutUnavailable)
                        .with_detail(format!("{np}: {e:#}")),
                );
            }
        }
        if let (Some(s), Some(sc)) = (&shortcuts, settings.get().anchor.shortcut) {
            if let Err(e) = bind_anchor_shortcut(s, Some(&sc), &pipeline) {
                warn!("Anchor shortcut {sc:?} unavailable: {e:#}");
                host.notice(
                    Notice::new(NoticeCode::ShortcutUnavailable)
                        .with_detail(format!("{sc}: {e:#}")),
                );
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("medict-core")
            .enable_all()
            .build()
            .context("starting the core's async runtime")?;

        // Like the original at startup: log the compute devices and load the
        // selected model so the first dictation doesn't wait for it.
        {
            let tm = tm.clone();
            std::thread::spawn(move || {
                report_compute_devices(&tm);
                tm.initiate_model_load();
            });
        }

        {
            // The review timer (§6.1): dictations older than
            // `review_after_minutes` are reviewed. Ends with the core.
            let pipeline = Arc::downgrade(&pipeline);
            let spawned = std::thread::Builder::new()
                .name("review-timer".into())
                .spawn(move || loop {
                    std::thread::sleep(REVIEW_TICK);
                    let Some(p) = pipeline.upgrade() else { break };
                    let after = Duration::from_secs(
                        u64::from(p.settings.get().recording_store.review_after_minutes) * 60,
                    );
                    p.review_where(|r| r.at.elapsed() >= after, true);
                });
            if let Err(e) = spawned {
                warn!("Starting the review timer: {e}");
            }
        }

        convert_folders(&models);
        if update::supported() {
            runtime.spawn(watch_updates(host.clone(), settings.clone()));
        }

        info!("Core started");
        Ok((
            Core {
                host,
                settings,
                profiles,
                switching: Arc::default(),
                models,
                tm,
                rm,
                dictation,
                store,
                training,
                pipeline,
                destination,
                playback,
                notepad_hook,
                shortcuts: Mutex::new(shortcuts),
                runtime,
            },
            events,
        ))
    }

    /// An input from any source (keyboard, dictation device, tray, CLI).
    /// Never blocks: safe to call from the UI event loop.
    pub fn input(&self, input: DictationInput) {
        match input {
            DictationInput::Anchor(_) => {
                let pipeline = Arc::clone(&self.pipeline);
                let spawned = std::thread::Builder::new()
                    .name("anchor".into())
                    .spawn(move || pipeline.anchor_focused());
                if let Err(e) = spawned {
                    warn!("Anchoring: no thread: {e}");
                }
            }
            DictationInput::ReleaseAnchor(_) => self.pipeline.release_anchor(),
            input => self.dictation.input(input),
        }
    }

    /// Whether medict is listening for shortcuts and dictation inputs.
    pub fn enabled(&self) -> bool {
        self.dictation.enabled()
    }

    /// Disables medict without closing it (until enabled again or the next
    /// launch): the dictation in progress is cancelled, no input starts one
    /// and the global shortcuts are released. Emits `EnabledChanged` on a
    /// change. Never blocks.
    pub fn set_enabled(&self, on: bool) {
        if !self.dictation.set_enabled(on) {
            return;
        }
        info!("medict {}", if on { "enabled" } else { "disabled" });
        let shortcuts = self.shortcuts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = shortcuts.as_ref() {
            s.set_enabled(on);
        }
        self.host.emit(CoreEvent::EnabledChanged(on));
    }

    /// Anchors dictation to the focused text field, or raises a notice
    /// (`AnchorElevated`, `AnchorUnavailable`). Waits on the focused app:
    /// call it off the UI thread ([`input`](Self::input) with
    /// `DictationInput::Anchor` does).
    pub fn anchor_focused(&self) {
        self.pipeline.anchor_focused();
    }

    /// Reviews the most recent dictation pasted into another app now (the
    /// "Review last dictation" action, spec §6.1). Reads the field: call it
    /// off the UI thread.
    pub fn review_last(&self) {
        let newest = lock(&self.pipeline.reviews)
            .iter()
            .map(|p| p.id)
            .next_back();
        match newest {
            Some(id) => self.pipeline.review_where(|p| p.id == id, true),
            None => info!("No dictation waiting for review"),
        }
    }

    /// Releases the anchor, if any. Never blocks.
    pub fn release_anchor(&self) {
        self.pipeline.release_anchor();
    }

    /// Raises a notice from the app (e.g. `DeviceDisconnected`). Dictation
    /// notices raised this way end when a later dictation pastes.
    pub fn notice(&self, notice: Notice) {
        self.dictation.notice(notice);
    }

    pub fn settings(&self) -> Settings {
        self.settings.get()
    }

    /// What medict can do with the focused text field (spec §5.7). Waits
    /// on the focused app (with timeouts): call it off the UI thread.
    pub fn diagnose_focused(&self) -> Result<TargetDiagnosis, TargetError> {
        self.pipeline.focus.diagnose()
    }

    /// The Play action outside the notepad (spec §7.2): plays the stored
    /// dictation under the caret of the focused control of another app, or
    /// pauses/resumes the playback in progress. `false` when the focus is
    /// in one of medict's own windows or the platform can't read it: the
    /// caller then lets the notepad handle Play. Waits on the focused app
    /// (with timeouts): call it off the UI thread.
    pub fn play_at_focus(&self) -> bool {
        let own = |r: &Result<Snapshot, TargetError>| {
            matches!(r, Ok(s) if s.info.process_id == std::process::id())
                || matches!(r, Err(TargetError::Unsupported))
        };
        if self.playback.is_active() {
            if own(&self.pipeline.focus.focused(false)) {
                return false;
            }
            self.playback.toggle_pause();
            return true;
        }
        let snap = self.pipeline.focus.focused(true);
        if own(&snap) {
            return false;
        }
        if !self.settings.get().recording_store.enabled {
            info!("Play outside the notepad needs the dictation store, which is off");
            return true;
        }
        let found = snap
            .map_err(|e| anyhow!(e))
            .and_then(|s| self.dictation_at_caret(&s));
        let found = match found {
            Ok(found) => found,
            Err(e) => {
                info!("Play: no dictation under the caret: {e:#}");
                None
            }
        };
        let Some((id, from_ms)) = found else {
            self.notice(Notice::new(NoticeCode::NoAudioForText));
            return true;
        };
        let played = self
            .store
            .audio(id)
            .and_then(|s| self.playback.play(Arc::from(s), from_ms, |_| {}));
        if let Err(e) = played {
            warn!("Playing dictation {id}: {e:#}");
            self.notice(Notice::new(NoticeCode::NoAudioForText));
        }
        true
    }

    /// The stored dictation whose text, located in the focused field,
    /// contains the caret, and the time of the word there.
    fn dictation_at_caret(&self, snap: &Snapshot) -> Result<Option<(uuid::Uuid, u64)>> {
        let (Some(text), Some(caret)) = (&snap.text, snap.caret) else {
            bail!("the focused control's text or caret is not readable");
        };
        let since = Utc::now() - TimeDelta::days(PLAY_LOOKBACK_DAYS);
        for rec in self
            .store
            .find_by_target(&snap.info, since, PLAY_CANDIDATES)?
        {
            let Some(found) = locate::locate(text, &rec.inserted_text, rec.insertion.as_ref())
            else {
                continue;
            };
            if found.contains(caret) {
                return Ok(Some((rec.id, rec.time_at(found.to_inserted(caret)))));
            }
        }
        Ok(None)
    }

    /// The dictation store (spec §4). Saving is gated on
    /// `Settings.recording_store.enabled`; reads and deletes always work.
    pub fn store(&self) -> &DictationStore {
        &self.store
    }

    /// Deletes every stored dictation, after stopping a training run that
    /// uses them. Waits for it.
    pub fn delete_dictations(&self) -> Result<()> {
        self.training.cancel();
        self.store.delete_all()
    }

    /// How much there is to train model `id` with. Reads the store: call it
    /// off the UI thread.
    pub fn training_counts(&self, id: &str) -> Result<TrainingCounts> {
        Ok(self
            .store
            .training_plan(id, &self.active_profile().id)?
            .counts())
    }

    /// Trains the downloaded model `id` with the corrected dictations of the
    /// active profile,
    /// in the background: news arrives as `Training` events. Reads the store:
    /// call it off the UI thread.
    pub fn start_training(&self, id: &str) -> Result<()> {
        if !self.settings.get().recording_store.enabled {
            bail!("keeping dictations is turned off");
        }
        let info = self
            .models
            .get_model_info(id)
            .ok_or_else(|| anyhow!("model not found: {id}"))?;
        if !info.supports_lora_training() {
            bail!("{id} can't be trained");
        }
        if !self.training_counts(id)?.enough() {
            bail!("not enough corrected dictations");
        }
        let owner = self.active_profile().id;
        let (tm, switching) = (self.tm.clone(), Arc::clone(&self.switching));
        let (settings, profiles) = (self.settings.clone(), self.profiles.clone());
        let keep = {
            let owner = owner.clone();
            move |adapter: &Adapter| {
                let _switching = lock(&switching);
                let active = dictation::active_profile(&settings.get(), &profiles);
                if !adapter.enabled || active.id == owner {
                    tm.adapters().add(adapter)?;
                    if adapter.enabled {
                        tm.reload_model_on_next_use();
                    }
                    return Ok(());
                }
                // Someone else is dictating: its owner finds it on return.
                tm.adapters().add(&Adapter {
                    enabled: false,
                    ..adapter.clone()
                })?;
                let same_model: Vec<String> = tm
                    .adapters()
                    .list()
                    .into_iter()
                    .filter(|a| a.model_id == adapter.model_id)
                    .map(|a| a.id)
                    .collect();
                profiles.update(&owner, |p| {
                    if let Some(setup) = &mut p.setup {
                        setup.loras.trained.retain(|id| !same_model.contains(id));
                        setup.loras.trained.push(adapter.id.clone());
                    }
                })
            }
        };
        self.training.start(
            id,
            self.models.get_model_path(id)?,
            info.supported_languages,
            owner,
            keep,
        )
    }

    /// Stops the training run in progress, if any. Never blocks.
    pub fn cancel_training(&self) {
        self.training.cancel();
    }

    /// The training run in progress, if any.
    pub fn training(&self) -> Option<TrainingProgress> {
        self.training.progress()
    }

    /// The trained adapters of the active profile, newest first.
    pub fn adapters(&self) -> Vec<Adapter> {
        let profile = self.active_profile().id;
        let mut adapters = self.tm.adapters().list();
        adapters.retain(|a| a.is_for(&profile));
        adapters
    }

    /// Switches an adapter on (and its model's other trained one off) or off, from
    /// the next dictation on.
    pub fn set_adapter_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.tm.adapters().set_enabled(id, enabled)?;
        self.tm.reload_model_on_next_use();
        Ok(())
    }

    /// Makes a downloaded model use this LoRA too, or stop using it, from the
    /// next dictation on.
    pub fn choose_lora(&self, model_id: &str, lora: &LoraId, on: bool) -> Result<()> {
        self.tm.adapters().choose(model_id, lora, on)?;
        if self.settings.get().model.as_deref() == Some(model_id) {
            self.tm.reload_model_on_next_use();
        }
        Ok(())
    }

    /// Every LoRA the active profile can use or download, once per model it
    /// is for, the selected model first. Reads the LoRAs: not for the UI
    /// thread.
    pub fn lora_library(&self) -> Vec<LoraEntry> {
        let selected = self.settings.get().model;
        let profile = self.active_profile().id;
        let adapters = self.tm.adapters();
        let (trained, folder) = (adapters.list(), adapters.folder());
        let mut unused: Vec<&(String, u64)> = folder.iter().collect();
        let mut models = self.models.get_available_models();
        models.sort_by_key(|m| (selected.as_ref() != Some(&m.id), !m.is_downloaded));

        let mut library = Vec::new();
        for model in &models {
            let path = match model.is_downloaded {
                true => self.models.get_model_path(&model.id).ok(),
                false => None,
            };
            let choices = path.map(|path| adapters.choices(&model.id, &path, &profile));
            let mut add = |lora: LoraId, name: &str, size: u64| {
                let ready = choices.as_ref();
                library.push(LoraEntry {
                    model: Some(model.id.clone()),
                    catalog: catalog::lora(name),
                    trained: trained.iter().find(|a| a.id == name).cloned(),
                    on: ready.is_some_and(|c| c.current.contains(&lora)),
                    lora,
                    size,
                    downloaded: true,
                    downloading: false,
                });
            };
            if let Some(choices) = &choices {
                for (id, _) in &choices.trained {
                    let size = adapters.trained_size(id);
                    add(LoraId::Trained(id.clone()), id, size);
                }
                for (name, size) in &folder {
                    if choices.files.contains(name) {
                        add(LoraId::File(name.clone()), name, *size);
                        unused.retain(|(n, _)| n != name);
                    }
                }
            }
            for offer in catalog::loras_for(&model.id) {
                if folder.iter().any(|(name, _)| *name == offer.id) {
                    continue;
                }
                library.push(LoraEntry {
                    model: Some(model.id.clone()),
                    lora: LoraId::File(offer.id.clone()),
                    catalog: Some(offer),
                    trained: None,
                    size: offer.size_bytes(),
                    on: false,
                    downloaded: false,
                    downloading: self.models.is_downloading(&offer.id),
                });
            }
        }
        library.extend(unused.into_iter().map(|(name, size)| LoraEntry {
            model: None,
            lora: LoraId::File(name.clone()),
            catalog: catalog::lora(name),
            trained: None,
            size: *size,
            on: false,
            downloaded: true,
            downloading: false,
        }));
        library
    }

    /// Deletes a LoRA, for every profile that used it.
    pub fn delete_lora(&self, lora: &LoraId) -> Result<()> {
        let name = match lora {
            LoraId::Trained(id) => return self.delete_adapter(id),
            LoraId::File(name) => name,
        };
        self.tm.adapters().delete_file(name)?;
        self.tm.reload_model_on_next_use();
        for p in self.profiles.list() {
            let uses = |s: &Setup| s.loras.files.values().any(|names| names.contains(name));
            if p.setup.as_ref().is_some_and(uses) {
                self.profiles.update(&p.id, |p| {
                    for names in p.setup.iter_mut().flat_map(|s| s.loras.files.values_mut()) {
                        names.retain(|n| n != name);
                    }
                })?;
            }
        }
        Ok(())
    }

    /// Starts downloading a LoRA of the catalog. Events as for
    /// [`download_model`](Self::download_model).
    pub fn download_lora(&self, id: &str) -> Result<()> {
        let dir = self.loras_dir()?.to_path_buf();
        let models = Arc::clone(&self.models);
        let id = id.to_string();
        self.runtime.spawn(async move {
            if let Err(e) = models.download_lora(&id, &dir).await {
                warn!("Download of the LoRA {id} ended: {e:#}");
            }
        });
        Ok(())
    }

    /// The folder the user puts LoRAs in, made if it isn't there.
    pub fn loras_dir(&self) -> Result<&std::path::Path> {
        let dir = self.tm.adapters().files_dir();
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(dir)
    }

    /// The GPUs a model can run on, best first. The first call starts a
    /// worker to list them: call it off the UI thread.
    pub fn gpus(&self) -> Vec<DeviceInfo> {
        self.tm.compute_devices().unwrap_or_else(|e| {
            warn!("{e}");
            Vec::new()
        })
    }

    /// The name of the device the loaded model runs on.
    pub fn running_on(&self) -> Option<String> {
        self.tm.current_device()
    }

    pub fn delete_adapter(&self, id: &str) -> Result<()> {
        self.tm.adapters().delete(id)?;
        self.tm.reload_model_on_next_use();
        Ok(())
    }

    /// Changes, clamps and saves the settings (emits `SettingsChanged`).
    /// A change of `model` goes through the same checks as
    /// [`select_model`](Self::select_model) and loads the new model; if
    /// they fail, nothing is changed and the error is returned.
    ///
    /// Only the fields `f` changes are saved, on top of the settings as they
    /// are when saving: a change made meanwhile by someone else (a dictation
    /// device switching the profile) is kept. `f` runs on a snapshot, outside
    /// the store's lock, because the checks below (rebinding the keyboard
    /// hook) must not run while holding it.
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> Result<()> {
        let before = self.settings.get();
        let mut next = before.clone();
        f(&mut next);
        let load = if next.model != before.model {
            match next.model.clone() {
                Some(id) => Some((self.prepare_model_load(&id)?, id)),
                None => {
                    // No model selected: stop transcribing with the old one.
                    self.tm.ensure_model_unlocked().map_err(|e| anyhow!(e))?;
                    self.tm.request_unload();
                    None
                }
            }
        } else {
            None
        };
        let rebound = if next.shortcut != before.shortcut {
            Some(self.rebind_shortcut(&next.shortcut)?)
        } else {
            None
        };
        let notepad_rebound = next.notepad.shortcut != before.notepad.shortcut;
        let anchor_rebound = next.anchor.shortcut != before.anchor.shortcut;
        // Puts back the shortcuts changed so far (`anchor`: that one too).
        let undo = |anchor: bool| {
            if rebound.is_some() {
                if let Err(e) = self.rebind_shortcut(&before.shortcut) {
                    warn!("Could not restore the previous shortcut: {e:#}");
                }
            }
            if notepad_rebound {
                if let Err(e) = self.rebind_notepad_shortcut(before.notepad.shortcut.as_deref()) {
                    warn!("Could not restore the previous notepad shortcut: {e:#}");
                }
            }
            if anchor {
                if let Err(e) = self.rebind_anchor_shortcut(before.anchor.shortcut.as_deref()) {
                    warn!("Could not restore the previous anchor shortcut: {e:#}");
                }
            }
        };
        if notepad_rebound {
            if let Err(e) = self.rebind_notepad_shortcut(next.notepad.shortcut.as_deref()) {
                if rebound.is_some() {
                    if let Err(e) = self.rebind_shortcut(&before.shortcut) {
                        warn!("Could not restore the previous shortcut: {e:#}");
                    }
                }
                return Err(e);
            }
        }
        if anchor_rebound {
            if let Err(e) = self.rebind_anchor_shortcut(next.anchor.shortcut.as_deref()) {
                undo(false);
                return Err(e);
            }
        }
        let after = match self
            .settings
            .update(|current| apply_changes(&before, &next, current))
        {
            Ok(after) => after,
            Err(e) => {
                // Saving failed: the old shortcuts stay in force.
                undo(anchor_rebound);
                return Err(e);
            }
        };
        if before.compute_device != after.compute_device {
            self.tm.retry_transcribe_gpu("another device was chosen");
            self.tm.reload_model_on_next_use();
        }
        if let Some((guard, id)) = load {
            self.spawn_model_load(guard, id, before.model.clone());
        }
        if before.microphone != after.microphone {
            if let Err(e) = self.rm.update_selected_device() {
                warn!("Could not switch to the selected microphone: {e:#}");
            }
        }
        Ok(())
    }

    /// Binds the dictation shortcut to `shortcut`; starts the keyboard hook
    /// if it could not start earlier. On failure the old shortcut stays.
    fn rebind_shortcut(&self, shortcut: &str) -> Result<()> {
        let mut guard = self.shortcuts.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(s) => s.rebind(shortcut),
            None => {
                let shortcuts = start_shortcuts(&self.host, &self.dictation, shortcut)?;
                shortcuts.set_enabled(self.enabled());
                *guard = Some(shortcuts);
                Ok(())
            }
        }
    }

    /// Binds the anchor shortcut (`None` unbinds), like the notepad's.
    fn rebind_anchor_shortcut(&self, shortcut: Option<&str>) -> Result<()> {
        let guard = self.shortcuts.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(s) => bind_anchor_shortcut(s, shortcut, &self.pipeline),
            None if shortcut.is_none() => Ok(()),
            None => bail!("the keyboard hook is not running"),
        }
    }

    /// Binds the notepad shortcut (`None` unbinds). Fails if the keyboard
    /// hook isn't running or the OS refuses the combination.
    fn rebind_notepad_shortcut(&self, shortcut: Option<&str>) -> Result<()> {
        let guard = self.shortcuts.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(s) => bind_notepad_shortcut(s, shortcut, &self.notepad_hook),
            None if shortcut.is_none() => Ok(()),
            None => bail!("the keyboard hook is not running"),
        }
    }

    /// What the notepad shortcut (`Settings.notepad.shortcut`) does. Runs on
    /// the shortcut thread: it must not block.
    pub fn on_notepad_shortcut(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.notepad_hook.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// Installs (or with `None` removes) the notepad's [`TextTarget`]. While
    /// it is installed, alive and switched on
    /// ([`set_notepad_destination`](Self::set_notepad_destination)), every
    /// dictation goes into it. Emits `DestinationChanged` on a change.
    pub fn set_notepad(&self, target: Option<Arc<dyn TextTarget>>) {
        *self
            .destination
            .notepad
            .write()
            .unwrap_or_else(|e| e.into_inner()) = target;
        self.destination.announce(&self.host);
    }

    /// The notepad's "dictate here" switch. Emits `DestinationChanged` on a
    /// change.
    pub fn set_notepad_destination(&self, on: bool) {
        self.destination.notepad_on.store(on, Ordering::Release);
        self.destination.announce(&self.host);
    }

    /// Puts `text` on the clipboard.
    pub fn copy_to_clipboard(&self, text: &str) -> Result<()> {
        clipboard::write_text(text).map_err(|e| anyhow!(e))
    }

    /// Puts formatted text on the clipboard: `html` for apps that paste it,
    /// `plain` for those that only take text.
    pub fn copy_html_to_clipboard(&self, html: &str, plain: &str) -> Result<()> {
        clipboard::write_html(html, plain).map_err(|e| anyhow!(e))
    }

    /// Where dictated text goes now.
    pub fn destination(&self) -> Target {
        self.destination.current()
    }

    /// Dictation audio playback (spec §7). Recording stops it.
    pub fn playback(&self) -> &Playback {
        &self.playback
    }

    /// Brings `window` (an [`active_window_id`]) to the front and pastes
    /// `text` there with the paste path. Blocks (focus wait, paste): call it
    /// off the UI thread. Fails if the window couldn't be brought to front
    /// or the paste failed; the text is then on the clipboard.
    pub fn send_to_window(&self, window: u64, text: &str) -> Result<()> {
        let focused = focus_window(window);
        // Give the window a moment to take the focus before the keys.
        std::thread::sleep(Duration::from_millis(150));
        let result = if focused && active_window_id() == Some(window) {
            self.pipeline.paste_active(text)
        } else {
            Err(anyhow!(
                "Windows did not bring the target window to the front"
            ))
        };
        if result.is_err() {
            if let Err(e) = clipboard::write_text(text) {
                warn!("Could not put the notepad text on the clipboard: {e}");
            }
        }
        result
    }

    /// Waits for the user to press a key combination and returns it as a
    /// shortcut string (for the settings field "press your shortcut"). The
    /// dictation shortcut is suspended meanwhile. Blocks up to 10 s: call it
    /// off the UI thread, then apply the result with `update_settings`.
    pub fn capture_shortcut(&self) -> Result<String> {
        self.shortcut_capture()()
    }

    /// Like [`capture_shortcut`](Self::capture_shortcut), but returns the
    /// blocking wait as a closure that doesn't hold the core, so a caller
    /// keeping only a weak reference doesn't keep the core alive for it
    /// (Quit can still shut the core down meanwhile).
    pub fn shortcut_capture(&self) -> impl FnOnce() -> Result<String> + Send + 'static {
        // Not held during the capture: other calls must not wait for it.
        let capture = {
            let guard = self.shortcuts.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(Arc::clone)
        };
        move || match capture {
            Some(capture) => capture.capture_next(),
            None => shortcuts::capture_unbound(),
        }
    }

    pub fn profiles(&self) -> Vec<Profile> {
        self.profiles.list()
    }

    /// The profile dictations use now (see [`dictation::active_profile`]).
    pub fn active_profile(&self) -> Profile {
        dictation::active_profile(&self.settings.get(), &self.profiles)
    }

    /// Creates or replaces a profile (emits `ProfilesChanged`).
    pub fn save_profile(&self, profile: Profile) -> Result<()> {
        self.profiles.save(profile)
    }

    /// Changes part of a saved profile (emits `ProfilesChanged`).
    pub fn update_profile(&self, id: &str, f: impl FnOnce(&mut Profile)) -> Result<()> {
        self.profiles.update(id, f)
    }

    /// Counts prompts with the tokenizer of the downloaded model `id`. Reads
    /// the model file: call it off the UI thread and keep the result.
    pub fn prompt_counter(&self, id: &str) -> Result<PromptCounter> {
        PromptCounter::open(&self.models.get_model_path(id)?)
    }

    /// Deletes a profile and the adapters trained with its dictations; the
    /// last one can't be deleted. Deleting the active profile first makes the
    /// first remaining one active.
    pub fn delete_profile(&self, id: &str) -> Result<()> {
        if self.training().is_some() {
            bail!("a training run is in progress");
        }
        if self.active_profile().id == id {
            let others = self.profiles.list();
            let other = others.iter().find(|p| p.id != id);
            self.set_active_profile(&other.context("cannot delete the last profile")?.id)?;
        }
        self.profiles.delete(id)?;
        for adapter in self.tm.adapters().list() {
            if adapter.profile_id.as_deref() == Some(id) {
                self.tm.adapters().delete(&adapter.id)?;
            }
        }
        Ok(())
    }

    /// Makes `id` the active profile: the person leaving keeps their model,
    /// LoRAs, microphone and shortcut, and those of `id` come into use. One
    /// who never dictated starts with the current ones. If it can't be done
    /// (say, a dictation is using the model), nothing changes.
    pub fn set_active_profile(&self, id: &str) -> Result<()> {
        let _switching = lock(&self.switching);
        let next = self
            .profiles
            .get(id)
            .with_context(|| format!("profile {id:?} does not exist"))?;
        let leaving = self.active_profile().id;
        if leaving == id {
            self.settings
                .update(|s| s.active_profile = id.to_string())?;
            return Ok(());
        }
        let adapters = self.tm.adapters();
        let before = adapters.selection();
        let setup = Setup::of(&self.settings.get(), before.clone());
        self.profiles.update(&leaving, |p| p.setup = Some(setup))?;

        let loras = match &next.setup {
            Some(setup) => setup.loras.clone(),
            None => LoraSelection {
                files: before.files.clone(),
                trained: adapters
                    .list()
                    .into_iter()
                    .filter(|a| a.enabled && a.is_for(id))
                    .map(|a| a.id)
                    .collect(),
            },
        };
        // Before the settings: a change of model loads it with its LoRAs.
        let model = self.settings.get().model;
        let switched = adapters.select(&loras).and_then(|()| {
            self.update_settings(|s| {
                s.active_profile = id.to_string();
                if let Some(setup) = next.setup {
                    s.microphone = setup.microphone;
                    s.use_device_microphone = setup.use_device_microphone;
                    s.shortcut = setup.shortcut;
                    s.activation = setup.activation;
                    // One deleted since: the current one stays.
                    let there = |id: &String| {
                        let info = self.models.get_model_info(id);
                        info.is_some_and(|m| m.is_downloaded)
                    };
                    if let Some(model) = setup.model.filter(there) {
                        s.model = Some(model);
                    }
                }
            })
        });
        if let Err(e) = switched {
            if let Err(e) = adapters.select(&before) {
                warn!("Could not restore the LoRAs in use: {e:#}");
            }
            return Err(e);
        }
        if loras != before && self.settings.get().model == model {
            self.tm.reload_model_on_next_use();
        }
        Ok(())
    }

    /// Renames the mode in use of the active profile; the notepad keeps using
    /// it if it did.
    pub fn rename_mode(&self, name: &str) -> Result<()> {
        let profile = self.active_profile();
        let mut renamed = false;
        self.profiles
            .update(&profile.id, |p| renamed = p.rename_mode(name))?;
        if !renamed {
            bail!("the name {name:?} is empty or taken");
        }
        if self.settings.get().notepad.mode.as_deref() == Some(profile.mode.as_str()) {
            let name = name.trim().to_string();
            self.settings.update(|s| s.notepad.mode = Some(name))?;
        }
        Ok(())
    }

    /// Changes the active profile to its mode `name`.
    pub fn set_mode(&self, name: &str) -> Result<()> {
        let mut found = false;
        self.profiles
            .update(&self.active_profile().id, |p| found = p.use_mode(name))?;
        if !found {
            bail!("mode {name:?} does not exist");
        }
        Ok(())
    }

    pub fn models(&self) -> Vec<ModelInfo> {
        self.models.get_available_models()
    }

    /// Converts the models in the format of Hugging Face the user has put in the folders of models or
    /// LoRAs, in the background. Progress arrives as that of a download, a failure as a
    /// `ConversionFailed` notice.
    pub fn convert_folders(&self) {
        convert_folders(&self.models);
    }

    /// Fetches the published model list in the background; `ModelsChanged`
    /// follows if it is a new one. Without network the list stays as it is.
    pub fn refresh_catalog(&self) {
        self.convert_folders();
        let models = Arc::clone(&self.models);
        self.runtime.spawn(async move {
            if let Err(e) = models.refresh_catalog().await {
                warn!("Model catalog not updated: {e:#}");
            }
        });
    }

    /// Looks for a new version in the background, also for one that was
    /// skipped. `done` runs on another thread.
    pub fn check_update(&self, done: impl FnOnce(Result<Option<Update>>) + Send + 'static) {
        self.runtime
            .spawn(async move { done(update::check().await) });
    }

    /// Downloads the installer of `update` in the background. It then runs when
    /// medict closes ([`update::install`]). `done` gets `false` if it was
    /// cancelled, which is what the returned function does. Both callbacks run
    /// on another thread.
    pub fn download_update(
        &self,
        update: Update,
        progress: impl Fn(u64, u64) + Send + Sync + 'static,
        done: impl FnOnce(Result<bool>) + Send + 'static,
    ) -> impl Fn() + 'static {
        let (cancel, paths) = (CancellationToken::new(), self.host.paths().clone());
        let token = cancel.clone();
        self.runtime.spawn(async move {
            done(update::download(&paths, &update, &token, &progress).await);
        });
        move || cancel.cancel()
    }

    /// The version that will be installed when medict closes, if any.
    pub fn ready_update(&self) -> Option<String> {
        update::ready(self.host.paths())
    }

    /// Does not offer `version` again, nor installs it if it was waiting.
    pub fn skip_update(&self, version: &str) -> Result<()> {
        update::discard(self.host.paths())?;
        self.update_settings(|s| s.skipped_update = Some(version.to_string()))
    }

    /// The model loaded in the engine, if any.
    pub fn loaded_model(&self) -> Option<String> {
        self.tm.get_current_model()
    }

    /// Starts downloading a model in the background. Progress arrives as
    /// `DownloadProgress`, the end as `ModelsChanged`, a failure as a
    /// `DownloadFailed` notice.
    pub fn download_model(&self, id: &str) {
        let models = Arc::clone(&self.models);
        let id = id.to_string();
        self.runtime.spawn(async move {
            if let Err(e) = models.download_model(&id).await {
                warn!("Download of {id} ended: {e:#}");
            }
        });
    }

    pub fn cancel_download(&self, id: &str) -> Result<()> {
        self.models.cancel_download(id)
    }

    /// Deletes a downloaded model, unloading it first if it is loaded. A
    /// deleted selected model is no longer selected (emits
    /// `SettingsChanged`).
    pub fn delete_model(&self, id: &str) -> Result<()> {
        if self.training().is_some_and(|t| t.model_id == id) {
            bail!("{id} is being trained");
        }
        if self.tm.get_current_model().as_deref() == Some(id) {
            self.tm.ensure_model_unlocked().map_err(|e| anyhow!(e))?;
            self.tm.unload_model()?;
        }
        self.models.delete_model(id)?;
        if self.settings.get().model.as_deref() == Some(id) {
            self.settings.update(|s| {
                if s.model.as_deref() == Some(id) {
                    s.model = None;
                }
            })?;
        }
        Ok(())
    }

    /// Selects a downloaded model and loads it in the background. A failed
    /// load raises `ModelLoadFailed` and restores the previous selection.
    pub fn select_model(&self, id: &str) -> Result<()> {
        let guard = self.prepare_model_load(id)?;
        let previous = self.settings.get().model;
        self.settings.update(|s| s.model = Some(id.to_string()))?;
        self.spawn_model_load(guard, id.to_string(), previous);
        Ok(())
    }

    /// The checks before selecting `id`: it exists, is downloaded, no job
    /// holds the model and no load is running. The guard claims the loading
    /// slot, so overlapping selections are refused.
    fn prepare_model_load(&self, id: &str) -> Result<LoadingGuard> {
        self.tm.ensure_model_unlocked().map_err(|e| anyhow!(e))?;
        let info = self
            .models
            .get_model_info(id)
            .ok_or_else(|| anyhow!("model not found: {id}"))?;
        if !info.is_downloaded {
            bail!("model not downloaded: {id}");
        }
        self.tm
            .try_start_loading()
            .ok_or_else(|| anyhow!("a model load is already in progress"))
    }

    /// Loads the selected model in the background; on failure the load
    /// raises `ModelLoadFailed` and `previous` is selected again.
    fn spawn_model_load(&self, guard: LoadingGuard, id: String, previous: Option<String>) {
        let tm = self.tm.clone();
        let settings = self.settings.clone();
        std::thread::spawn(move || {
            let _guard = guard;
            if let Err(e) = tm.load_model(&id) {
                error!("Loading {id} failed: {e:#}");
                if let Err(e) = settings.update(|s| s.model = previous) {
                    error!("Could not restore the previous model selection: {e:#}");
                }
            }
        });
    }

    pub fn audio_devices(&self) -> Vec<AudioDevice> {
        list_input_devices()
    }

    /// Gives the system audio back now: a mute applied for the recording is
    /// lifted, and one still pending is not applied. For an exit that can't
    /// run [`shutdown`](Self::shutdown); cancel the dictation too.
    pub fn release_audio(&self) {
        self.rm.invalidate_recording_readiness();
        self.rm.remove_mute();
    }

    /// Stops dictation, unloads the model (the engine worker exits) and the
    /// async runtime.
    pub fn shutdown(self) {
        self.playback.stop();
        self.training.cancel();
        self.host.set_observer(None);
        drop(self.shortcuts);
        self.dictation.shutdown();
        if let Err(e) = self.tm.unload_model() {
            debug!("Unload at shutdown: {e:#}");
        }
        self.runtime.shutdown_timeout(Duration::from_secs(2));
        drop(self.host);
        info!("Core stopped");
    }
}

/// The language was a setting of the computer that profiles on automatic
/// followed; now it is only theirs. They keep the one they were getting.
fn give_language_to_profiles(settings: &SettingsStore, profiles: &ProfileStore) -> Result<()> {
    let language = settings.get().language;
    if !matches!(language.as_str(), "es" | "en") {
        return Ok(());
    }
    for p in profiles.list().iter().filter(|p| p.language == "auto") {
        profiles.update(&p.id, |p| p.language = language.clone())?;
    }
    settings.update(|s| s.language = "auto".into())?;
    Ok(())
}
