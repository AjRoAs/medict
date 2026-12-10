//! `Core`: the facade the interface talks to (spec §3.1). It builds every
//! manager, runs dictations, and reports everything as [`CoreEvent`]s on
//! the channel [`Core::start`] returns.

use crate::audio::toolkit::VadPolicy;
use crate::audio::{list_input_devices, recording_notice_code, AudioDevice, AudioRecordingManager};
use crate::dictation::{self, Dictation, DictationError, Pipeline};
use crate::engine::EngineSupervisor;
use crate::events::{CoreEvent, DictationState, Notice, NoticeCode};
use crate::host::{Host, Paths};
use crate::models::{ModelInfo, ModelManager};
use crate::output::{active_window_id, clipboard, MainThread, Output, PasteConfig, PasteOutcome};
use crate::profiles::{Profile, ProfileStore};
use crate::settings::{apply_changes, Settings, SettingsStore};
use crate::shortcuts::{self, Shortcuts};
use crate::store::{AudioRef, DictationRecord, DictationStore, RecordStatus, WordTiming};
use crate::transcription::policy::{live_decode, LiveDecode, ModelTraits};
use crate::transcription::{
    report_compute_devices, transcribe_gpu_disabled_for_host, LoadingGuard, TranscriptionManager,
};
use crate::DictationInput;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use crossbeam_channel::Receiver;
use log::{debug, error, info, warn};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What [`Core::start`] needs from the app.
pub struct CoreConfig {
    pub paths: Paths,
    /// Runs closures on the UI event loop (pasting needs it on macOS).
    pub main_thread: Arc<dyn MainThread>,
    /// `false` keeps transcription on the CPU.
    pub gpu_allowed: bool,
}

/// The recorder's name for the dictation's recordings (Handy's binding id).
const RECORDING_ID: &str = "dictation";

/// The real [`Pipeline`]: audio → transcription → output.
struct CorePipeline {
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
    /// [`Pipeline::record`] while the dictation store is enabled.
    captured: Mutex<Option<Captured>>,
}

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
        // Only copied when it will be kept.
        let kept = self
            .settings
            .get()
            .recording_store
            .enabled
            .then(|| samples.clone());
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

    fn copy_to_clipboard(&self, text: &str) -> Result<()> {
        clipboard::write_text(text).map_err(|e| anyhow!(e))
    }

    fn active_window_id(&self) -> Option<u64> {
        active_window_id()
    }

    fn input_silent(&self) -> bool {
        self.rm.last_input_silent()
    }

    fn record(&self, raw: &str, inserted: &str, profile: &Profile) {
        let Some(c) = lock(&self.captured).take() else {
            return;
        };
        if !self.settings.get().recording_store.enabled {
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
        self.store.save(record, c.samples);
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

/// The dictation core. Every method may be called from the UI thread; slow
/// work (model loads, downloads, transcription, pasting) runs elsewhere.
pub struct Core {
    host: Host,
    settings: SettingsStore,
    profiles: ProfileStore,
    models: Arc<ModelManager>,
    tm: TranscriptionManager,
    rm: Arc<AudioRecordingManager>,
    dictation: Arc<Dictation>,
    store: Arc<DictationStore>,
    /// `None` when the keyboard hook could not be registered (a notice was
    /// raised); a later shortcut change tries again.
    shortcuts: Mutex<Option<Arc<Shortcuts>>>,
    runtime: tokio::runtime::Runtime,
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
        let pipeline = Arc::new(CorePipeline {
            settings: settings.clone(),
            models: Arc::clone(&models),
            tm: tm.clone(),
            rm: Arc::clone(&rm),
            output: Output::new(main_thread),
            cancel_generation: AtomicU64::new(0),
            store: Arc::clone(&store),
            started_at: Mutex::new(Utc::now()),
            captured: Mutex::new(None),
        });
        let dictation = Arc::new(Dictation::new(
            host.clone(),
            settings.clone(),
            profiles.clone(),
            pipeline,
        ));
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

        info!("Core started");
        Ok((
            Core {
                host,
                settings,
                profiles,
                models,
                tm,
                rm,
                dictation,
                store,
                shortcuts: Mutex::new(shortcuts),
                runtime,
            },
            events,
        ))
    }

    /// An input from any source (keyboard, dictation device, tray, CLI).
    /// Never blocks: safe to call from the UI event loop.
    pub fn input(&self, input: DictationInput) {
        self.dictation.input(input);
    }

    /// Raises a notice from the app (e.g. `DeviceDisconnected`). Dictation
    /// notices raised this way end when a later dictation pastes.
    pub fn notice(&self, notice: Notice) {
        self.dictation.notice(notice);
    }

    pub fn settings(&self) -> Settings {
        self.settings.get()
    }

    /// The dictation store (spec §4). Saving is gated on
    /// `Settings.recording_store.enabled`; reads and deletes always work.
    pub fn store(&self) -> &DictationStore {
        &self.store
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
        let after = match self
            .settings
            .update(|current| apply_changes(&before, &next, current))
        {
            Ok(after) => after,
            Err(e) => {
                // Saving failed: the old shortcut stays in force.
                if rebound.is_some() {
                    if let Err(e) = self.rebind_shortcut(&before.shortcut) {
                        warn!("Could not restore the previous shortcut: {e:#}");
                    }
                }
                return Err(e);
            }
        };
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
                *guard = Some(start_shortcuts(&self.host, &self.dictation, shortcut)?);
                Ok(())
            }
        }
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

    /// Deletes a profile; the last one can't be deleted. Deleting the active
    /// profile makes the first remaining one active (emits `SettingsChanged`).
    pub fn delete_profile(&self, id: &str) -> Result<()> {
        self.profiles.delete(id)?;
        if self.settings.get().active_profile == id {
            let fallback = dictation::active_profile(&self.settings.get(), &self.profiles);
            self.settings.update(|s| s.active_profile = fallback.id)?;
        }
        Ok(())
    }

    /// Makes `id` the active profile.
    pub fn set_active_profile(&self, id: &str) -> Result<()> {
        if self.profiles.get(id).is_none() {
            bail!("profile {id:?} does not exist");
        }
        self.settings
            .update(|s| s.active_profile = id.to_string())?;
        Ok(())
    }

    pub fn models(&self) -> Vec<ModelInfo> {
        self.models.get_available_models()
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
