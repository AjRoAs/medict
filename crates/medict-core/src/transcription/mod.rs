//! Speech-to-text: loads the selected model on the isolated engine and turns
//! audio into RAW model text, in batch, as a live stream, or as long-form
//! chunks decoded while recording. Text cleanup (punctuation, numbers,
//! vocabulary replacement, fillers) is the `text` pipeline's job, not this
//! module's; the only text-shaping kept here is the active profile's
//! vocabulary sent to the model as a prompt bias.

use crate::adapters::AdapterStore;
use crate::audio::stream_router::{StreamCmd, StreamRouter};
use crate::audio::toolkit::chunking;
use crate::audio::AudioRecordingManager;
use crate::engine::{
    CancelMark, DeviceInfo, DeviceSelector, EngineError, EngineSupervisor, LoadSpec, LoadedInfo,
    Unloading,
};
use crate::events::{CoreEvent, Notice, NoticeCode};
use crate::host::Host;
use crate::models::ModelManager;
use crate::profiles::{NumberStyle, Profile, ProfileStore, PunctuationMode};
use crate::prompts::{Accepts, EnginePrompt};
use crate::settings::{Settings, SettingsStore};
use crate::store::WordTiming;
use anyhow::Result;
use chunked::ChunkedDecode;
use live::LiveSession;
use log::{debug, error, info, warn};
use policy::{batch_decode, live_decode, BatchDecode, ModelTraits};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use transcribe_cpp_types::{
    Backend, Itn, Pnc, RunOptions, Task, TimestampKind, Transcript, TranscriptStyle, Word,
};

mod chunked;
mod job;
mod live;
pub mod policy;

pub use job::ChunkControl;

const STREAM_PERF_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Idle time after which the model is unloaded: the original
/// `model_unload_timeout` default (5 minutes), no longer a setting.
const MODEL_UNLOAD_TIMEOUT_SECS: u64 = 5 * 60;

/// "Translate to English" is not a Medict feature; kept as a constant so the
/// run plan below stays the original one.
const TRANSLATE_TO_ENGLISH: bool = false;

/// Long-form chunking is always on; its lengths come from
/// `Settings.chunking`.
const LONG_FORM_CHUNKING: bool = true;

/// The transcription accelerator. Not a setting any more: Medict always uses
/// the original default, `Auto` with no pinned GPU device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TranscribeAccelerator {
    Auto,
    Cpu,
    Gpu,
}

const TRANSCRIBE_ACCELERATOR: TranscribeAccelerator = TranscribeAccelerator::Auto;
/// The original default: automatic device selection.
const TRANSCRIBE_GPU_DEVICE: Option<&str> = None;

/// How a transcription picks its language. Replaces the original language
/// detection plan: Medict dictates in Spanish or English, or lets the model
/// decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanguageChoice {
    /// The model decides (its own language identification, if any).
    Auto,
    /// The model is told this language (when it advertises it).
    Fixed(String),
}

impl LanguageChoice {
    /// The active profile's language if it is "es" or "en"; otherwise
    /// `settings.language` ("auto" → `Auto`). No profile at all → `Auto`.
    pub fn resolve(settings: &Settings, profile: Option<&Profile>) -> Self {
        let Some(profile) = profile else {
            return LanguageChoice::Auto;
        };
        if matches!(profile.language.as_str(), "es" | "en") {
            return LanguageChoice::Fixed(profile.language.clone());
        }
        match settings.language.trim() {
            "" | "auto" => LanguageChoice::Auto,
            other => LanguageChoice::Fixed(other.to_string()),
        }
    }

    /// The language code the run plan uses ("auto" for `Auto`).
    fn intent(&self) -> &str {
        match self {
            LanguageChoice::Auto => "auto",
            LanguageChoice::Fixed(language) => language,
        }
    }
}

/// The active profile: `settings.active_profile`, or the first profile when
/// that id is missing.
fn active_profile(settings: &Settings, profiles: &ProfileStore) -> Option<Profile> {
    profiles
        .get(&settings.active_profile)
        .or_else(|| profiles.list().into_iter().next())
}

/// Log text only in debug builds.
fn redact_text(text: &str) -> &str {
    if cfg!(debug_assertions) {
        text
    } else {
        "[REDACTED]"
    }
}

/// RAII guard that clears the `is_loading` flag and notifies waiters on drop.
/// Ensures the loading flag is always reset, even on early returns or panics.
pub struct LoadingGuard {
    is_loading: Arc<Mutex<bool>>,
    loading_condvar: Arc<Condvar>,
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        // Recover from a poisoned mutex instead of panicking —
        // a panic inside Drop calls abort().
        let mut is_loading = match self.is_loading.lock() {
            Ok(g) => g,
            Err(e) => {
                warn!("Recovered poisoned is_loading mutex during LoadingGuard drop — a panic occurred earlier this session");
                e.into_inner()
            }
        };
        *is_loading = false;
        self.loading_condvar.notify_all();
    }
}

/// RAII guard that clears the streaming worker flags on any worker exit -
/// normal return, early return, or a panic that unwinds the detached worker
/// thread. Tokens prevent an older worker from clearing a newer worker's
/// state if a start/finalize race ever slips through.
struct StreamWorkerGuard {
    worker_id: u64,
    active_stream_worker: Arc<AtomicU64>,
    stream_active: Arc<AtomicBool>,
}

impl Drop for StreamWorkerGuard {
    fn drop(&mut self) {
        if self.active_stream_worker.load(Ordering::Acquire) == self.worker_id {
            self.stream_active.store(false, Ordering::Release);
        }
        let _ = self.active_stream_worker.compare_exchange(
            self.worker_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

#[derive(Clone)]
pub struct TranscriptionManager {
    /// The transcribe-cpp engine: owns the worker process, its model, and
    /// recovery from crashes and hangs.
    engine: Arc<EngineSupervisor>,
    model_manager: Arc<ModelManager>,
    host: Host,
    settings: SettingsStore,
    profiles: ProfileStore,
    /// The recorder, once attached: while it records the idle watcher keeps
    /// the model loaded.
    recorder: Arc<Mutex<Option<Arc<AudioRecordingManager>>>>,
    current_model_id: Arc<Mutex<Option<String>>>,
    last_activity: Arc<AtomicU64>,
    shutdown_signal: Arc<AtomicBool>,
    watcher_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
    is_loading: Arc<Mutex<bool>>,
    loading_condvar: Arc<Condvar>,
    reload_model_on_next_use: Arc<AtomicBool>,
    /// The trained adapters; the model is loaded with its enabled one.
    adapters: Arc<AdapterStore>,
    /// Routes real-time audio frames to the active streaming worker; see
    /// [`StreamRouter`]. Shared with the audio recorder so per-frame feeds skip
    /// the manager lock.
    router: Arc<StreamRouter>,
    /// True only while a transcribe-cpp stream is actually in flight (set by
    /// the worker once the stream begins).
    stream_active: Arc<AtomicBool>,
    /// Streaming uses three independent flags: router open = frames should
    /// route, worker active = no second worker may start, stream active = UI
    /// should show a live session.
    ///
    /// Monotonic id source for stream workers; zero means "no worker".
    next_stream_worker_id: Arc<AtomicU64>,
    /// Nonzero while a stream worker exists, even if it has not leased the engine
    /// yet. This prevents a second worker from starting after finalize/cancel
    /// closes the router but before the first worker has fully exited.
    active_stream_worker: Arc<AtomicU64>,
    /// True while a background job is queued or running. It holds the model,
    /// so one transcript is never written by two models.
    job_active: Arc<AtomicBool>,
}

impl TranscriptionManager {
    /// Creates the manager and starts its idle watcher (unloads the model
    /// after [`MODEL_UNLOAD_TIMEOUT_SECS`] without use).
    pub fn new(
        host: Host,
        settings: SettingsStore,
        profiles: ProfileStore,
        models: Arc<ModelManager>,
        engine: Arc<EngineSupervisor>,
    ) -> Result<Self> {
        let manager = Self {
            adapters: Arc::new(AdapterStore::open(&host.paths().data_dir)),
            engine,
            model_manager: models,
            host,
            settings,
            profiles,
            recorder: Arc::new(Mutex::new(None)),
            current_model_id: Arc::new(Mutex::new(None)),
            last_activity: Arc::new(AtomicU64::new(Self::now_ms())),
            shutdown_signal: Arc::new(AtomicBool::new(false)),
            watcher_handle: Arc::new(Mutex::new(None)),
            is_loading: Arc::new(Mutex::new(false)),
            loading_condvar: Arc::new(Condvar::new()),
            reload_model_on_next_use: Arc::new(AtomicBool::new(false)),
            router: Arc::new(StreamRouter::new()),
            stream_active: Arc::new(AtomicBool::new(false)),
            next_stream_worker_id: Arc::new(AtomicU64::new(1)),
            active_stream_worker: Arc::new(AtomicU64::new(0)),
            job_active: Arc::new(AtomicBool::new(false)),
        };

        // Start the idle watcher
        {
            let manager_cloned = manager.clone();
            let shutdown_signal = manager.shutdown_signal.clone();
            let handle = thread::spawn(move || {
                debug!("Idle watcher thread started");
                while !shutdown_signal.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_secs(10)); // Check every 10 seconds

                    // Check shutdown signal again after sleep
                    if shutdown_signal.load(Ordering::Relaxed) {
                        break;
                    }

                    // While recording or transcribing a file, keep the idle
                    // timer fresh so the model is never unloaded mid-session.
                    let is_recording = manager_cloned
                        .recorder
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|a| a.is_recording());
                    if is_recording || manager_cloned.job_active() {
                        manager_cloned.touch_activity();
                        continue;
                    }

                    let limit_seconds = MODEL_UNLOAD_TIMEOUT_SECS;
                    let last = manager_cloned.last_activity.load(Ordering::Relaxed);
                    let now_ms = TranscriptionManager::now_ms();
                    let idle_ms = now_ms.saturating_sub(last);
                    let limit_ms = limit_seconds * 1000;

                    if idle_ms > limit_ms {
                        // idle -> unload
                        if manager_cloned.is_model_loaded() {
                            let unload_start = std::time::Instant::now();
                            info!(
                                "Model idle for {}s (limit: {}s), unloading",
                                idle_ms / 1000,
                                limit_seconds
                            );
                            match manager_cloned.unload_model() {
                                Ok(()) => {
                                    let unload_duration = unload_start.elapsed();
                                    info!(
                                        "Model unloaded due to inactivity (took {}ms)",
                                        unload_duration.as_millis()
                                    );
                                }
                                Err(e) => {
                                    error!("Failed to unload idle model: {}", e);
                                }
                            }
                        }
                    }
                }
                debug!("Idle watcher thread shutting down gracefully");
            });
            *manager.watcher_handle.lock().unwrap() = Some(handle);
        }

        Ok(manager)
    }

    /// Lets the idle watcher see recordings in progress, so it never unloads
    /// the model mid-recording. Call once the recorder exists (it is built
    /// with [`stream_router`](Self::stream_router)).
    pub fn attach_recorder(&self, recorder: Arc<AudioRecordingManager>) {
        *self.recorder.lock().unwrap() = Some(recorder);
    }

    /// Whether a model is loaded (and stays loaded while busy).
    pub fn is_model_loaded(&self) -> bool {
        // A transcribe-cpp model stays loaded while it is busy, so a batch
        // run or stream in progress never reads as "unloaded".
        self.engine.loaded().is_some()
    }

    /// Accelerator changes should not disturb the current transcription. Mark
    /// the cached engine stale; the next model-use path reloads it with the
    /// latest settings.
    pub fn reload_model_on_next_use(&self) {
        self.reload_model_on_next_use.store(true, Ordering::Release);
    }

    pub fn adapters(&self) -> &Arc<AdapterStore> {
        &self.adapters
    }

    /// Forget every GPU failure so far, so the next load may use (and list)
    /// the GPU again.
    pub fn retry_transcribe_gpu(&self, reason: &str) {
        self.engine.retry_gpu(reason);
    }

    /// The engine gives up on a model by itself when its worker can't be
    /// restarted (e.g. the file is gone, or it crashes on CPU too). Keep the
    /// loaded model id and the UI in step, so the next use loads the model
    /// again and reports why it can't.
    fn forget_model_if_engine_dropped(&self, model_id: &str, error: &str) {
        if self.engine.loaded().is_some() {
            return;
        }
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            if current_model.as_deref() != Some(model_id) {
                return;
            }
            *current_model = None;
        }
        warn!(
            "Transcription model '{}' is no longer loaded: {}",
            model_id, error
        );
        self.host.emit(CoreEvent::ModelsChanged);
    }

    /// Atomically check whether a model load is in progress and, if not, mark
    /// one as starting. Returns a [`LoadingGuard`] whose [`Drop`] impl will
    /// clear the flag and wake waiters. Returns `None` if a load is already in
    /// progress.
    pub fn try_start_loading(&self) -> Option<LoadingGuard> {
        let mut is_loading = self.is_loading.lock().unwrap();
        if *is_loading {
            return None;
        }
        *is_loading = true;
        Some(LoadingGuard {
            is_loading: self.is_loading.clone(),
            loading_condvar: self.loading_condvar.clone(),
        })
    }

    /// Unload the model. Returns once the transcribe-cpp worker has exited,
    /// which frees all of its memory (e.g. before its file is deleted).
    pub fn unload_model(&self) -> Result<()> {
        let unload_start = std::time::Instant::now();
        debug!("Starting to unload model");
        self.begin_unload().wait();
        debug!(
            "Model unloaded manually (took {}ms)",
            unload_start.elapsed().as_millis()
        );
        Ok(())
    }

    /// Unload the model without waiting for the transcribe-cpp worker to
    /// exit, so it never blocks the caller (e.g. the event loop) behind a
    /// transcription in progress. The model reads as unloaded at once.
    pub fn request_unload(&self) {
        drop(self.begin_unload());
    }

    /// Every state change of an unload, done now on the caller's thread: a
    /// dictation started right after sees no model and loads it again, and
    /// its load is queued behind this unload, so the unload can never affect
    /// it. Only the worker's exit is left to wait for.
    fn begin_unload(&self) -> Unloading {
        let unloading = self.engine.unload();
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = None;
        }
        self.host.emit(CoreEvent::ModelsChanged);
        unloading
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// Reset the idle timer to now.
    fn touch_activity(&self) {
        self.last_activity.store(Self::now_ms(), Ordering::Relaxed);
    }

    /// Load `model_id` (blocking). A failure is also reported as a
    /// `ModelLoadFailed` notice.
    pub fn load_model(&self, model_id: &str) -> Result<()> {
        self.load_model_with_device(model_id, None)
    }

    /// Like [`load_model`](Self::load_model), but lets a caller hard-select the
    /// compute device for this one load by its transcribe-cpp device
    /// registry index (the index shown by `--list-devices`). `None` keeps the
    /// default accelerator (Auto). The selection is not persisted.
    pub fn load_model_with_device(
        &self,
        model_id: &str,
        device_index: Option<usize>,
    ) -> Result<()> {
        let load_start = std::time::Instant::now();
        debug!("Starting to load model: {}", model_id);

        // Every failure after loading starts is reported, so the interface
        // never waits on a load that is over.
        let fail = |error_msg: String| -> anyhow::Error {
            let error = anyhow::anyhow!(error_msg);
            self.host.notice(model_load_notice(model_id, &error));
            error
        };

        let model_info = match self.model_manager.get_model_info(model_id) {
            Some(model_info) => model_info,
            None => return Err(fail(format!("Model not found: {}", model_id))),
        };

        if !model_info.is_downloaded {
            return Err(fail("Model not downloaded".to_string()));
        }

        let model_path = self
            .model_manager
            .get_model_path(model_id)
            .map_err(|error| fail(error.to_string()))?;

        // Clear the id before loading: if the new load fails, status should
        // read "no loaded model", not the model the worker is replacing.
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = None;
        }

        // The backend is chosen at load time. With an explicit
        // `device_index` (the --device-index flag) hard-select that
        // registered device; otherwise use the default accelerator. The
        // worker resolves the selector to a device handle, and rejects an
        // index that isn't a loadable device (a host without GPU access
        // lists none).
        let (backend, device) = match device_index {
            Some(index) => (Backend::Auto, DeviceSelector::Index(index)),
            None => match resolve_gpu_device(TRANSCRIBE_ACCELERATOR, TRANSCRIBE_GPU_DEVICE) {
                // Backend::Auto accepts an exact GPU device.
                Some(key) => (Backend::Auto, DeviceSelector::Key(key)),
                // Without a valid exact device, backend selection handles
                // the host CPU guard.
                None => (
                    select_transcribe_backend(TRANSCRIBE_ACCELERATOR),
                    DeviceSelector::Auto,
                ),
            },
        };
        let requested_device = format!("{:?}", device);
        let mut spec = LoadSpec {
            path: model_path.clone(),
            backend,
            device,
            lora: None,
        };
        // An adapter that can't be used must not keep the user from dictating.
        let adapted = match self.adapters.enabled_for(model_id, &model_path) {
            Some(Ok(lora)) => {
                spec.lora = Some(lora);
                let result = self.engine.load(spec.clone());
                spec.lora = None;
                Some(result.map_err(|e| e.to_string()))
            }
            Some(Err(e)) => Some(Err(format!("{e:#}"))),
            None => None,
        };
        if let Some(Err(e)) = &adapted {
            warn!("Loading '{model_id}' without its adapter: {e}");
            self.host
                .notice(Notice::new(NoticeCode::AdapterNotApplied).with_detail(e.clone()));
        } else {
            self.host
                .emit(CoreEvent::NoticeCleared(NoticeCode::AdapterNotApplied));
        }
        let with_adapter = matches!(adapted, Some(Ok(_)));
        let info = adapted
            .and_then(Result::ok)
            .map_or_else(|| self.engine.load(spec), Ok)
            // The worker's error already says it failed to load.
            .map_err(|e| fail(e.to_string()))?;
        // Reconcile the registry's advertised capabilities with the
        // loaded model's real ones (GGUF metadata) so badges/gating
        // reflect runtime truth, not the pre-download probe. The
        // ModelsChanged event below triggers the interface refresh.
        let caps = &info.capabilities;
        self.model_manager.set_runtime_capabilities(
            model_id,
            caps.supports_streaming,
            caps.supports_translate,
            caps.supports_language_detect,
            caps.languages.clone(),
        );
        // The bound backend may differ from the request (e.g. CPU
        // fallback under Auto or after a GPU crash); log what loaded.
        info!(
            "Loaded transcription model '{}' (adapter: {with_adapter}, requested {:?}, requested device {}, \
             bound backend '{}', bound device '{}' (uuid {}), supports_streaming={}, \
             supports_translate={}, supports_language_detect={})",
            model_id,
            backend,
            requested_device,
            info.backend,
            info.device,
            info.device_uuid.as_deref().unwrap_or("none"),
            caps.supports_streaming,
            caps.supports_translate,
            caps.supports_language_detect
        );

        // Update the current model ID
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = Some(model_id.to_string());
        }

        // Reset idle timer so the watcher doesn't immediately unload a just-loaded model
        self.touch_activity();

        self.host.emit(CoreEvent::ModelsChanged);
        // A model is ready: the notices about not having one have ended.
        self.host
            .emit(CoreEvent::NoticeCleared(NoticeCode::ModelLoadFailed));
        self.host
            .emit(CoreEvent::NoticeCleared(NoticeCode::NoModelSelected));

        let load_duration = load_start.elapsed();
        debug!(
            "Successfully loaded transcription model: {} (took {}ms)",
            model_id,
            load_duration.as_millis()
        );
        // The first run after a load pays the backend's one-off setup
        // (1.5 to 3.5 s measured). Spend it here on a second of silence; a
        // dictation that ends meanwhile queues behind it and waits no longer.
        let warm_up = std::time::Instant::now();
        match self
            .engine
            .transcribe(vec![0.0; 16_000], RunOptions::default())
        {
            Ok(_) => debug!("Warm-up run took {}ms", warm_up.elapsed().as_millis()),
            Err(e) => debug!("Warm-up run failed: {e}"),
        }
        Ok(())
    }

    /// Starts loading the selected model (`Settings.model`) in the background
    /// unless it's loaded or loading, and returns whether it did. A failed
    /// load raises `ModelLoadFailed` (see [`load_model`](Self::load_model)).
    /// With no model selected it does nothing and returns `false`; the caller
    /// raises [`raise_no_model_selected`](Self::raise_no_model_selected).
    pub fn initiate_model_load(&self) -> bool {
        let Some(selected_model) = self.settings.get().model.filter(|m| !m.is_empty()) else {
            return false;
        };
        let mut is_loading = self.is_loading.lock().unwrap();
        if *is_loading {
            return false;
        }

        let reload_pending = self.reload_model_on_next_use.load(Ordering::Acquire);
        if !reload_pending && self.is_model_loaded() {
            return false;
        }

        *is_loading = true;
        let self_clone = self.clone();
        thread::spawn(move || {
            if reload_pending {
                self_clone
                    .reload_model_on_next_use
                    .store(false, Ordering::Release);
            }
            if let Err(e) = self_clone.load_model(&selected_model) {
                error!("Failed to load model {}: {}", selected_model, e);
            }
            let mut is_loading = self_clone.is_loading.lock().unwrap();
            *is_loading = false;
            self_clone.loading_condvar.notify_all();
        });
        true
    }

    /// Raise `ModelLoadFailed` for a model that can't be used before any load
    /// was attempted (e.g. its file is gone).
    pub fn raise_model_load_failed(&self, model_id: &str, error: &anyhow::Error) {
        self.host.notice(model_load_notice(model_id, error));
    }

    /// The selection is empty (its files were gone at startup), so there is
    /// nothing to load.
    pub fn raise_no_model_selected(&self) {
        self.host.notice(Notice::new(NoticeCode::NoModelSelected));
    }

    /// The id of the loaded model, if any.
    pub fn get_current_model(&self) -> Option<String> {
        let current_model = self.current_model_id.lock().unwrap();
        current_model.clone()
    }

    /// The compute backend the currently-loaded engine is bound to, for
    /// diagnostics (e.g. confirming `--device-index` actually bound a GPU rather
    /// than falling back to CPU/auto); `None` when no model is loaded.
    pub fn current_backend(&self) -> Option<String> {
        self.engine.loaded().map(|info| info.backend)
    }

    /// Whether a file job is queued or running, which holds the model.
    pub fn job_active(&self) -> bool {
        self.job_active.load(Ordering::Acquire)
    }

    /// Mark a file job as queued/running (holds the model) or finished.
    pub fn set_job_active(&self, active: bool) {
        self.job_active.store(active, Ordering::Release);
    }

    /// Refuses a model switch, unload or delete while a file job holds the
    /// model.
    pub fn ensure_model_unlocked(&self) -> std::result::Result<(), String> {
        if self.job_active() {
            return Err("The model can't change while a file is transcribing".to_string());
        }
        Ok(())
    }

    /// Whether a live streaming run is currently in flight.
    pub fn is_streaming(&self) -> bool {
        self.stream_active.load(Ordering::Acquire)
    }

    /// Shared handle to the stream router, given to the audio recorder so it
    /// feeds real-time frames straight to the live decode.
    pub fn stream_router(&self) -> Arc<StreamRouter> {
        Arc::clone(&self.router)
    }

    /// Begin a recording's live decode on the held engine's session. Audio
    /// frames pushed via [`StreamRouter::feed`] (captured directly by the
    /// audio recorder) are streamed, with preview text emitted as
    /// [`CoreEvent::LiveText`], or cut into long-form chunks decoded as the
    /// recording goes; [`policy::live_decode`] picks which.
    ///
    /// Non-blocking: spawns a worker that waits for any in-progress model load,
    /// then begins the live decode the loaded model calls for. With none, the
    /// worker idles until finalize/cancel and reports `None` so the caller
    /// falls back to batch transcription. Frames sent before the decode begins
    /// queue on the channel and are not lost.
    pub fn start_stream(&self) {
        if self.router.is_open() || self.active_stream_worker.load(Ordering::Acquire) != 0 {
            warn!("start_stream called while a stream worker is already active");
            return;
        }
        let worker_id = self.next_stream_worker_id.fetch_add(1, Ordering::Relaxed);
        if self
            .active_stream_worker
            .compare_exchange(0, worker_id, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            warn!("start_stream lost a race with another stream worker");
            return;
        }
        let (rx, cancelled) = self.router.open();
        self.stream_active.store(false, Ordering::Release);

        let manager = self.clone();
        thread::spawn(move || manager.run_stream_worker(rx, cancelled, worker_id));
    }

    fn run_stream_worker(
        &self,
        rx: mpsc::Receiver<StreamCmd>,
        cancelled: Arc<AtomicBool>,
        worker_id: u64,
    ) {
        let _worker = StreamWorkerGuard {
            worker_id,
            active_stream_worker: Arc::clone(&self.active_stream_worker),
            stream_active: Arc::clone(&self.stream_active),
        };

        // Wait for any in-progress model load to finish (start_stream races the
        // background load kicked off when recording starts).
        self.wait_for_load();

        let model_id = self.get_current_model().unwrap_or_default();

        // The loaded model (not the ModelManager copy) is the source of truth
        // for run-path capabilities.
        let Some(info) = self.engine.loaded() else {
            info!(
                "Live preview: model '{}' is not a loaded transcription model; \
                 streaming is unavailable, using batch transcription",
                model_id
            );
            self.router.clear();
            drain_until_finalize(rx);
            return;
        };
        let caps = &info.capabilities;
        info!(
            "Live preview: model '{}' arch='{}' variant='{}' supports_streaming={} \
             supports_translate={} languages={:?}",
            model_id,
            info.arch,
            info.variant,
            caps.supports_streaming,
            caps.supports_translate,
            caps.languages,
        );
        let mode = live_decode(ModelTraits::of(&info), LONG_FORM_CHUNKING);
        let Some(mut session) = LiveSession::begin(self, mode, &info, &model_id) else {
            // Nothing to decode live: the recording is transcribed in batch.
            self.router.clear();
            drain_until_finalize(rx);
            return;
        };
        self.touch_activity();

        loop {
            let cmd = match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {
                    session.idle();
                    rx.recv().ok()
                }
                cmd => cmd.ok(),
            };
            let Some(cmd) = cmd else {
                break;
            };
            match cmd {
                StreamCmd::Feed(pcm) => {
                    // Audio queued ahead of a cancel is dropped, not decoded.
                    if cancelled.load(Ordering::Acquire) {
                        continue;
                    }
                    self.touch_activity();
                    session.feed(pcm);
                }
                StreamCmd::Finalize { reply, samples } => {
                    let _ = reply.send(session.finish(samples));
                    return;
                }
                // Dropping the session resets the worker's stream.
                StreamCmd::Cancel => return,
            }
        }
        // The channel closed without finalize/cancel; dropping the session
        // resets the worker's stream. `_worker` drops after, clearing this
        // worker's flags.
    }

    /// Blocks while a model load is in progress.
    fn wait_for_load(&self) {
        let mut is_loading = self.is_loading.lock().unwrap();
        while *is_loading {
            is_loading = self.loading_condvar.wait(is_loading).unwrap();
        }
    }

    /// Flush the live decode (a stream, or chunks decoded while recording)
    /// and return what it produced. `recorded_samples` is the length of the
    /// whole recording: a chunked decode that saw less reports no result.
    ///
    /// `Ok(None)` means no usable live result exists and the caller should
    /// fall back to batch transcription. `Err` means the transcription was
    /// cancelled. There is no timeout here: waiting behind a model load is a
    /// queue position, not a failure (#1841), and the engine bounds the
    /// finalize itself by the audio it still has to decode.
    fn finalize_live(&self, recorded_samples: usize) -> Result<Option<RunOutcome>> {
        let Some(route) = self.router.take() else {
            return Ok(None);
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        let finalize = StreamCmd::Finalize {
            reply: reply_tx,
            samples: recorded_samples,
        };
        if route.tx.send(finalize).is_err() {
            return Ok(None);
        }
        match reply_rx.recv() {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Ok(None),
        }
    }

    /// Abandon any live decode without producing text (e.g. on cancel). A
    /// chunk already decoding finishes; audio queued behind it is dropped.
    pub fn cancel_stream(&self) {
        if let Some(route) = self.router.take() {
            route.cancelled.store(true, Ordering::Release);
            let _ = route.tx.send(StreamCmd::Cancel);
        }
        self.stream_active.store(false, Ordering::Release);
    }

    /// Stop the transcription in progress (a batch run or stream finalize),
    /// and any queued behind it, for an explicit user cancel. The worker doing
    /// it is stopped; the model stays loaded and the next use starts a fresh
    /// worker for it.
    pub fn cancel_transcription(&self) {
        self.engine.cancel();
    }

    /// Transcribe a whole clip in batch (16 kHz mono) and return the raw
    /// model text.
    pub fn transcribe(&self, audio: Vec<f32>) -> Result<String> {
        Ok(self.complete(Instant::now(), audio, None)?.text)
    }

    /// Transcribe a finished recording: what its live decode produced, or a
    /// batch run of the whole recording when there is no live result. A
    /// cancel is an error, so it never starts a batch run.
    pub fn transcribe_recording(&self, samples: Vec<f32>) -> Result<Transcription> {
        let started = Instant::now();
        let live = self.finalize_live(samples.len())?;
        self.complete(started, samples, live)
    }

    /// The final text of one transcription, from its live result or else a
    /// batch run of `audio`. Every transcription finishes here.
    fn complete(
        &self,
        started: Instant,
        audio: Vec<f32>,
        live: Option<RunOutcome>,
    ) -> Result<Transcription> {
        #[cfg(debug_assertions)]
        if std::env::var("MEDICT_FORCE_TRANSCRIPTION_FAILURE").is_ok() {
            return Err(anyhow::anyhow!(
                "Simulated transcription failure (MEDICT_FORCE_TRANSCRIPTION_FAILURE)"
            ));
        }

        let audio_len = audio.len();
        debug!("Audio vector length: {}", audio_len);
        if audio.is_empty() {
            debug!("Empty audio vector");
            return Ok(Transcription {
                text: String::new(),
                language: None,
                words: Vec::new(),
            });
        }

        let outcome = match live {
            Some(outcome) => outcome,
            None => self.decode_batch(audio)?,
        };
        let language = outcome
            .setup
            .spoken_language(outcome.model_detected_language.as_deref());
        let final_result = outcome.text;

        // Real-time factor. Input PCM is 16 kHz mono, so audio length in seconds
        // is samples / 16000. `speedup` is audio_secs / elapsed_secs — e.g. 4.00x
        // means transcribed 4x faster than real time
        let elapsed_secs = started.elapsed().as_secs_f64();
        let audio_secs = audio_len as f64 / 16_000.0;
        let speedup = real_time_factor(audio_secs, elapsed_secs);
        info!(
            "Transcription completed in {:.2}s for {:.2}s of audio ({:.2}x real-time)",
            elapsed_secs, audio_secs, speedup
        );

        if final_result.trim().is_empty() {
            info!("Transcription result is empty");
        } else {
            info!("Transcription result: {}", redact_text(&final_result));
        }

        Ok(Transcription {
            text: final_result,
            language,
            words: outcome.words,
        })
    }

    /// Decode a whole clip with the loaded model, loading it first if a load
    /// is under way.
    fn decode_batch(&self, audio: Vec<f32>) -> Result<RunOutcome> {
        // A cancel from here on (during the model-load wait or chunk planning
        // included) stops every run of this transcription.
        let mark = self.engine.cancel_mark();
        self.touch_activity();
        let batch = self.batch_context()?;
        self.transcribe_cpp(mark, batch, audio)
    }

    /// Waits out any model load, then reads what a batch transcription runs
    /// with: the loaded model, the chunking settings, and the run setup.
    fn batch_context(&self) -> Result<BatchContext> {
        self.wait_for_load();
        let Some(info) = self.engine.loaded() else {
            return Err(anyhow::anyhow!("Model is not loaded for transcription."));
        };

        let settings = self.settings.get();
        // Validate against the model that's actually loaded (which can differ
        // from settings.model when a caller loaded a specific model), not the
        // persisted selection.
        let active_model = self
            .get_current_model()
            .or_else(|| settings.model.clone())
            .unwrap_or_default();
        let setup = self.setup_for(&info, &settings);
        Ok(BatchContext {
            info,
            settings,
            active_model,
            setup,
        })
    }

    /// The run setup for the loaded model: the active profile's language and
    /// prompt, gated against what the model advertises.
    fn setup_for(&self, info: &LoadedInfo, settings: &Settings) -> RunSetup {
        let profile = active_profile(settings, &self.profiles);
        let choice = LanguageChoice::resolve(settings, profile.as_ref());
        let accepts = Accepts::new(&info.arch, info.supports_vocabulary);
        let model = self
            .get_current_model()
            .or_else(|| settings.model.clone())
            .unwrap_or_default();
        let prompt = profile
            .as_ref()
            .map(|p| EnginePrompt::resolve(p, &settings.prompts, &model, accepts))
            .unwrap_or_default();
        info!("Transcription language: {:?}", choice);
        let mut setup = run_setup(info, &choice, prompt);
        if let Some(profile) = &profile {
            ask_for_format(&mut setup.run_options, profile);
        }
        setup
    }

    /// A fresh VAD-backed chunker with the user's chunking settings.
    fn chunker(&self, settings: &Settings) -> chunking::Chunker {
        // The VAD is only loaded if the audio turns out long enough to cut.
        let host = self.host.clone();
        chunking::Chunker::new(
            Box::new(move || {
                crate::audio::create_detector(crate::audio::DEFAULT_VAD_BACKEND, &host)
            }),
            settings.chunking,
        )
    }

    fn transcribe_cpp(
        &self,
        mark: CancelMark,
        batch: BatchContext,
        audio: Vec<f32>,
    ) -> Result<RunOutcome> {
        let BatchContext {
            info,
            settings,
            active_model,
            setup,
        } = batch;
        // `mark` covers every chunk, so a cancel between two stops the rest.
        // A failed chunk fails the whole transcription.
        let (transcripts, setup) = match batch_decode(ModelTraits::of(&info), LONG_FORM_CHUNKING) {
            BatchDecode::Chunked => {
                ChunkedDecode::decode_clip(self, mark, setup, &settings, audio, &active_model)
                    .map_err(engine_error)?
            }
            BatchDecode::Whole => {
                let len = audio.len();
                let mut transcript = self
                    .run_batch(mark, audio, &setup.run_options, &active_model)
                    .map_err(engine_error)?;
                place_words(&mut transcript, 0, len);
                (vec![transcript], setup)
            }
        };
        let words = word_timings(&transcripts);
        let (text, model_detected_language) = join_chunks(transcripts);
        Ok(RunOutcome {
            setup,
            text,
            model_detected_language,
            words,
        })
    }

    /// One batch run of a transcription that began at `mark`, so a cancel
    /// since then stops it. Keeps the idle watcher from unloading the model
    /// between the runs of a chunked transcription.
    fn run_batch(
        &self,
        mark: CancelMark,
        pcm: Vec<f32>,
        run_options: &RunOptions,
        active_model: &str,
    ) -> Result<Transcript, EngineError> {
        self.touch_activity();
        self.engine
            .transcribe_since(mark, pcm, run_options.clone())
            .inspect_err(|e| {
                if !matches!(e, EngineError::Cancelled) {
                    self.forget_model_if_engine_dropped(active_model, &e.to_string());
                }
            })
            .map(|mut transcript| {
                if echoes_vocabulary(&transcript.text, &run_options.vocabulary) {
                    info!("The model returned the custom words, not speech; dropping them");
                    transcript.text.clear();
                    transcript.words.clear();
                }
                transcript
            })
    }
}

/// The `ModelLoadFailed` notice for `model_id`; detail is the id and error.
pub fn model_load_notice(model_id: &str, error: &anyhow::Error) -> Notice {
    Notice::new(NoticeCode::ModelLoadFailed).with_detail(format!("{model_id}: {error}"))
}

/// What a batch transcription runs with, read once before its first run.
struct BatchContext {
    info: LoadedInfo,
    settings: Settings,
    active_model: String,
    setup: RunSetup,
}

/// A finished transcription.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcription {
    /// Raw model text (no cleanup).
    pub text: String,
    /// The language the model was told, or else the one it reported; `None`
    /// when neither is known (or there was no audio).
    pub language: Option<String>,
    /// Word times on the recording's clock; one row per chunk when the
    /// model gave none (see [`WordTiming`]). Empty for background jobs.
    pub words: Vec<WordTiming>,
}

/// What one transcription decoded (live or in batch), with how its runs were
/// set up. Opaque outside this module; it travels through the
/// [`StreamRouter`]'s finalize reply.
pub struct RunOutcome {
    setup: RunSetup,
    text: String,
    /// The language the model itself detected, if it reported one.
    model_detected_language: Option<String>,
    /// Word times on the recording's clock.
    words: Vec<WordTiming>,
}

/// How every run of one transcription (each chunk, or a whole clip) is
/// configured on the loaded model.
struct RunSetup {
    run_options: RunOptions,
    /// The language hint the runs were actually given, if any.
    applied_language_hint: Option<String>,
}

impl RunSetup {
    /// The language the runs were in: the hint they were given, or else the
    /// one the model reported (if any).
    fn spoken_language(&self, model_detected_language: Option<&str>) -> Option<String> {
        self.applied_language_hint.clone().or_else(|| {
            model_detected_language
                .filter(|language| !language.is_empty() && *language != "auto")
                .map(str::to_string)
        })
    }
}

/// The language to ask a model of `arch` for. TinyASR doesn't detect it and
/// writes nothing for speech in another one, so "auto" is Spanish there, as in
/// the text format.
fn language_intent<'a>(arch: &str, choice: &'a LanguageChoice) -> &'a str {
    match choice {
        LanguageChoice::Auto if arch == "tinyasr" => "es",
        choice => choice.intent(),
    }
}

/// The loaded model's live capabilities (cheap GGUF-metadata reads) are the
/// source of truth, not the ModelManager copy; translate is gated on what the
/// model advertises.
fn run_setup(info: &LoadedInfo, choice: &LanguageChoice, prompt: EnginePrompt) -> RunSetup {
    let model_supports_translate = info.capabilities.supports_translate;
    let languages = &info.capabilities.languages;
    debug!(
        "transcription model on '{}': initial_prompt={}, vocabulary={}, translate={}, languages={:?}",
        info.backend,
        info.supports_initial_prompt,
        info.supports_vocabulary,
        model_supports_translate,
        languages
    );

    let run_plan = transcribe_cpp_run_plan(
        TRANSLATE_TO_ENGLISH,
        language_intent(&info.arch, choice),
        languages,
        model_supports_translate,
    );
    let applied_language_hint = run_plan.language.clone();
    if let (None, LanguageChoice::Fixed(chosen)) = (&applied_language_hint, choice) {
        warn!(
            "Language '{}' isn't one the loaded model advertises ({:?}); it runs without a language",
            chosen, languages
        );
    }

    let run_options = RunOptions {
        task: if prompt.instruction.is_some() {
            Task::Instruct
        } else {
            run_plan.task
        },
        // Word times for the dictation store (spec §4.5), when the model has
        // them; otherwise the default (the richest it has).
        timestamps: word_timestamps(info.capabilities.max_timestamp_kind),
        language: run_plan.language,
        target_language: run_plan.target_language,
        vocabulary: prompt.vocabulary,
        prompt: prompt.instruction.or(prompt.context),
        ..Default::default()
    };

    debug!(
        "transcribe-cpp run: task={:?}, language={:?}, vocabulary_terms={}, prompt={}",
        run_options.task,
        run_options.language,
        run_options.vocabulary.len(),
        run_options.prompt.is_some()
    );

    RunSetup {
        run_options,
        applied_language_hint,
    }
}

/// Asks the model for the text format of `profile`. Families that can't switch
/// something ignore it, and the text pipeline does that part alone.
fn ask_for_format(options: &mut RunOptions, profile: &Profile) {
    options.pnc = match profile.punctuation {
        PunctuationMode::Dictated => Pnc::Off,
        PunctuationMode::Auto | PunctuationMode::Hybrid => Pnc::On,
    };
    options.itn = match profile.numbers {
        // Not `On`: every model that writes digits well does so by default, and
        // Fun-ASR Nano answers a request for them in capitals.
        NumberStyle::Digits | NumberStyle::Keep => Itn::Default,
        NumberStyle::Words => Itn::Off,
    };
    options.transcript_style = if profile.remove_fillers {
        TranscriptStyle::Clean
    } else {
        TranscriptStyle::Verbatim
    };
}

/// A batch run's error: a cancel stays recognisable as one.
fn engine_error(e: EngineError) -> anyhow::Error {
    match e {
        EngineError::Cancelled => EngineError::Cancelled.into(),
        e => anyhow::anyhow!("transcribe-cpp transcription failed: {}", e),
    }
}

/// One transcription's text from its chunks, in order, and the model's
/// detected language (Whisper's audio-based LID, auto mode only; `None` when a
/// language hint was passed). Chunks that disagree leave it unknown. One
/// transcript goes through the same join (trimmed), so the final text always
/// matches the live `committed` text, which is that join too.
fn join_chunks(transcripts: Vec<Transcript>) -> (String, Option<String>) {
    let language = agreed_language(&transcripts);
    let text = chunking::join_transcripts(
        &transcripts
            .iter()
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>(),
    );
    (text, language)
}

/// Word timestamps when the model can give them (asking for finer times
/// than it supports fails the run), else the engine's default.
fn word_timestamps(max: TimestampKind) -> TimestampKind {
    match max {
        TimestampKind::Word | TimestampKind::Token => TimestampKind::Word,
        _ => TimestampKind::default(),
    }
}

const fn samples_ms(samples: usize) -> i64 {
    (samples as i64) * 1000 / 16_000
}

/// Moves a chunk's word times onto the recording's clock: the chunk starts
/// `start` samples into the recording and is `len` samples long (§4.5). A
/// chunk with text but no word times gets one row spanning the chunk.
fn place_words(transcript: &mut Transcript, start: usize, len: usize) {
    let text = transcript.text.trim();
    if transcript.words.is_empty() && !text.is_empty() {
        transcript.words.push(Word {
            t0_ms: 0,
            t1_ms: samples_ms(len),
            text: text.to_string(),
            ..Word::default()
        });
    }
    let offset = samples_ms(start);
    for word in &mut transcript.words {
        word.t0_ms += offset;
        word.t1_ms += offset;
    }
}

/// Every chunk's words in order (already placed by [`place_words`]), with
/// the mean probability of each word's tokens.
fn word_timings(transcripts: &[Transcript]) -> Vec<WordTiming> {
    transcripts
        .iter()
        .flat_map(|t| {
            t.words.iter().filter_map(move |w| {
                let text = w.text.trim();
                if text.is_empty() {
                    return None;
                }
                let first = usize::try_from(w.first_token).unwrap_or(0);
                let count = usize::try_from(w.n_tokens).unwrap_or(0);
                let ps: Vec<f32> = t
                    .tokens
                    .iter()
                    .skip(first)
                    .take(count)
                    .map(|tok| tok.p)
                    .filter(|p| p.is_finite())
                    .collect();
                let p = (!ps.is_empty()).then(|| ps.iter().sum::<f32>() / ps.len() as f32);
                Some(WordTiming {
                    text: text.to_string(),
                    t0_ms: w.t0_ms,
                    t1_ms: w.t1_ms,
                    p,
                })
            })
        })
        .collect()
}

/// The language every chunk's model reported, if they all agree.
fn agreed_language(transcripts: &[Transcript]) -> Option<String> {
    let mut detected = transcripts.iter().map(|t| t.language.clone());
    detected
        .next()
        .flatten()
        .filter(|first| detected.all(|language| language.as_ref() == Some(first)))
}

fn emit_stream_text(host: &Host, committed: &str, tentative: &str) {
    host.emit(CoreEvent::LiveText {
        committed: committed.to_string(),
        tentative: tentative.to_string(),
    });
}

fn lock_perf(perf: &Mutex<StreamPerf>) -> MutexGuard<'_, StreamPerf> {
    perf.lock().unwrap_or_else(|e| e.into_inner())
}

struct StreamPerf {
    feed_count: u64,
    emit_count: u64,
    streamed_samples: u64,
    stream_compute_elapsed: Duration,
    last_log: Instant,
    latest_revision: i32,
    latest_input_received_ms: i64,
    latest_audio_committed_ms: i64,
    latest_buffered_ms: i64,
}

impl StreamPerf {
    fn new() -> Self {
        Self {
            feed_count: 0,
            emit_count: 0,
            streamed_samples: 0,
            stream_compute_elapsed: Duration::ZERO,
            last_log: Instant::now(),
            latest_revision: 0,
            latest_input_received_ms: 0,
            latest_audio_committed_ms: 0,
            latest_buffered_ms: 0,
        }
    }

    fn record_feed(&mut self, samples: usize) {
        self.feed_count += 1;
        self.streamed_samples += samples as u64;
    }

    fn record_compute(&mut self, elapsed: Duration) {
        self.stream_compute_elapsed += elapsed;
    }

    fn record_update(&mut self, update: &transcribe_cpp_types::StreamUpdate) {
        self.latest_revision = update.revision;
        self.latest_input_received_ms = update.input_received_ms;
        self.latest_audio_committed_ms = update.audio_committed_ms;
        self.latest_buffered_ms = update.buffered_ms;
    }

    fn record_emit(&mut self) {
        self.emit_count += 1;
    }

    fn maybe_log(&mut self) {
        if self.last_log.elapsed() < STREAM_PERF_LOG_INTERVAL {
            return;
        }

        let audio_secs = self.audio_secs();
        let compute_secs = self.compute_secs();
        debug!(
            "Live preview perf: {:.2}s streamed audio, {:.2}s model compute ({:.2}x real-time), \
             input_received={:.2}s, committed_audio={:.2}s, buffered={}ms, revision={}, \
             {} frames fed, {} updates emitted",
            audio_secs,
            compute_secs,
            real_time_factor(audio_secs, compute_secs),
            self.latest_input_received_ms as f64 / 1000.0,
            self.latest_audio_committed_ms as f64 / 1000.0,
            self.latest_buffered_ms,
            self.latest_revision,
            self.feed_count,
            self.emit_count,
        );
        self.last_log = Instant::now();
    }

    fn log_finalized(&self, chars: usize) {
        let audio_secs = self.audio_secs();
        let compute_secs = self.compute_secs();
        info!(
            "Live preview finalized in {:.2}s model compute for {:.2}s streamed audio ({:.2}x real-time): \
             input_received={:.2}s, committed_audio={:.2}s, buffered={}ms, revision={}, \
             {} frames fed, {} updates emitted, {} chars",
            compute_secs,
            audio_secs,
            real_time_factor(audio_secs, compute_secs),
            self.latest_input_received_ms as f64 / 1000.0,
            self.latest_audio_committed_ms as f64 / 1000.0,
            self.latest_buffered_ms,
            self.latest_revision,
            self.feed_count,
            self.emit_count,
            chars
        );
    }

    fn audio_secs(&self) -> f64 {
        self.streamed_samples as f64 / 16_000.0
    }

    fn compute_secs(&self) -> f64 {
        self.stream_compute_elapsed.as_secs_f64()
    }
}

fn real_time_factor(audio_secs: f64, compute_secs: f64) -> f64 {
    if compute_secs > 0.0 {
        audio_secs / compute_secs
    } else {
        0.0
    }
}

/// Whether `text` is the custom words read back instead of a transcript. A
/// model that takes them as a prompt can answer audio with no speech in it by
/// repeating the list, or the end of it, in order.
fn echoes_vocabulary(text: &str, vocabulary: &[String]) -> bool {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let said = words(text);
    // Walk the text once, finding the custom words in the order of the list.
    let (mut at, mut found, mut covered) = (0, 0, 0);
    for term in vocabulary.iter().map(|term| words(term)) {
        if term.is_empty() {
            continue;
        }
        if let Some(offset) = said[at..].windows(term.len()).position(|w| w == term) {
            at += offset + term.len();
            found += 1;
            covered += term.len();
        }
    }
    // A sentence that uses a few custom words is speech. Three or more of
    // them in list order, with next to nothing else, is the list.
    found >= 3 && covered * 4 >= said.len() * 3
}

struct TranscribeCppRunPlan {
    task: Task,
    language: Option<String>,
    target_language: Option<String>,
}

/// Build the transcribe-cpp language/task options shared by batch and live
/// streaming paths.
fn transcribe_cpp_run_plan(
    translate_to_english: bool,
    effective_language: &str,
    model_languages: &[String],
    model_supports_translate: bool,
) -> TranscribeCppRunPlan {
    let requested_language = match effective_language {
        "auto" => None,
        other => Some(other.to_string()),
    };
    // Only pass a language the loaded model actually advertises (per
    // capabilities().languages); otherwise auto-detect rather than failing with
    // UNSUPPORTED_LANGUAGE. Language-agnostic models report an empty list, so
    // they always stay on auto.
    let language = requested_language.filter(|lang| model_languages.iter().any(|l| l == lang));
    let (task, target_language) = cpp_translation_task(
        translate_to_english,
        model_supports_translate,
        language.as_deref(),
    );

    TranscribeCppRunPlan {
        task,
        language,
        target_language,
    }
}

/// Decide a transcribe-cpp run's task + translation target.
///
/// "Translate to English" only fires where the model advertises translation.
/// transcribe-cpp requires an explicit `target_language`: a null target
/// defaults to the *source*. An English source is skipped entirely — en→en is
/// not a real translation.
///
/// Returns `(task, target_language)` ready to drop into `RunOptions`.
fn cpp_translation_task(
    translate_to_english: bool,
    model_supports_translate: bool,
    source_language: Option<&str>,
) -> (Task, Option<String>) {
    let translate_to_en =
        translate_to_english && model_supports_translate && source_language != Some("en");
    if translate_to_en {
        (Task::Translate, Some("en".to_string()))
    } else {
        (Task::Transcribe, None)
    }
}

/// Drain a stream command channel, ignoring fed audio, until the caller
/// finalizes or cancels. Used when streaming can't actually run (model not
/// loaded / not streaming-capable) so the finalize handshake still completes
/// and the caller falls back to batch transcription.
fn drain_until_finalize(rx: mpsc::Receiver<StreamCmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            StreamCmd::Feed(_) => {}
            StreamCmd::Finalize { reply, .. } => {
                let _ = reply.send(Ok(None));
                break;
            }
            StreamCmd::Cancel => break,
        }
    }
}

/// Log the compute devices transcribe-cpp registers.
///
/// Devices are listed by a transcription worker process, so GPU driver
/// initialization never runs in the app process. Listing opens the GPU, which
/// on macOS may compile ggml's Metal library on first launch, so call this
/// from a background thread instead of the startup path.
pub fn report_compute_devices(tm: &TranscriptionManager) {
    if transcribe_gpu_disabled_for_host() {
        warn!(
            "Windows x64 build is running under emulation on an ARM64 host; \
             disabling transcribe.cpp GPU acceleration and using CPU"
        );
    }
    match transcribe_compute_devices(&tm.engine) {
        Ok(devices) => info!(
            "transcribe-cpp initialized with {} compute device(s): [{}]",
            devices.len(),
            devices
                .iter()
                .map(|d| format!("{} ({})", d.name, d.kind))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Err(e) => warn!("transcribe-cpp compute devices are unavailable: {}", e),
    }
}

/// Human-readable list of the transcribe-cpp compute devices, for a
/// `--list-devices` flag. The reported `index` is the value to pass to
/// [`TranscriptionManager::load_model_with_device`]. Errors if the devices
/// could not be listed.
pub fn describe_compute_devices(tm: &TranscriptionManager) -> Result<Vec<String>> {
    Ok(transcribe_compute_devices(&tm.engine)?
        .into_iter()
        .map(|d| {
            let idx = d
                .index
                .map(|i| i.to_string())
                .unwrap_or_else(|| "-".to_string());
            let vram_mb = d.memory_total / (1024 * 1024);
            format!(
                "index={} kind={} name={} vram={}MB",
                idx,
                d.kind,
                d.label(),
                vram_mb
            )
        })
        .collect())
}

/// Map the accelerator to a transcribe-cpp [`Backend`].
///
/// `Auto` lets the library pick the best device (with CPU fallback), while
/// `Cpu` forces strict CPU. An emulated x64 process on Windows ARM64 forces
/// strict CPU for every setting.
fn select_transcribe_backend(setting: TranscribeAccelerator) -> Backend {
    select_transcribe_backend_for_host(setting, transcribe_gpu_disabled_for_host())
}

fn select_transcribe_backend_for_host(
    setting: TranscribeAccelerator,
    gpu_disabled: bool,
) -> Backend {
    match effective_transcribe_accelerator(setting, gpu_disabled) {
        TranscribeAccelerator::Cpu => Backend::Cpu,
        TranscribeAccelerator::Auto | TranscribeAccelerator::Gpu => Backend::Auto,
    }
}

/// Resolve a pinned GPU choice to the device key the worker should load on.
/// The worker falls back to automatic selection if that device is gone.
fn resolve_gpu_device(setting: TranscribeAccelerator, gpu_device: Option<&str>) -> Option<String> {
    if transcribe_gpu_disabled_for_host() || setting != TranscribeAccelerator::Gpu {
        return None;
    }
    gpu_device.map(str::to_string)
}

fn effective_transcribe_accelerator(
    setting: TranscribeAccelerator,
    gpu_disabled: bool,
) -> TranscribeAccelerator {
    if gpu_disabled {
        TranscribeAccelerator::Cpu
    } else {
        setting
    }
}

/// The compute devices the latest worker listed. On a host without GPU
/// access every worker is CPU-only, so it lists no GPU.
fn transcribe_compute_devices(engine: &EngineSupervisor) -> Result<Vec<DeviceInfo>> {
    engine
        .devices()
        .ok_or_else(|| anyhow::anyhow!("compute devices could not be listed (see the log for why)"))
}

/// Whether this host must not use the transcribe.cpp GPU path: the x64
/// Windows build running under emulation on Windows ARM64. Construct the
/// engine with `EngineSupervisor::new(!transcribe_gpu_disabled_for_host())`.
/// Fail-open: a native x64 host, an older Windows without
/// `IsWow64Process2`, or any API error keeps the GPU path.
pub fn transcribe_gpu_disabled_for_host() -> bool {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        use std::sync::OnceLock;

        static DETECTED: OnceLock<bool> = OnceLock::new();
        *DETECTED.get_or_init(|| native_machine_is_arm64(native_windows_machine()))
    }

    #[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
    {
        false
    }
}

#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;

#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
fn native_machine_is_arm64(native_machine: Option<u16>) -> bool {
    native_machine == Some(IMAGE_FILE_MACHINE_ARM64)
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
fn native_windows_machine() -> Option<u16> {
    use windows::core::{s, w, BOOL};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::Threading::GetCurrentProcess;

    type IsWow64Process2 = unsafe extern "system" fn(HANDLE, *mut u16, *mut u16) -> BOOL;

    // Resolve IsWow64Process2 dynamically so merely starting Medict never raises
    // the minimum Windows version.
    unsafe {
        let kernel32 = GetModuleHandleW(w!("kernel32.dll")).ok()?;
        let address = GetProcAddress(kernel32, s!("IsWow64Process2"))?;
        // SAFETY: GetProcAddress returned the documented IsWow64Process2 symbol;
        // function pointers have the same representation on supported Windows.
        let is_wow64_process2: IsWow64Process2 = std::mem::transmute(address);
        let mut process_machine = 0u16;
        let mut native_machine = 0u16;
        is_wow64_process2(
            GetCurrentProcess(),
            &mut process_machine,
            &mut native_machine,
        )
        .as_bool()
        .then_some(native_machine)
    }
}

impl Drop for TranscriptionManager {
    fn drop(&mut self) {
        // Skip shutdown unless this is the very last clone. TranscriptionManager
        // is cloned by initiate_model_load() and the watcher thread — those
        // clones dropping must not kill the watcher. The watcher thread holds
        // its own clone, so current_model_id's strong_count is always >= 2 while
        // the watcher is alive. (current_model_id is only ever cloned along with
        // the manager; shutdown_signal is not, since the watcher also holds a
        // standalone clone of it.) When it reaches 1, only this instance
        // remains and we can safely shut down.
        if Arc::strong_count(&self.current_model_id) > 1 {
            return;
        }

        // Signal the watcher thread to shutdown
        self.shutdown_signal.store(true, Ordering::Relaxed);

        // Wait for the thread to finish gracefully.
        // Use match instead of unwrap to avoid panicking if the mutex is
        // poisoned — a panic inside Drop calls abort().
        let mut guard = match self.watcher_handle.lock() {
            Ok(g) => g,
            Err(e) => {
                warn!("Recovered poisoned watcher_handle mutex during TranscriptionManager drop — a panic occurred earlier this session");
                e.into_inner()
            }
        };
        if let Some(handle) = guard.take() {
            if let Err(e) = handle.join() {
                warn!("Failed to join idle watcher thread: {:?}", e);
            } else {
                debug!("Idle watcher thread joined successfully");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_is_asked_for_the_format_of_the_profile() {
        let asked = |p: &Profile| {
            let mut options = RunOptions::default();
            ask_for_format(&mut options, p);
            (options.pnc, options.itn, options.transcript_style)
        };
        let mut p = Profile::general();
        assert_eq!(asked(&p), (Pnc::On, Itn::Default, TranscriptStyle::Clean));
        p.punctuation = PunctuationMode::Dictated;
        p.numbers = NumberStyle::Words;
        p.remove_fillers = false;
        assert_eq!(asked(&p), (Pnc::Off, Itn::Off, TranscriptStyle::Verbatim));
    }
    use crate::profiles::PunctuationMode;

    fn languages(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|code| (*code).to_string()).collect()
    }

    fn profile(language: &str) -> Profile {
        Profile {
            id: "p".into(),
            name: "P".into(),
            language: language.into(),
            punctuation: PunctuationMode::Auto,
            numbers: crate::NumberStyle::Keep,
            vocabulary: Vec::new(),
            replacements: Vec::new(),
            ..Profile::general()
        }
    }

    fn settings_with_language(language: &str) -> Settings {
        Settings {
            language: language.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn normal_hosts_preserve_every_transcribe_accelerator_setting() {
        for setting in [
            TranscribeAccelerator::Auto,
            TranscribeAccelerator::Cpu,
            TranscribeAccelerator::Gpu,
        ] {
            assert_eq!(effective_transcribe_accelerator(setting, false), setting);
        }
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAccelerator::Auto, false),
            Backend::Auto
        );
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAccelerator::Cpu, false),
            Backend::Cpu
        );
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAccelerator::Gpu, false),
            Backend::Auto
        );
    }

    #[test]
    fn emulated_x64_on_arm64_forces_every_transcribe_setting_to_cpu() {
        for setting in [
            TranscribeAccelerator::Auto,
            TranscribeAccelerator::Cpu,
            TranscribeAccelerator::Gpu,
        ] {
            assert_eq!(
                effective_transcribe_accelerator(setting, true),
                TranscribeAccelerator::Cpu
            );
            assert_eq!(
                select_transcribe_backend_for_host(setting, true),
                Backend::Cpu
            );
        }
    }

    #[test]
    fn default_accelerator_never_pins_a_device() {
        assert_eq!(
            resolve_gpu_device(TRANSCRIBE_ACCELERATOR, TRANSCRIBE_GPU_DEVICE),
            None
        );
        assert_eq!(
            resolve_gpu_device(TranscribeAccelerator::Auto, Some("gpu-key")),
            None
        );
    }

    #[test]
    fn only_arm64_native_machine_disables_the_gpu() {
        assert!(native_machine_is_arm64(Some(IMAGE_FILE_MACHINE_ARM64)));
        assert!(!native_machine_is_arm64(Some(0x8664)));
        assert!(!native_machine_is_arm64(None));
    }

    #[test]
    fn profile_language_wins_when_it_is_spanish_or_english() {
        let settings = settings_with_language("auto");
        assert_eq!(
            LanguageChoice::resolve(&settings, Some(&profile("es"))),
            LanguageChoice::Fixed("es".into())
        );
        let settings = settings_with_language("es");
        assert_eq!(
            LanguageChoice::resolve(&settings, Some(&profile("en"))),
            LanguageChoice::Fixed("en".into())
        );
    }

    #[test]
    fn other_profile_language_falls_back_to_settings() {
        assert_eq!(
            LanguageChoice::resolve(&settings_with_language("auto"), Some(&profile("auto"))),
            LanguageChoice::Auto
        );
        assert_eq!(
            LanguageChoice::resolve(&settings_with_language("en"), Some(&profile("fr"))),
            LanguageChoice::Fixed("en".into())
        );
    }

    #[test]
    fn no_profile_is_auto() {
        assert_eq!(
            LanguageChoice::resolve(&settings_with_language("es"), None),
            LanguageChoice::Auto
        );
    }

    #[test]
    fn missing_active_profile_uses_the_first_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (host, _rx) = Host::new(crate::host::Paths::in_dir(tmp.path()));
        let profiles = ProfileStore::load(&host);
        let mut english = profile("en");
        english.id = "aaa".into();
        profiles.save(english).unwrap();

        let settings = Settings {
            active_profile: "missing".into(),
            ..Default::default()
        };
        let chosen = active_profile(&settings, &profiles).unwrap();
        assert_eq!(chosen.id, "aaa");

        let settings = Settings {
            active_profile: "general".into(),
            ..Default::default()
        };
        assert_eq!(active_profile(&settings, &profiles).unwrap().id, "general");
    }

    #[test]
    fn auto_choice_sends_no_language() {
        let plan = transcribe_cpp_run_plan(
            false,
            LanguageChoice::Auto.intent(),
            &languages(&["en", "es"]),
            false,
        );
        assert_eq!(plan.language, None);
        let plan = transcribe_cpp_run_plan(
            false,
            LanguageChoice::Fixed("es".into()).intent(),
            &languages(&["en", "es"]),
            false,
        );
        assert_eq!(plan.language.as_deref(), Some("es"));
    }

    #[test]
    fn auto_is_spanish_on_tinyasr_only() {
        let english = LanguageChoice::Fixed("en".into());
        assert_eq!(language_intent("tinyasr", &LanguageChoice::Auto), "es");
        assert_eq!(language_intent("tinyasr", &english), "en");
        assert_eq!(language_intent("whisper", &LanguageChoice::Auto), "auto");
    }

    #[test]
    fn unadvertised_language_is_not_sent() {
        let plan = transcribe_cpp_run_plan(false, "en", &languages(&[]), false);
        assert_eq!(plan.language, None);
    }

    #[test]
    fn transcribe_cpp_run_plan_skips_english_translation() {
        let plan = transcribe_cpp_run_plan(true, "en", &languages(&["en", "es"]), true);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("en"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn transcribe_cpp_run_plan_translates_supported_non_english() {
        let plan = transcribe_cpp_run_plan(true, "es", &languages(&["en", "es"]), true);

        assert!(matches!(plan.task, Task::Translate));
        assert_eq!(plan.language.as_deref(), Some("es"));
        assert_eq!(plan.target_language.as_deref(), Some("en"));
    }

    #[test]
    fn transcribe_cpp_run_plan_requires_model_translation_support() {
        let plan = transcribe_cpp_run_plan(true, "es", &languages(&["en", "es"]), false);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("es"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn translation_is_off_in_medict() {
        let plan =
            transcribe_cpp_run_plan(TRANSLATE_TO_ENGLISH, "es", &languages(&["en", "es"]), true);
        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn spoken_language_prefers_the_applied_hint() {
        let hinted = RunSetup {
            run_options: RunOptions::default(),
            applied_language_hint: Some("es".into()),
        };
        assert_eq!(hinted.spoken_language(Some("en")).as_deref(), Some("es"));
        let auto = RunSetup {
            run_options: RunOptions::default(),
            applied_language_hint: None,
        };
        assert_eq!(auto.spoken_language(Some("en")).as_deref(), Some("en"));
        assert_eq!(auto.spoken_language(Some("auto")), None);
        assert_eq!(auto.spoken_language(Some("")), None);
        assert_eq!(auto.spoken_language(None), None);
    }

    #[test]
    fn custom_words_read_back_are_not_a_transcript() {
        let words = [
            "Medict",
            "Qwen",
            "VRAM",
            "Claude",
            "Opus",
            "Codex",
            "GPT-6.1 Sol",
        ]
        .map(String::from);

        // The shapes Qwen3-ASR returned for recordings of room noise (#2498).
        for echo in [
            "Medict Qwen VRAM Claude Opus Codex GPT-6.1 Sol.",
            "手 Medict Qwen VRAM Claude Opus Codex GPT-6.1 Sol.",
            // Only the end of the list, as with a long one.
            "Claude Opus Codex GPT-6.1 Sol",
            // With a word of its own in front.
            "Ich bin ein Medict Qwen VRAM Claude Opus Codex GPT-6.1 Sol",
        ] {
            assert!(echoes_vocabulary(echo, &words), "{echo}");
        }

        for speech in [
            "",
            "Okay.",
            "I asked Claude to compare Opus and Codex on my Medict fork.",
            // Too few of them to tell from someone saying them.
            "Claude Opus",
            "GPT-6.1 Sol",
            // Not the order of the list.
            "Codex, Opus, Claude",
        ] {
            assert!(!echoes_vocabulary(speech, &words), "{speech}");
        }
        assert!(!echoes_vocabulary("Medict Qwen VRAM", &[]));
    }

    fn transcript(text: &str, language: Option<&str>) -> Transcript {
        Transcript {
            text: text.to_string(),
            language: language.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn one_chunk_is_trimmed_like_the_live_text() {
        let (text, language) = join_chunks(vec![transcript(" Hola. ", Some("es"))]);
        assert_eq!(text, "Hola.");
        assert_eq!(text, chunking::join_transcripts(&[" Hola. "]));
        assert_eq!(language.as_deref(), Some("es"));
    }

    #[test]
    fn chunks_are_joined_and_disagreeing_languages_are_unknown() {
        let (text, language) = join_chunks(vec![
            transcript("Hola.", Some("es")),
            transcript("Adiós.", Some("es")),
        ]);
        assert_eq!(text, chunking::join_transcripts(&["Hola.", "Adiós."]));
        assert_eq!(language.as_deref(), Some("es"));

        let (_, language) = join_chunks(vec![
            transcript("Hola.", Some("es")),
            transcript("Hello.", Some("en")),
        ]);
        assert_eq!(language, None);
    }

    #[test]
    fn load_notice_names_the_model_and_error() {
        let notice = model_load_notice("small", &anyhow::anyhow!("boom"));
        assert_eq!(notice.code, NoticeCode::ModelLoadFailed);
        assert_eq!(notice.detail.as_deref(), Some("small: boom"));
    }
    #[test]
    fn chunk_word_times_are_shifted_onto_the_recording_clock() {
        let word = |text: &str, t0_ms, t1_ms, first_token| Word {
            text: text.to_string(),
            t0_ms,
            t1_ms,
            first_token,
            n_tokens: 1,
            ..Word::default()
        };
        let token = |p| transcribe_cpp_types::Token {
            p,
            ..Default::default()
        };
        let mut first = transcript("hola mundo", None);
        first.words = vec![word("hola", 100, 400, 0), word(" mundo", 500, 900, 1)];
        first.tokens = vec![token(0.5), token(f32::NAN)];
        let mut second = transcript("adiós", None);
        second.words = vec![word("adiós", 200, 600, 0)];
        second.tokens = vec![token(0.75)];
        // A chunk the model gave no word times for: one row for the chunk.
        let third = transcript(" sin marcas ", None);

        let chunks = [
            (first, 0, 32_000),
            (second, 32_000, 16_000),
            (third, 48_000, 8_000),
        ];
        let transcripts: Vec<Transcript> = chunks
            .into_iter()
            .map(|(mut t, start, len)| {
                place_words(&mut t, start, len);
                t
            })
            .collect();
        let words = word_timings(&transcripts);
        let got: Vec<(&str, i64, i64, Option<f32>)> = words
            .iter()
            .map(|w| (w.text.as_str(), w.t0_ms, w.t1_ms, w.p))
            .collect();
        assert_eq!(
            got,
            [
                ("hola", 100, 400, Some(0.5)),
                ("mundo", 500, 900, None),
                ("adiós", 2200, 2600, Some(0.75)),
                ("sin marcas", 3000, 3500, None),
            ]
        );
    }

    #[test]
    fn word_timestamps_only_when_the_model_has_them() {
        assert_eq!(word_timestamps(TimestampKind::Token), TimestampKind::Word);
        assert_eq!(word_timestamps(TimestampKind::Word), TimestampKind::Word);
        assert_eq!(word_timestamps(TimestampKind::Segment), TimestampKind::Auto);
        assert_eq!(word_timestamps(TimestampKind::None), TimestampKind::Auto);
    }
}
