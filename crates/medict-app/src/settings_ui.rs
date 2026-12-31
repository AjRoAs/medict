//! The settings window's behaviour: fills the pages from `Core` and the
//! device monitor, and turns their callbacks into core calls.
//!
//! Threading: Slint callbacks run on the UI thread and never call anything
//! that can block. They queue a job on one ordered worker thread (so quick
//! edits apply in the order made), which calls `Core`; results and errors
//! come back through `slint::invoke_from_event_loop`. Waiting for a shortcut
//! (up to 10 s) has its own thread so it can't hold up the worker.
//!
//! Settings are edited field by field: each control's closure changes only
//! its own field, so concurrent changes (a dictation device switching the
//! microphone, say) are never overwritten.

use crate::settings_bridge::{self as bridge, ChunkField, SettingsData};
use crate::{
    Chip, DeviceRow, DiagByte, DiagLine, DownloadRow, LibraryRow, LoraRow, ModelRow, ProfileRow,
    SettingsError, SettingsState, SettingsWindow, TargetInspection, TrainedRow,
};
use anyhow::Context as _;
use log::{debug, warn};
use medict_core::adapters::{LoraEntry, LoraId};
use medict_core::models::catalog;
use medict_core::store::TrainingCounts;
use medict_core::target::diagnose::{control_type_name, TargetDiagnosis, Verdict};
use medict_core::text::packs;
use medict_core::training::{TrainingPhase, TrainingProgress, TrainingStatus};
use medict_core::{ButtonAction, Core, CoreEvent, Profile, PromptText};
use medict_devices::{DeviceEvent, DeviceMonitor, Led};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

/// How many raw reports the diagnostic list keeps.
const DIAGNOSTIC_LINES: usize = 50;

/// Names of the buttons shown as chips before any press is seen.
const CHIPS: [&str; 12] = [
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

use crate::jobs::Job;

/// What the rest of the app holds. Cheap to clone, usable from any thread.
pub type Handle = Arc<Ctl>;

pub struct Ctl {
    core: Weak<Core>,
    monitor: Weak<DeviceMonitor>,
    diagnostic: Arc<AtomicBool>,
    ui: slint::Weak<SettingsWindow>,
    jobs: Mutex<Sender<Job>>,
    /// Last download fraction (0..1) per model.
    /// The bytes each download has and will have.
    progress: Mutex<HashMap<String, (u64, u64)>>,
    /// Whose LoRAs and training the window shows, and of which model.
    person: Mutex<(String, Option<String>)>,
    /// Last raw report per device, to mark the bytes that changed.
    last_report: Mutex<HashMap<String, Vec<u8>>>,
    /// Raw reports not yet shown, and whether a flush is already planned.
    pending: Mutex<bridge::Coalescer<Report>>,
    flush_planned: AtomicBool,
}

/// State that only the UI thread touches.
struct Ui {
    /// The Models page: what is here, what can be downloaded, the LoRAs of
    /// the model in the drawer and what is being downloaded.
    shelf: Rc<VecModel<LibraryRow>>,
    store: Rc<VecModel<LibraryRow>>,
    detail_loras: Rc<VecModel<LibraryRow>>,
    downloads: Rc<VecModel<DownloadRow>>,
    /// The model in the drawer, once one was opened or closed.
    detail: RefCell<Option<String>>,
    /// What the rows come from, for re-filtering without the core.
    model_data: RefCell<Vec<bridge::ModelRowData>>,
    library: RefCell<Vec<LoraEntry>>,
    model_order: RefCell<Vec<String>>,
    /// The Models page's language filter choices.
    model_languages: Rc<VecModel<SharedString>>,
    /// Reads the download speed while something is downloaded.
    meter: RefCell<(slint::Timer, bridge::SpeedMeter)>,
    profile_rows: Rc<VecModel<ProfileRow>>,
    devices: Rc<VecModel<DeviceRow>>,
    chips: Rc<VecModel<Chip>>,
    button_rows: Rc<VecModel<crate::ButtonRow>>,
    diag: Rc<VecModel<DiagLine>>,
    action_options: Rc<VecModel<SharedString>>,
    /// The active profile, as the page shows it.
    profile: RefCell<Profile>,
    /// The downloaded models of its model list.
    profile_models: RefCell<Vec<String>>,
    /// The saved context texts, for their names.
    contexts: RefCell<Vec<PromptText>>,
    mic_names: RefCell<Vec<String>>,
    mic_chosen: RefCell<String>,
    actions: RefCell<Vec<ButtonAction>>,
    /// `Settings.compute_device` for each entry of the device list.
    compute_devices: RefCell<Vec<String>>,
    /// The LoRA of each row of their list.
    loras: RefCell<Vec<LoraId>>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&Ui) -> R) -> Option<R> {
    UI.with(|u| u.borrow().as_ref().map(f))
}

fn model<T: Clone + 'static>(m: &Rc<VecModel<T>>) -> ModelRc<T> {
    ModelRc::from(Rc::clone(m))
}

/// Sets up the window: models, callbacks and the first fill. Call on the UI
/// thread, after `Core::start` and `DeviceMonitor::start`.
pub fn install(
    window: &SettingsWindow,
    core: Weak<Core>,
    monitor: Weak<DeviceMonitor>,
    diagnostic: Arc<AtomicBool>,
) -> Handle {
    let tx = crate::jobs::spawn_worker("settings-worker");

    let ctl = Arc::new(Ctl {
        core,
        monitor,
        diagnostic,
        ui: window.as_weak(),
        jobs: Mutex::new(tx),
        progress: Mutex::new(HashMap::new()),
        person: Mutex::default(),
        last_report: Mutex::new(HashMap::new()),
        pending: Mutex::new(bridge::Coalescer::new(DIAGNOSTIC_LINES)),
        flush_planned: AtomicBool::new(false),
    });

    let ui = Ui {
        shelf: Rc::default(),
        store: Rc::default(),
        detail_loras: Rc::default(),
        downloads: Rc::default(),
        detail: RefCell::default(),
        model_data: RefCell::default(),
        library: RefCell::default(),
        model_order: RefCell::default(),
        model_languages: Rc::new(VecModel::default()),
        meter: RefCell::default(),
        profile_rows: Rc::new(VecModel::default()),
        devices: Rc::new(VecModel::default()),
        chips: Rc::new(VecModel::from(
            CHIPS
                .iter()
                .map(|n| Chip {
                    name: (*n).into(),
                    down: false,
                    supported: false,
                })
                .collect::<Vec<_>>(),
        )),
        button_rows: Rc::new(VecModel::default()),
        diag: Rc::new(VecModel::default()),
        action_options: Rc::new(VecModel::default()),
        profile: RefCell::new(Profile::general()),
        profile_models: RefCell::default(),
        contexts: RefCell::new(Vec::new()),
        mic_names: RefCell::new(Vec::new()),
        mic_chosen: RefCell::new(String::new()),
        actions: RefCell::new(Vec::new()),
        compute_devices: RefCell::default(),
        loras: RefCell::default(),
    };
    let state = window.global::<SettingsState>();
    state.set_shelf(model(&ui.shelf));
    state.set_store(model(&ui.store));
    state.set_detail_loras(model(&ui.detail_loras));
    state.set_downloads(model(&ui.downloads));
    state.set_model_languages(model(&ui.model_languages));
    state.set_profiles(model(&ui.profile_rows));
    state.set_devices(model(&ui.devices));
    state.set_chips(model(&ui.chips));
    state.set_button_rows(model(&ui.button_rows));
    state.set_diag_lines(model(&ui.diag));
    state.set_action_options(model(&ui.action_options));
    window.set_version(env!("CARGO_PKG_VERSION").into());
    state.set_can_update(medict_core::update::supported());
    UI.with(|u| *u.borrow_mut() = Some(ui));

    connect_general(&ctl, &state);
    connect_models(&ctl, &state);
    connect_profiles(&ctl, &state);
    connect_devices(&ctl, &state);
    connect_advanced(&ctl, &state);
    connect_privacy(&ctl, &state);
    window.window().on_close_requested({
        let ctl = Arc::clone(&ctl);
        move || {
            ctl.stop_diagnostic();
            slint::CloseRequestResponse::HideWindow
        }
    });

    ctl.refresh_all();
    ctl
}

/// The window is about to be shown: re-read what only the OS knows
/// (microphones, start at login) and everything else too.
pub fn on_show(ctl: &Handle) {
    ctl.refresh_all();
    let ctl = Arc::clone(ctl);
    ctl.clone().job(move |c| {
        c.push_microphones();
        c.sync_autostart();
        c.push_training();
        c.push_engine();
    });
}

impl Ctl {
    fn job(self: &Arc<Self>, f: impl FnOnce(&Arc<Ctl>) + Send + 'static) {
        let me = Arc::clone(self);
        let tx = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if tx.send(Box::new(move || f(&me))).is_err() {
            warn!("The settings worker is gone");
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    /// Runs `f` on the UI thread with the window.
    fn on_ui(&self, f: impl FnOnce(&SettingsWindow) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(move |w| f(&w));
    }

    fn fail(&self, kind: SettingsError, err: &anyhow::Error) {
        warn!("Settings action failed ({kind:?}): {err:#}");
        let detail = format!("{err:#}");
        self.on_ui(move |w| {
            let s = w.global::<SettingsState>();
            s.set_error(kind);
            s.set_error_detail(detail.into());
        });
    }

    /// A failed save: show the error and put the controls back.
    fn fail_setting(self: &Arc<Self>, kind: SettingsError, err: &anyhow::Error) {
        self.fail(kind, err);
        self.push_settings();
    }

    /// Changes one settings field on the worker.
    fn change(self: &Arc<Self>, f: impl FnOnce(&mut medict_core::Settings) + Send + 'static) {
        self.job(move |c| {
            let Some(core) = c.core() else { return };
            if let Err(e) = core.update_settings(f) {
                c.fail_setting(SettingsError::Setting, &e);
            }
        });
    }

    pub fn refresh_all(self: &Arc<Self>) {
        self.push_settings();
        self.push_profiles();
        self.push_models();
        self.push_devices();
    }

    // Events from the app's wiring threads.

    pub fn core_event(self: &Arc<Self>, event: &CoreEvent) {
        match event {
            CoreEvent::SettingsChanged => {
                self.push_settings();
                self.push_profiles();
                self.push_models();
                self.follow_person();
            }
            CoreEvent::ProfilesChanged => {
                self.push_profiles();
                self.push_settings();
            }
            CoreEvent::ModelsChanged => {
                self.push_models();
                self.on_ui(|w| {
                    if matches!(w.get_page(), 1 | 2 | 4) {
                        w.global::<SettingsState>().invoke_refresh_engine();
                    }
                });
            }
            CoreEvent::Training(status) => {
                let result = match status {
                    TrainingStatus::Running(p) => {
                        let p = p.clone();
                        self.on_ui(move |w| {
                            let s = w.global::<SettingsState>();
                            s.set_training_result(0);
                            show_training(&s, Some(&p));
                        });
                        return;
                    }
                    TrainingStatus::Finished(adapter) if adapter.enabled => 1,
                    TrainingStatus::Finished(_) => 2,
                    TrainingStatus::Cancelled => 3,
                    TrainingStatus::Failed => 4,
                };
                self.on_ui(move |w| {
                    let s = w.global::<SettingsState>();
                    s.set_training_result(result);
                    show_training(&s, None);
                });
                self.job(|c| c.push_training());
            }
            CoreEvent::DownloadProgress { model, done, total } => {
                let fraction = bridge::download_fraction(*done, *total);
                let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
                let previous = progress.insert(model.clone(), (*done, *total));
                drop(progress);
                let shown = previous.map(|(done, total)| bridge::download_fraction(done, total));
                let step = |f: f32| (f * 200.0) as u32;
                if shown.is_some_and(|p| step(p) == step(fraction)) {
                    return;
                }
                let (ctl, model) = (Arc::clone(self), model.clone());
                self.on_ui(move |w| {
                    with_ui(|ui| show_progress(&ctl, w, ui, &model, fraction));
                });
            }
            _ => {}
        }
    }

    pub fn device_event(self: &Arc<Self>, event: &DeviceEvent) {
        match event {
            DeviceEvent::Connected(info) => {
                let row = device_row(info);
                self.on_ui(move |w| {
                    with_ui(|ui| {
                        remove_device(ui, &row.id);
                        ui.devices.push(row);
                    });
                    if w.get_page() == 3 {
                        w.global::<SettingsState>().invoke_inspect_devices();
                    }
                });
            }
            DeviceEvent::Disconnected(id) => {
                let id = id.clone();
                self.on_ui(move |w| {
                    with_ui(|ui| remove_device(ui, &id));
                    if w.get_page() == 3 {
                        w.global::<SettingsState>().invoke_inspect_devices();
                    }
                });
            }
            DeviceEvent::Button {
                button, pressed, ..
            } => {
                let (name, down) = (button.to_string(), *pressed);
                self.on_ui(move |_| {
                    with_ui(|ui| light_chip(ui, &name, down));
                });
            }
            DeviceEvent::RawReport { device, bytes } => {
                let previous = self
                    .last_report
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(device.clone(), bytes.clone());
                let cells = bridge::diagnostic_bytes(previous.as_deref(), bytes);
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((device.clone(), cells));
                // One UI update per 100 ms at most, however chatty the device.
                if !self.flush_planned.swap(true, Ordering::AcqRel) {
                    let ctl = Arc::clone(self);
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        ctl.flush_planned.store(false, Ordering::Release);
                        let batch = ctl
                            .pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .drain();
                        if batch.is_empty() {
                            return;
                        }
                        ctl.on_ui(move |_| with_ui(|ui| show_reports(ui, batch)).unwrap_or(()));
                    });
                }
            }
        }
    }

    // Pushing state to the pages (any thread).

    /// What the training section shows. Reads the stored dictations: run it
    /// on the worker.
    fn push_training(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let models = core.models();
        let progress = core.training();
        let selected = match &progress {
            Some(p) => Some(p.model_id.clone()),
            None => core.settings().model,
        };
        let selected = models
            .iter()
            .find(|m| Some(m.id.as_str()) == selected.as_deref());
        let name = selected.map_or_else(String::new, |m| m.name.clone());
        let supported = selected.is_some_and(|m| m.is_downloaded && m.supports_lora_training());
        let counts = match selected.filter(|_| supported) {
            Some(m) => core.training_counts(&m.id).unwrap_or_else(|e| {
                warn!("Counting the training examples: {e:#}");
                TrainingCounts::default()
            }),
            None => TrainingCounts::default(),
        };
        let int = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        let rows: Vec<TrainedRow> = core
            .adapters()
            .into_iter()
            .map(|a| TrainedRow {
                model: models
                    .iter()
                    .find(|m| m.id == a.model_id)
                    .map_or(a.model_id.as_str(), |m| m.name.as_str())
                    .into(),
                date: local_time(a.created_at).into(),
                words: int(a.held_out_words),
                errors_before: int(a.errors_before),
                errors_after: int(a.errors_after),
                enabled: a.enabled,
                id: a.id.into(),
            })
            .collect();
        self.on_ui(move |w| {
            let s = w.global::<SettingsState>();
            s.set_training_model(name.into());
            s.set_training_supported(supported);
            s.set_training_examples(int(counts.train));
            s.set_training_tests(int(counts.held_out));
            s.set_training_min_examples(int(TrainingCounts::MIN_TRAIN));
            s.set_training_min_tests(int(TrainingCounts::MIN_HELD_OUT));
            s.set_training_minutes(
                i32::try_from((counts.train_ms + 59_999) / 60_000).unwrap_or(i32::MAX),
            );
            show_training(&s, progress.as_ref());
            s.set_trained(ModelRc::new(VecModel::from(rows)));
        });
    }

    /// What the speech engine section shows. Lists the GPUs and reads the
    /// LoRAs: run it on the worker.
    fn push_engine(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let wanted = core.settings().compute_device;
        let gpus = core.gpus();
        let running_on = core.running_on().unwrap_or_default();
        let library = core.lora_library();
        let selected = core.settings().model;
        drop(core);
        self.on_ui(move |w| {
            let s = w.global::<SettingsState>();
            let mut keys = vec!["auto".to_string(), "cpu".to_string()];
            let mut names = vec![s.get_automatic_label(), s.get_processor_label()];
            for gpu in gpus {
                keys.push(gpu.key);
                names.push(gpu.name.into());
            }
            // A chosen GPU that is gone runs as automatic.
            let device = keys.iter().position(|k| *k == wanted).unwrap_or(0);
            s.set_compute_devices(ModelRc::new(VecModel::from(names)));
            s.set_compute_device(i32::try_from(device).unwrap_or(0));
            s.set_running_on(running_on.into());

            let mine: Vec<&LoraEntry> = library
                .iter()
                .filter(|l| l.downloaded && l.model.is_some() && l.model == selected)
                .collect();
            let row = |l: &&LoraEntry| LoraRow {
                name: lora_name(l, &s.get_trained_lora_prefix()).into(),
                on: l.on,
            };
            let rows: Vec<LoraRow> = mine.iter().map(row).collect();
            let ids = mine.iter().map(|l| l.lora.clone()).collect();
            s.set_loras(ModelRc::new(VecModel::from(rows)));
            with_ui(|ui| {
                *ui.compute_devices.borrow_mut() = keys;
                *ui.loras.borrow_mut() = ids;
                *ui.library.borrow_mut() = library;
                relist(w, ui);
            });
        });
    }

    /// Runs `f` on the worker, then shows the speech engine section again.
    fn change_engine(
        self: &Arc<Self>,
        f: impl FnOnce(&Core) -> anyhow::Result<()> + Send + 'static,
    ) {
        self.job(move |c| {
            let Some(core) = c.core() else { return };
            if let Err(e) = f(&core) {
                c.fail(SettingsError::Setting, &e);
                // The switch that was used already shows the change: new rows.
                c.on_ui(|_| {
                    with_ui(|ui| [&ui.shelf, &ui.store, &ui.detail_loras].map(|r| r.clear()));
                });
            }
            c.push_engine();
        });
    }

    /// Runs `f` on the worker, then shows the training section again (also
    /// to put a switch back when `f` failed).
    fn change_training(
        self: &Arc<Self>,
        f: impl FnOnce(&Core) -> anyhow::Result<()> + Send + 'static,
    ) {
        self.job(move |c| {
            let Some(core) = c.core() else { return };
            if let Err(e) = f(&core) {
                c.fail(SettingsError::Training, &e);
            }
            c.push_training();
        });
    }

    fn push_settings(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let settings = core.settings();
        let profiles = core.profiles();
        drop(core);
        let ids: Vec<String> = profiles.iter().map(|p| p.id.clone()).collect();
        let names: Vec<String> = profiles.iter().map(|p| p.name.clone()).collect();
        let options = bridge::action_options(&ids);
        let rows: Vec<(String, i32)> = bridge::button_names(&settings.button_map)
            .into_iter()
            .map(|n| {
                let i = bridge::action_index(settings.button_map.get(&n), &options);
                (n, i)
            })
            .collect();
        let activation = rows
            .iter()
            .find(|(_, action)| *action == 0)
            .or_else(|| rows.iter().find(|(_, action)| *action == 1))
            .map(|(name, _)| name.clone())
            .unwrap_or_default();
        let data = SettingsData::from_settings(&settings);
        let bounds = bridge::chunk_bounds(&settings.chunking);
        self.on_ui(move |w| {
            let s = w.global::<SettingsState>();
            s.set_activation_button(activation.into());
            s.set_shortcut(data.shortcut.as_str().into());
            s.set_activation(data.activation);
            s.set_start_hidden(data.start_hidden);
            s.set_dark_mode(data.dark_mode);
            s.set_check_updates(data.check_updates);
            crate::glass::set_dark(data.dark_mode);
            s.set_overlay_visible(data.overlay_visible);
            s.set_overlay_size(data.overlay_size);
            s.set_mute_while_recording(data.mute_while_recording);
            s.set_use_device_microphone(data.use_device_microphone);
            // Start at login: the OS is the truth, see `sync_autostart`.
            if data.autostart != s.get_autostart() && !s.get_capturing() {
                s.set_autostart(data.autostart);
            }
            s.set_streaming_output(data.streaming_output);
            s.set_paste_method(data.paste_method);
            s.set_chunk_target(data.chunking.target_secs.round() as i32);
            s.set_chunk_min(data.chunking.min_secs.round() as i32);
            s.set_chunk_max(data.chunking.max_secs.round() as i32);
            s.set_chunk_pause(data.chunking.min_pause_ms as i32);
            s.set_target_min(bounds.target.0);
            s.set_target_max(bounds.target.1);
            s.set_min_min(bounds.min.0);
            s.set_min_max(bounds.min.1);
            s.set_max_min(bounds.max.0);
            s.set_max_max(bounds.max.1);
            s.set_pause_min(bounds.pause.0);
            s.set_pause_max(bounds.pause.1);
            s.set_store_enabled(data.recording_store.enabled);
            s.set_retention_days(data.recording_store.retention_days as i32);

            let fixed: Vec<String> = s
                .get_fixed_action_labels()
                .iter()
                .map(|l| l.to_string())
                .collect();
            let labels = bridge::action_labels(&fixed, s.get_profile_prefix().as_str(), &names);
            with_ui(|ui| {
                *ui.mic_chosen.borrow_mut() = data.microphone.clone();
                let mic_names = ui.mic_names.borrow();
                s.set_microphone_index(bridge::microphone_index(&mic_names, &data.microphone));
                *ui.actions.borrow_mut() = options;
                ui.action_options.set_vec(
                    labels
                        .into_iter()
                        .map(SharedString::from)
                        .collect::<Vec<_>>(),
                );
                ui.button_rows.set_vec(
                    rows.into_iter()
                        .map(|(name, action)| crate::ButtonRow {
                            name: name.into(),
                            action,
                        })
                        .collect::<Vec<_>>(),
                );
            });
        });
    }

    fn push_microphones(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let mut names: Vec<String> = core.audio_devices().into_iter().map(|d| d.name).collect();
        drop(core);
        names.dedup();
        self.on_ui(move |w| {
            let s = w.global::<SettingsState>();
            with_ui(|ui| {
                let chosen = ui.mic_chosen.borrow().clone();
                let mut shown = vec![s.get_default_mic_label()];
                shown.extend(names.iter().map(|n| SharedString::from(n.as_str())));
                // A saved microphone that is unplugged still shows.
                if !chosen.is_empty() && !names.contains(&chosen) {
                    shown.push(SharedString::from(chosen.as_str()));
                }
                s.set_microphone_index(bridge::microphone_index(&names, &chosen));
                *ui.mic_names.borrow_mut() = names;
                // A new model, or the combo box keeps showing the old text.
                s.set_microphones(ModelRc::new(VecModel::from(shown)));
            });
        });
    }

    /// Reads the real start-at-login state and shows it (and stores it).
    fn sync_autostart(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        match autostart().and_then(|a| a.is_enabled().map_err(Into::into)) {
            Ok(enabled) => {
                self.on_ui(move |w| w.global::<SettingsState>().set_autostart(enabled));
                if core.settings().autostart != enabled {
                    if let Err(e) = core.update_settings(|s| s.autostart = enabled) {
                        warn!("Storing the start-at-login state: {e:#}");
                    }
                }
            }
            Err(e) => debug!("Start at login state unavailable: {e:#}"),
        }
    }

    fn push_models(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let models = core.models();
        let settings = core.settings();
        let selected = settings.model;
        let loaded = core.loaded_model();
        drop(core);
        let progress = {
            let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            p.retain(|id, _| models.iter().all(|m| &m.id != id || m.is_downloading));
            p.iter()
                .map(|(id, (done, total))| (id.clone(), bridge::download_fraction(*done, *total)))
                .collect()
        };
        let rows = bridge::model_rows(&models, selected.as_deref(), loaded.as_deref(), &progress);
        self.on_ui(move |w| {
            with_ui(|ui| {
                if ui.model_data.borrow().is_empty() && !settings.model_order.is_empty() {
                    w.global::<SettingsState>().set_model_sort(8);
                }
                *ui.model_order.borrow_mut() = settings.model_order;
                let s = w.global::<SettingsState>();
                let ready = rows.iter().filter(|r| r.downloaded);
                let (mut ids, mut names): (Vec<_>, Vec<SharedString>) =
                    ready.map(|r| (r.id.clone(), (&r.name).into())).unzip();
                let mut chosen = rows
                    .iter()
                    .filter(|r| r.downloaded)
                    .position(|r| r.selected);
                if chosen.is_none() && !ids.is_empty() {
                    // The combo box always shows an entry.
                    ids.insert(0, String::new());
                    names.insert(0, s.get_choose_model_label());
                    chosen = Some(0);
                }
                s.set_profile_models(ModelRc::new(VecModel::from(names)));
                s.set_profile_model(chosen.unwrap_or_default() as i32);
                *ui.profile_models.borrow_mut() = ids;
                *ui.model_data.borrow_mut() = rows;
                relist(w, ui);
            });
        });
    }

    fn push_profiles(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let profiles = core.profiles();
        let active = core.active_profile();
        let contexts = core.settings().prompts.contexts;
        drop(core);
        self.on_ui(move |w| {
            with_ui(|ui| {
                ui.profile_rows.set_vec(
                    profiles
                        .iter()
                        .map(|p| ProfileRow {
                            id: p.id.as_str().into(),
                            name: p.name.as_str().into(),
                            initials: bridge::initials(&p.name).into(),
                            mode: p.mode.as_str().into(),
                            active: p.id == active.id,
                        })
                        .collect::<Vec<_>>(),
                );
                *ui.contexts.borrow_mut() = contexts;
                show_profile(w, ui, &active);
                *ui.profile.borrow_mut() = active;
                relist(w, ui);
            });
        });
    }

    /// Changes the active profile on the worker. On failure the page goes
    /// back to what is stored.
    fn change_profile(
        self: &Arc<Self>,
        f: impl FnOnce(&Core, &Profile) -> anyhow::Result<()> + Send + 'static,
    ) {
        self.job(move |c| {
            let Some(core) = c.core() else { return };
            if let Err(e) = f(&core, &core.active_profile()) {
                c.fail(SettingsError::Profile, &e);
                c.push_profiles();
            }
        });
    }

    /// The LoRAs and the training are those of one person and one model:
    /// shows them again when either is another. Lists the GPUs, so only
    /// while the window is open (`on_show` does it too).
    fn follow_person(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let now = (core.active_profile().id, core.settings().model);
        drop(core);
        let ctl = Arc::clone(self);
        self.on_ui(move |w| {
            if !w.window().is_visible() {
                return;
            }
            let mut shown = ctl.person.lock().unwrap_or_else(|e| e.into_inner());
            if *shown == now {
                return;
            }
            *shown = now;
            drop(shown);
            w.global::<SettingsState>().set_training_result(0);
            ctl.job(|c| {
                c.push_training();
                c.push_engine();
            });
        });
    }

    fn push_devices(self: &Arc<Self>) {
        let Some(monitor) = self.monitor.upgrade() else {
            return;
        };
        let rows: Vec<DeviceRow> = monitor.connected().iter().map(device_row).collect();
        self.on_ui(move |_| {
            with_ui(|ui| ui.devices.set_vec(rows));
        });
    }
}

/// Fills the Models page with what its search and filters keep.
fn relist(w: &SettingsWindow, ui: &Ui) {
    let state = w.global::<SettingsState>();
    let models = ui.model_data.borrow();
    let (index, language) = refill(
        &ui.model_languages,
        &state.get_model_any(),
        bridge::model_languages(&models),
        state.get_model_language(),
    );
    state.set_model_language(index);
    // Without a language to look for, the one the person speaks.
    let spoken = ui.profile.borrow().language.clone();
    let error_language = match (language.as_str(), spoken.as_str()) {
        ("", "" | "auto") => "en".to_string(),
        ("", _) => spoken,
        _ => language.clone(),
    };
    state.set_error_language(error_language.as_str().into());
    let query = bridge::ModelQuery {
        error_language: error_language.clone(),
        order: ui.model_order.borrow().clone(),
        sort: bridge::ModelSort::from_index(state.get_model_sort()),
        language,
        search: state.get_library_search().into(),
        downloaded: state.get_model_downloaded(),
        streaming: state.get_model_streaming(),
        vocabulary: state.get_model_vocabulary(),
        trainable: state.get_model_trainable(),
    };
    let known = known_progress(ui);
    let prefix = state.get_trained_lora_prefix();
    let loras: Vec<LibraryRow> = ui
        .library
        .borrow()
        .iter()
        .map(|l| {
            let model = models.iter().find(|m| l.model.as_ref() == Some(&m.id));
            let mut row = lora_library_row(l, model, &prefix);
            row.progress = known.get(row.id.as_str()).copied().unwrap_or_default();
            row
        })
        .collect();

    let kind = state.get_library_kind();
    let mut rows: Vec<LibraryRow> = Vec::new();
    if kind != 2 {
        let kept = bridge::query_models(&models, &query);
        rows.extend(kept.into_iter().map(model_library_row));
    }
    if kind != 1 {
        let kept = loras.iter().filter(|l| {
            let model = models.iter().find(|m| l.model == m.id.as_str());
            (!query.downloaded || l.downloaded || l.downloading)
                && model.map_or(!query.asks_of_model(), |m| query.suits(m))
                && query.finds(&[&l.name, &l.id, &l.description, &l.model_name, "lora"])
        });
        rows.extend(kept.cloned());
    }
    let (here, away): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| r.downloaded);
    show_rows(&ui.shelf, here);
    show_rows(&ui.store, away);

    let mut downloads: Vec<DownloadRow> = Vec::new();
    let mut add = |id: &str, name: &str, progress: f32, converting: bool| {
        // A LoRA has a row for each model it is for.
        if !downloads.iter().any(|d| d.id == id) {
            downloads.push(DownloadRow {
                id: id.into(),
                name: name.into(),
                progress,
                converting,
            });
        }
    };
    for m in models.iter().filter(|m| m.downloading) {
        add(&m.id, &m.name, m.progress, m.converting);
    }
    for l in loras.iter().filter(|l| l.downloading) {
        add(&l.id, &l.name, l.progress, false);
    }
    show_rows(&ui.downloads, downloads);

    let detail = ui.detail.borrow();
    let shown = models.iter().find(|m| detail.as_ref() == Some(&m.id));
    state.set_detail_open(shown.is_some());
    if let Some(m) = shown {
        let mut m = m.clone();
        m.error_percent = catalog::fleurs_error(&m.id, &error_language);
        let own: Vec<LibraryRow> = loras
            .into_iter()
            .filter(|l| l.model == m.id.as_str())
            .collect();
        let on = own.iter().filter(|l| l.on).count();
        state.set_detail_loras_on(i32::try_from(on).unwrap_or(i32::MAX));
        state.set_detail(model_library_row(m));
        show_rows(&ui.detail_loras, own);
    }
}

/// The fraction each row that is being downloaded shows.
fn known_progress(ui: &Ui) -> HashMap<String, f32> {
    let rows = ui.downloads.iter();
    rows.map(|d| (d.id.to_string(), d.progress)).collect()
}

/// Replaces the rows only when they changed: new ones lose the keyboard focus
/// and the question to delete.
fn show_rows<T: Clone + PartialEq + 'static>(shown: &VecModel<T>, rows: Vec<T>) {
    if shown.row_count() == rows.len() {
        for (i, row) in rows.into_iter().enumerate() {
            if shown.row_data(i).as_ref() != Some(&row) {
                shown.set_row_data(i, row);
            }
        }
    } else {
        shown.set_vec(rows);
    }
}

/// Shows how far the download of `id` is, and starts reading the speed.
fn show_progress(ctl: &Handle, w: &SettingsWindow, ui: &Ui, id: &str, fraction: f32) {
    for rows in [&ui.shelf, &ui.store, &ui.detail_loras] {
        for (i, mut row) in rows.iter().enumerate().collect::<Vec<_>>() {
            if row.id == id {
                (row.progress, row.downloading) = (fraction, true);
                rows.set_row_data(i, row);
            }
        }
    }
    for (i, mut row) in ui.downloads.iter().enumerate().collect::<Vec<_>>() {
        if row.id == id {
            row.progress = fraction;
            ui.downloads.set_row_data(i, row);
        }
    }
    if let Some(m) = ui.model_data.borrow_mut().iter_mut().find(|m| m.id == id) {
        m.progress = fraction;
    }
    let state = w.global::<SettingsState>();
    let mut detail = state.get_detail();
    if detail.id == id {
        (detail.progress, detail.downloading) = (fraction, true);
        state.set_detail(detail);
    }

    let (timer, _) = &*ui.meter.borrow();
    if timer.running() {
        return;
    }
    let (ctl, mut last) = (Arc::downgrade(ctl), Instant::now());
    let second = std::time::Duration::from_secs(1);
    timer.start(slint::TimerMode::Repeated, second, move || {
        let Some(ctl) = ctl.upgrade() else { return };
        let Some(w) = ctl.ui.upgrade() else { return };
        with_ui(|ui| read_speed(&ctl, &w, ui, last.elapsed().as_secs_f64()));
        last = Instant::now();
    });
}

/// The speed of the last `seconds`; stops reading when nothing is downloaded.
fn read_speed(ctl: &Ctl, w: &SettingsWindow, ui: &Ui, seconds: f64) {
    let (timer, meter) = &mut *ui.meter.borrow_mut();
    if ui.downloads.row_count() == 0 {
        timer.stop();
        *meter = Default::default();
    } else {
        let progress = ctl.progress.lock().unwrap_or_else(|e| e.into_inner());
        let current: HashMap<String, (u64, u64)> = ui
            .downloads
            .iter()
            .filter_map(|d| Some((d.id.to_string(), *progress.get(d.id.as_str())?)))
            .collect();
        drop(progress);
        let left = current
            .values()
            .map(|(done, all)| all.saturating_sub(*done));
        let left: u64 = left.sum();
        let done = current.into_iter().map(|(id, (done, _))| (id, done));
        meter.read(done.collect(), seconds);
        let state = w.global::<SettingsState>();
        let (line, area) = meter.paths(210.0, 34.0);
        state.set_download_line(line.into());
        state.set_download_area(area.into());
        state.set_download_speed((meter.speed() / 1e6) as f32);
        state.set_download_left(meter.seconds_left(left).unwrap_or(-1));
    }
}

fn model_library_row(r: bridge::ModelRowData) -> LibraryRow {
    LibraryRow {
        language_count: i32::try_from(r.language_codes.len()).unwrap_or(i32::MAX),
        speed: (r.speed * 10.0).round() as i32,
        error_percent: r
            .error_percent
            .map_or(0.0, |e| (e * 10.0).round() as f32 / 10.0),
        id: r.id.into(),
        name: r.name.into(),
        description: r.description.into(),
        family: bridge::family_name(&r.family).into(),
        languages: r.languages.into(),
        streaming: r.streaming,
        vocabulary: r.vocabulary,
        trainable: r.trainable,
        size_mb: r.size_mb,
        downloaded: r.downloaded,
        downloading: r.downloading,
        progress: r.progress,
        on: r.selected,
        ..Default::default()
    }
}

fn lora_library_row(
    l: &LoraEntry,
    model: Option<&bridge::ModelRowData>,
    prefix: &str,
) -> LibraryRow {
    let (LoraId::Trained(id) | LoraId::File(id)) = &l.lora;
    let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
    LibraryRow {
        id: id.into(),
        lora: true,
        name: lora_name(l, prefix).into(),
        description: l.catalog.map(lora_details).unwrap_or_default().into(),
        model: model.map(|m| m.id.as_str()).unwrap_or_default().into(),
        model_name: model.map(|m| m.name.as_str()).unwrap_or_default().into(),
        size_mb: i32::try_from(l.size.div_ceil(1_000_000)).unwrap_or(i32::MAX),
        downloaded: l.downloaded,
        downloading: l.downloading,
        on: l.on,
        source: match (&l.trained, l.catalog) {
            (Some(_), _) => 2,
            (None, Some(_)) => 0,
            (None, None) => 1,
        },
        errors_before: l.trained.as_ref().map_or(0, |a| count(a.errors_before)),
        errors_after: l.trained.as_ref().map_or(0, |a| count(a.errors_after)),
        ..Default::default()
    }
}

/// `prefix` names the ones trained here, with their date.
fn lora_name(l: &LoraEntry, prefix: &str) -> String {
    match (&l.trained, l.catalog, &l.lora) {
        (Some(a), ..) => format!("{prefix} · {}", local_time(a.created_at)),
        (None, Some(c), _) => c.name.clone(),
        (None, None, LoraId::File(name) | LoraId::Trained(name)) => name.clone(),
    }
}

/// The LoRA of a row.
fn lora_of(row: &LibraryRow) -> LoraId {
    match row.source {
        2 => LoraId::Trained(row.id.to_string()),
        _ => LoraId::File(row.id.to_string()),
    }
}

/// Sets a filter's choices (`any` first), keeping the chosen one by value.
/// Returns the chosen index and value ("" for any).
fn refill(
    choices: &VecModel<SharedString>,
    any: &SharedString,
    options: Vec<String>,
    index: i32,
) -> (i32, String) {
    let chosen = usize::try_from(index)
        .ok()
        .filter(|i| *i > 0)
        .and_then(|i| choices.row_data(i));
    let found = chosen.and_then(|c| options.iter().position(|o| c == o.as_str()));
    let value = found.map(|i| options[i].clone()).unwrap_or_default();
    let next: Vec<SharedString> = std::iter::once(any.clone())
        .chain(options.into_iter().map(SharedString::from))
        .collect();
    if !choices.iter().eq(next.iter().cloned()) {
        choices.set_vec(next);
    }
    let index = found.map_or(0, |i| i32::try_from(i + 1).unwrap_or(0));
    (index, value)
}

/// The view row of a model.
pub fn model_row(r: bridge::ModelRowData) -> ModelRow {
    ModelRow {
        id: r.id.into(),
        name: r.name.into(),
        description: r.description.into(),
        error_percent: r
            .error_percent
            .map(|e| format!("{e:.2}"))
            .unwrap_or_default()
            .into(),
        size_mb: r.size_mb,
        streaming: r.streaming,
        languages: r.languages.into(),
        family: r.family.into(),
        vocabulary: r.vocabulary,
        trainable: r.trainable,
        downloaded: r.downloaded,
        downloading: r.downloading,
        selected: r.selected,
        loaded: r.loaded,
        progress: r.progress,
    }
}

fn device_row(info: &medict_devices::DeviceInfo) -> DeviceRow {
    DeviceRow {
        id: info.id.as_str().into(),
        name: info.name.as_str().into(),
        profile: info.profile.as_str().into(),
        verified: info.verified,
        art: bridge::device_art(info.vendor_id, info.product_id, &info.name).into(),
    }
}

type Report = (String, Vec<(String, bool)>);

fn show_reports(ui: &Ui, batch: Vec<Report>) {
    for (device, cells) in batch {
        let bytes: Vec<DiagByte> = cells
            .into_iter()
            .map(|(text, changed)| DiagByte {
                text: text.into(),
                changed,
            })
            .collect();
        ui.diag.push(DiagLine {
            device: device.into(),
            bytes: ModelRc::new(VecModel::from(bytes)),
        });
    }
    while ui.diag.row_count() > DIAGNOSTIC_LINES {
        ui.diag.remove(0);
    }
}

impl Ctl {
    /// Turns the raw-report stream off (leaving the page, closing the window).
    fn stop_diagnostic(&self) {
        self.diagnostic.store(false, Ordering::Relaxed);
        self.last_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain();
        self.on_ui(|w| w.global::<SettingsState>().set_diagnostic(false));
    }
}

fn remove_device(ui: &Ui, id: &str) {
    let mut i = 0;
    while i < ui.devices.row_count() {
        if ui.devices.row_data(i).is_some_and(|d| d.id == id) {
            ui.devices.remove(i);
        } else {
            i += 1;
        }
    }
}

fn light_chip(ui: &Ui, name: &str, down: bool) {
    for i in 0..ui.chips.row_count() {
        if let Some(mut chip) = ui.chips.row_data(i) {
            if chip.name == name {
                chip.down = down;
                ui.chips.set_row_data(i, chip);
                return;
            }
        }
    }
    // A button no chip was made for (`Other(n)`).
    ui.chips.push(Chip {
        name: name.into(),
        down,
        supported: true,
    });
}

/// Shows `p` on its page.
fn show_profile(w: &SettingsWindow, ui: &Ui, p: &Profile) {
    let s = w.global::<SettingsState>();
    let texts = |items: Vec<SharedString>| ModelRc::new(VecModel::from(items));
    s.set_profile_id(p.id.as_str().into());
    s.set_profile_name(p.name.as_str().into());
    s.set_profile_initials(bridge::initials(&p.name).into());
    s.set_profile_language(bridge::language_index(&p.language));

    let pack = |id: &str| p.packs.iter().any(|pack| pack == id);
    s.set_own_words(p.vocabulary.len() as i32);
    s.set_sample_words(texts(p.vocabulary.iter().take(4).map(Into::into).collect()));
    s.set_pack_medical(pack(packs::MEDICAL));
    s.set_pack_radiology(pack(packs::RADIOLOGY));
    s.set_own_replacements(p.replacements.len() as i32);
    s.set_own_commands(p.commands.len() as i32);

    let modes: Vec<SharedString> = p.modes().iter().map(|m| m.name.as_str().into()).collect();
    // Before the index: the name field starts again when that changes.
    s.set_mode_name(p.mode.as_str().into());
    if s.get_modes().iter().ne(modes.iter().cloned()) {
        s.set_modes(texts(modes));
    }
    s.set_mode_index(p.mode_index() as i32);
    s.set_punctuation(bridge::punctuation_index(p.punctuation));
    s.set_numbers(bridge::numbers_index(p.numbers));

    let contexts = ui.contexts.borrow();
    let mut names = vec![s.get_no_context_label()];
    names.extend(contexts.iter().map(|t| SharedString::from(&t.name)));
    s.set_contexts(texts(names));
    let context = contexts
        .iter()
        .position(|t| Some(&t.id) == p.context.as_ref());
    s.set_context_index(context.map_or(0, |i| i as i32 + 1));
}

/// The autostart entry of this app: "Medict" at the current exe.
fn autostart() -> anyhow::Result<auto_launch::AutoLaunch> {
    let exe = std::env::current_exe()?;
    let path = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("the executable path is not valid text"))?;
    Ok(auto_launch::AutoLaunchBuilder::new()
        .set_app_name("Medict")
        .set_app_path(path)
        .build()?)
}

fn begin(state: &SettingsState<'_>) {
    state.set_error(SettingsError::None);
    state.set_error_detail("".into());
}

fn connect_general(ctl: &Handle, state: &SettingsState<'_>) {
    state.on_set_microphone({
        let ctl = Arc::clone(ctl);
        move |index| {
            let names = with_ui(|ui| ui.mic_names.borrow().clone()).unwrap_or_default();
            let mic = bridge::microphone_from_index(&names, index);
            with_ui(|ui| *ui.mic_chosen.borrow_mut() = mic.clone().unwrap_or_default());
            ctl.change(move |s| s.microphone = mic);
        }
    });
    state.on_set_activation({
        let ctl = Arc::clone(ctl);
        move |i| ctl.change(move |s| s.activation = bridge::activation_from_index(i))
    });
    state.on_set_start_hidden({
        let ctl = Arc::clone(ctl);
        move |v| ctl.change(move |s| s.start_hidden = v)
    });
    state.on_set_dark_mode({
        let ctl = Arc::clone(ctl);
        move |v| ctl.change(move |s| s.dark_mode = v)
    });
    state.on_set_check_updates({
        let ctl = Arc::clone(ctl);
        move |v| ctl.change(move |s| s.check_updates = v)
    });
    state.on_check_update({
        let ctl = Arc::clone(ctl);
        move || {
            let Some(core) = ctl.core() else { return };
            let show = |ctl: &Ctl, n| {
                ctl.on_ui(move |w| w.global::<SettingsState>().set_update_check(n));
            };
            show(&ctl, 1);
            let ctl = Arc::clone(&ctl);
            core.check_update(move |found| match found {
                Ok(Some(update)) => {
                    show(&ctl, 0);
                    crate::update_ui::offer(update, true);
                }
                Ok(None) => show(&ctl, 2),
                Err(e) => {
                    warn!("Looking for a new version: {e:#}");
                    show(&ctl, 3);
                }
            });
        }
    });
    state.on_set_overlay_visible({
        let ctl = Arc::clone(ctl);
        move |v| ctl.change(move |s| s.overlay_visible = v)
    });
    state.on_set_overlay_size({
        let ctl = Arc::clone(ctl);
        move |i| ctl.change(move |s| s.overlay_size = bridge::overlay_size_from_index(i))
    });
    state.on_set_mute_while_recording({
        let ctl = Arc::clone(ctl);
        move |v| ctl.change(move |s| s.mute_while_recording = v)
    });
    state.on_set_use_device_microphone({
        let ctl = Arc::clone(ctl);
        move |v| ctl.change(move |s| s.use_device_microphone = v)
    });
    state.on_set_autostart({
        let ctl = Arc::clone(ctl);
        move |enable| {
            ctl.job(move |c| {
                let result = autostart().and_then(|a| {
                    if enable { a.enable() } else { a.disable() }.map_err(Into::into)
                });
                match result {
                    Ok(()) => {
                        if let Some(core) = c.core() {
                            if let Err(e) = core.update_settings(|s| s.autostart = enable) {
                                c.fail_setting(SettingsError::Setting, &e);
                            }
                        }
                    }
                    Err(e) => {
                        c.fail(SettingsError::Autostart, &e);
                        c.sync_autostart();
                    }
                }
            });
        }
    });
    state.on_capture_shortcut({
        let ctl = Arc::clone(ctl);
        let ui = ctl.ui.clone();
        move || {
            if let Some(w) = ui.upgrade() {
                let s = w.global::<SettingsState>();
                begin(&s);
                s.set_capturing(true);
            }
            // Its own thread: the capture waits for a key for up to 10 s.
            // It holds the core only briefly (before and after the wait), so
            // a Quit meanwhile can still shut the core down.
            let ctl = Arc::clone(&ctl);
            std::thread::spawn(move || {
                let capture = ctl.core().map(|core| core.shortcut_capture());
                let outcome = capture.map(|capture| {
                    capture().and_then(|shortcut| match ctl.core() {
                        Some(core) => core.update_settings(|s| s.shortcut = shortcut),
                        None => Ok(()),
                    })
                });
                if let Some(Err(e)) = &outcome {
                    ctl.fail(SettingsError::Shortcut, e);
                }
                ctl.on_ui(|w| w.global::<SettingsState>().set_capturing(false));
                ctl.push_settings();
            });
        }
    });
}

fn connect_models(ctl: &Handle, state: &SettingsState<'_>) {
    state.on_move_model({
        let ctl = Arc::clone(ctl);
        move |id, delta| {
            let Some(w) = ctl.ui.upgrade() else { return };
            with_ui(|ui| {
                let neighbor = [&ui.shelf, &ui.store].into_iter().find_map(|rows| {
                    let rows: Vec<LibraryRow> = rows.iter().filter(|r| !r.lora).collect();
                    let at = rows.iter().position(|r| r.id == id)?;
                    rows.into_iter().nth(at.checked_add_signed(delta as isize)?)
                });
                let Some(neighbor) = neighbor else { return };
                // Swap only the visible neighbors, retaining hidden models' positions.
                let mut order = ui.model_order.borrow().clone();
                for row in ui.model_data.borrow().iter() {
                    if !order.contains(&row.id) {
                        order.push(row.id.clone());
                    }
                }
                let pos = |id: &SharedString| order.iter().position(|s| s == id.as_str());
                if let (Some(i), Some(j)) = (pos(&id), pos(&neighbor.id)) {
                    order.swap(i, j);
                    *ui.model_order.borrow_mut() = order.clone();
                    relist(&w, ui);
                    ctl.change(move |s| s.model_order = order);
                }
            });
        }
    });
    state.on_model_query_changed({
        let ui = ctl.ui.clone();
        move || {
            if let Some(w) = ui.upgrade() {
                with_ui(|u| relist(&w, u));
            }
        }
    });
    let ui = ctl.ui.clone();
    let reset = move || {
        if let Some(w) = ui.upgrade() {
            begin(&w.global::<SettingsState>());
        }
    };
    state.on_refresh_catalog({
        let ctl = Arc::clone(ctl);
        move || {
            ctl.job(|c| {
                if let Some(core) = c.core() {
                    core.refresh_catalog();
                }
            })
        }
    });
    state.on_download({
        let (ctl, reset) = (Arc::clone(ctl), reset.clone());
        move |id, lora| {
            reset();
            let id = id.to_string();
            if lora {
                ctl.change_engine(move |core| core.download_lora(&id));
            } else {
                ctl.job(move |c| {
                    if let Some(core) = c.core() {
                        core.download_model(&id);
                    }
                });
            }
        }
    });
    state.on_cancel_download({
        let (ctl, reset) = (Arc::clone(ctl), reset.clone());
        move |id| {
            reset();
            let id = id.to_string();
            ctl.job(move |c| {
                if let Some(Err(e)) = c.core().map(|core| core.cancel_download(&id)) {
                    c.fail(SettingsError::Model, &e);
                }
            });
        }
    });
    state.on_select_model({
        let (ctl, reset) = (Arc::clone(ctl), reset.clone());
        move |id| {
            reset();
            let id = id.to_string();
            ctl.job(move |c| {
                if let Some(Err(e)) = c.core().map(|core| core.select_model(&id)) {
                    c.fail(SettingsError::Model, &e);
                }
            });
        }
    });
    state.on_delete_item({
        let (ctl, reset) = (Arc::clone(ctl), reset);
        move |row| {
            reset();
            if row.lora {
                let lora = lora_of(&row);
                ctl.change_engine(move |core| core.delete_lora(&lora));
                return;
            }
            let id = row.id.to_string();
            ctl.job(move |c| {
                if let Some(Err(e)) = c.core().map(|core| core.delete_model(&id)) {
                    c.fail(SettingsError::Model, &e);
                }
                c.push_models();
            });
        }
    });
    state.on_toggle_lora({
        let ctl = Arc::clone(ctl);
        move |row, on| {
            let (model, lora) = (row.model.to_string(), lora_of(&row));
            ctl.change_engine(move |core| core.choose_lora(&model, &lora, on));
        }
    });
    let open = {
        let ui = ctl.ui.clone();
        move |id: Option<String>| {
            if let Some(w) = ui.upgrade() {
                with_ui(|ui| {
                    *ui.detail.borrow_mut() = Some(id.unwrap_or_default());
                    relist(&w, ui);
                });
            }
        }
    };
    state.on_open_detail({
        let open = open.clone();
        move |id| open(Some(id.into()))
    });
    state.on_close_detail({
        let open = open.clone();
        move || open(None)
    });
    state.on_library_shown({
        let ui = ctl.ui.clone();
        move || {
            let Some(w) = ui.upgrade() else { return };
            let size = w.window().size().to_logical(w.window().scale_factor());
            let selected = with_ui(|ui| {
                let models = ui.model_data.borrow();
                let selected = models.iter().find(|m| m.selected).map(|m| m.id.clone());
                selected.filter(|_| ui.detail.borrow().is_none())
            });
            if let (Some(Some(id)), true) = (selected, size.width >= 1100.0) {
                open(Some(id));
            }
        }
    });
}

fn connect_profiles(ctl: &Handle, state: &SettingsState<'_>) {
    let ctl = || Arc::clone(ctl);
    state.on_activate_profile({
        let ctl = ctl();
        move |id| {
            let id = id.to_string();
            ctl.change_profile(move |core, _| core.set_active_profile(&id));
        }
    });
    state.on_new_profile({
        let ctl = ctl();
        move || {
            let Some(w) = ctl.ui.upgrade() else { return };
            let name = w.global::<SettingsState>().get_new_profile_name();
            ctl.change_profile(move |core, active| {
                let ids: Vec<String> = core.profiles().into_iter().map(|p| p.id).collect();
                let id = bridge::profile_id_for(&name, &ids);
                core.save_profile(Profile {
                    id: id.clone(),
                    name: name.to_string(),
                    language: active.language.clone(),
                    ..Profile::general()
                })?;
                core.set_active_profile(&id)
            });
        }
    });
    state.on_rename_profile({
        let ctl = ctl();
        move |name| {
            let name = name.trim().to_string();
            if !name.is_empty() {
                ctl.change_profile(|core, p| core.update_profile(&p.id, |p| p.name = name));
            }
        }
    });
    state.on_delete_profile({
        let ctl = ctl();
        move || ctl.change_profile(|core, p| core.delete_profile(&p.id))
    });
    state.on_set_profile_language({
        let ctl = ctl();
        move |i| {
            if let Some(code) = bridge::language_from_index(i) {
                ctl.change_profile(|core, p| {
                    core.update_profile(&p.id, |p| p.language = code.to_string())
                });
            }
        }
    });
    state.on_set_profile_model({
        let ctl = ctl();
        move |i| {
            let id = with_ui(|ui| ui.profile_models.borrow().get(i as usize).cloned());
            let Some(id) = id.flatten().filter(|id| !id.is_empty()) else {
                return;
            };
            ctl.job(move |c| {
                if let Some(Err(e)) = c.core().map(|core| core.select_model(&id)) {
                    c.fail(SettingsError::Model, &e);
                    c.push_models();
                }
            });
        }
    });

    state.on_set_mode({
        let ctl = ctl();
        move |i| {
            ctl.change_profile(move |core, p| match p.modes().get(i as usize) {
                Some(mode) => core.set_mode(&mode.name),
                None => Ok(()),
            });
        }
    });
    state.on_add_mode({
        let ctl = ctl();
        move || {
            let Some(w) = ctl.ui.upgrade() else { return };
            let name = w.global::<SettingsState>().get_new_mode_name();
            ctl.change_profile(move |core, p| core.update_profile(&p.id, |p| p.add_mode(&name)));
        }
    });
    state.on_rename_mode({
        let ctl = ctl();
        move |name| {
            ctl.job(move |c| {
                // Half typed it may be the name of another: the field says so
                // by going back to the stored one.
                if let Some(Err(e)) = c.core().map(|core| core.rename_mode(&name)) {
                    debug!("Mode not renamed: {e:#}");
                }
            });
        }
    });
    state.on_delete_mode({
        let ctl = ctl();
        move || {
            ctl.change_profile(|core, p| {
                core.update_profile(&p.id, |p| {
                    p.remove_mode();
                })
            });
        }
    });
    state.on_set_context({
        let ctl = ctl();
        move |i| {
            let id = usize::try_from(i - 1).ok().and_then(|i| {
                with_ui(|ui| ui.contexts.borrow().get(i).map(|t| t.id.clone())).flatten()
            });
            ctl.change_profile(|core, p| core.update_profile(&p.id, |p| p.context = id));
        }
    });
    state.on_set_punctuation({
        let ctl = ctl();
        move |i| {
            ctl.change_profile(move |core, p| {
                core.update_profile(&p.id, |p| p.punctuation = bridge::punctuation_from_index(i))
            });
        }
    });
    state.on_set_numbers({
        let ctl = ctl();
        move |i| {
            ctl.change_profile(move |core, p| {
                core.update_profile(&p.id, |p| p.numbers = bridge::numbers_from_index(i))
            });
        }
    });

    state.on_open_prompts(|| {
        if let Some(id) = with_ui(|u| u.profile.borrow().id.clone()) {
            crate::prompts_ui::show(&id);
        }
    });
    state.on_open_format(|| {
        if let Some(id) = with_ui(|u| u.profile.borrow().id.clone()) {
            crate::format_ui::show(&id);
        }
    });
}

fn connect_devices(ctl: &Handle, state: &SettingsState<'_>) {
    state.on_inspect_devices({
        let ctl = Arc::clone(ctl);
        move || {
            ctl.job(|c| {
                let Some(monitor) = c.monitor.upgrade() else {
                    return;
                };
                let (paths, buttons): (Vec<_>, Vec<_>) = monitor.interfaces().into_iter().unzip();
                let mut names: Vec<String> = buttons
                    .into_iter()
                    .flatten()
                    .map(|b| b.to_string())
                    .collect();
                names.sort();
                names.dedup();
                let usage = crate::device_usage::inspect(&paths);
                c.on_ui(move |w| {
                    let state = w.global::<SettingsState>();
                    state.set_device_clients(usage.clients.join(", ").into());
                    state.set_possible_clients(usage.candidates.join(", ").into());
                    state.set_usage_known(usage.known);
                    with_ui(|ui| {
                        for i in 0..ui.chips.row_count() {
                            if let Some(mut chip) = ui.chips.row_data(i) {
                                chip.supported = names.iter().any(|n| n == chip.name.as_str());
                                chip.down &= chip.supported;
                                ui.chips.set_row_data(i, chip);
                            }
                        }
                    });
                    state.set_device_buttons(ModelRc::new(VecModel::from(
                        names
                            .into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>(),
                    )));
                });
            })
        }
    });
    state.on_move_activation({
        let ctl = Arc::clone(ctl);
        move |old, new| {
            ctl.change(move |s| {
                bridge::move_activation(&mut s.button_map, old.as_str(), new.as_str())
            });
        }
    });
    state.on_set_diagnostic({
        let ctl = Arc::clone(ctl);
        move |on| {
            if on {
                ctl.diagnostic.store(true, Ordering::Relaxed);
            } else {
                ctl.stop_diagnostic();
            }
        }
    });
    state.on_leave_devices({
        let ctl = Arc::clone(ctl);
        move || ctl.stop_diagnostic()
    });
    state.on_clear_diagnostic(|| {
        with_ui(|u| u.diag.set_vec(Vec::new()));
    });
    state.on_test_led({
        let ctl = Arc::clone(ctl);
        move |name| {
            let led = match name.as_str() {
                "record" => Led::Record,
                "standby" => Led::Standby,
                "insert" => Led::Insert,
                _ => Led::Off,
            };
            if let Some(monitor) = ctl.monitor.upgrade() {
                for device in monitor.connected() {
                    monitor.set_led(&device.id, led);
                }
            }
        }
    });
    state.on_set_button_action({
        let ctl = Arc::clone(ctl);
        move |button, index| {
            let options = with_ui(|u| u.actions.borrow().clone()).unwrap_or_default();
            let button = button.to_string();
            ctl.change(move |s| {
                bridge::set_button_action(&mut s.button_map, &button, &options, index)
            });
        }
    });
}

fn connect_privacy(ctl: &Handle, state: &SettingsState<'_>) {
    state.on_set_store_enabled({
        let ctl = Arc::clone(ctl);
        move |v| ctl.change(move |s| s.recording_store.enabled = v)
    });
    state.on_set_retention_days({
        let ctl = Arc::clone(ctl);
        // Clamped by the core on save.
        move |v| ctl.change(move |s| s.recording_store.retention_days = v.max(1) as u32)
    });
    state.set_export_folder(
        medict_core::store::default_export_parent()
            .display()
            .to_string()
            .into(),
    );
    state.on_export_training_data({
        let ctl = Arc::clone(ctl);
        move || export_training_data(&ctl)
    });
    state.on_refresh_training({
        let ctl = Arc::clone(ctl);
        move || ctl.job(|c| c.push_training())
    });
    state.on_start_training({
        let ctl = Arc::clone(ctl);
        move || {
            ctl.change_training(|core| match core.settings().model {
                Some(model) => core.start_training(&model),
                None => anyhow::bail!("no model selected"),
            });
        }
    });
    state.on_cancel_training({
        let ctl = Arc::clone(ctl);
        // Not on the worker, which may be busy.
        move || {
            if let Some(core) = ctl.core() {
                core.cancel_training();
            }
        }
    });
    state.on_set_trained_enabled({
        let ctl = Arc::clone(ctl);
        move |id, on| ctl.change_training(move |core| core.set_adapter_enabled(&id, on))
    });
    state.on_delete_trained({
        let ctl = Arc::clone(ctl);
        move |id| ctl.change_training(move |core| core.delete_adapter(&id))
    });
    state.on_delete_all_dictations({
        let ctl = Arc::clone(ctl);
        move || {
            ctl.job(|c| {
                let Some(core) = c.core() else { return };
                if let Err(e) = core.delete_dictations() {
                    c.fail(SettingsError::Setting, &e);
                }
                c.push_training();
            });
        }
    });
}

/// A Unix time in ms as the training and LoRA lists show it.
fn local_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(String::new, |t| {
        t.with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    })
}

fn open_folder(dir: &std::path::Path) -> anyhow::Result<()> {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program).arg(dir).spawn()?;
    Ok(())
}

/// The run in progress, or none.
fn show_training(state: &SettingsState<'_>, progress: Option<&TrainingProgress>) {
    let Some(p) = progress else {
        state.set_training_phase(0);
        return;
    };
    state.set_training_phase(match p.phase {
        TrainingPhase::Preparing => 1,
        TrainingPhase::MeasuringBefore => 2,
        TrainingPhase::Training => 3,
        TrainingPhase::MeasuringAfter => 4,
    });
    state.set_training_progress(p.done as f32 / p.total.max(1) as f32);
    state.set_training_minutes_left(
        p.seconds_left
            .map_or(-1, |s| i32::try_from(s / 60).unwrap_or(i32::MAX)),
    );
}

/// Exports the training data with the page's choices, on its own thread
/// (it reads and decrypts every selected dictation).
fn export_training_data(ctl: &Handle) {
    let ctl = Arc::clone(ctl);
    ctl.on_ui({
        let ctl = Arc::clone(&ctl);
        move |w| {
            let s = w.global::<SettingsState>();
            s.set_exporting(true);
            s.set_export_done(false);
            let folder = std::path::PathBuf::from(s.get_export_folder().as_str());
            let filter = medict_core::store::ExportFilter {
                only_recognition: s.get_export_only_corrected(),
                include_unreviewed: s.get_export_include_unreviewed(),
                split_max_secs: Some(medict_core::store::MAX_EXAMPLE_SECS),
                ..Default::default()
            }
            .last_days(u32::try_from(s.get_export_days()).unwrap_or(1).max(1));
            let spawned = std::thread::Builder::new()
                .name("export".into())
                .spawn(move || {
                    let result = match ctl.core() {
                        Some(core) => core.store().export(&folder, &filter),
                        None => return,
                    };
                    ctl.on_ui(move |w| {
                        let s = w.global::<SettingsState>();
                        match result {
                            Ok(sum) => {
                                s.set_export_error(SharedString::new());
                                s.set_export_dictations(
                                    i32::try_from(sum.dictations).unwrap_or(i32::MAX),
                                );
                                s.set_export_examples(
                                    i32::try_from(sum.examples).unwrap_or(i32::MAX),
                                );
                                s.set_export_minutes((sum.seconds / 60.0).ceil() as i32);
                                s.set_export_dir(sum.dir.display().to_string().into());
                            }
                            Err(e) => {
                                warn!("Export failed: {e:#}");
                                s.set_export_error(format!("{e:#}").into());
                            }
                        }
                        s.set_exporting(false);
                        s.set_export_done(true);
                    });
                });
            if let Err(e) = spawned {
                warn!("Starting the export: {e}");
                s.set_exporting(false);
            }
        }
    });
}

fn connect_advanced(ctl: &Handle, state: &SettingsState<'_>) {
    fn chunk(ctl: &Handle, field: ChunkField, value: i32) {
        ctl.change(move |s| s.chunking = bridge::set_chunk(s.chunking, field, value));
    }
    state.on_set_chunk_target({
        let ctl = Arc::clone(ctl);
        move |v| chunk(&ctl, ChunkField::Target, v)
    });
    state.on_set_chunk_min({
        let ctl = Arc::clone(ctl);
        move |v| chunk(&ctl, ChunkField::Min, v)
    });
    state.on_set_chunk_max({
        let ctl = Arc::clone(ctl);
        move |v| chunk(&ctl, ChunkField::Max, v)
    });
    state.on_set_chunk_pause({
        let ctl = Arc::clone(ctl);
        move |v| chunk(&ctl, ChunkField::Pause, v)
    });
    state.on_set_streaming_output({
        let ctl = Arc::clone(ctl);
        move |i| ctl.change(move |s| s.streaming_output = bridge::streaming_from_index(i))
    });
    state.on_set_paste_method({
        let ctl = Arc::clone(ctl);
        move |i| ctl.change(move |s| s.paste_method = bridge::paste_from_index(i))
    });
    state.on_refresh_engine({
        let ctl = Arc::clone(ctl);
        move || {
            ctl.job(|c| {
                if let Some(core) = c.core() {
                    core.convert_folders();
                }
                c.push_engine();
            })
        }
    });
    state.on_set_compute_device({
        let ctl = Arc::clone(ctl);
        move |i| {
            let key = with_ui(|ui| ui.compute_devices.borrow().get(i as usize).cloned());
            let Some(key) = key.flatten() else { return };
            ctl.change_engine(move |core| core.update_settings(|s| s.compute_device = key));
        }
    });
    state.on_set_lora({
        let ctl = Arc::clone(ctl);
        move |i, on| {
            let lora = with_ui(|ui| ui.loras.borrow().get(usize::try_from(i).ok()?).cloned());
            let Some(lora) = lora.flatten() else { return };
            ctl.change_engine(move |core| {
                let model = core.settings().model.context("no model is selected")?;
                core.choose_lora(&model, &lora, on)
            });
        }
    });
    state.on_open_lora_folder({
        let ctl = Arc::clone(ctl);
        move || ctl.change_engine(|core| open_folder(core.loras_dir()?))
    });
    state.on_inspect_target({
        let ctl = Arc::clone(ctl);
        move || inspect_target(&ctl)
    });
}

/// What a LoRA of the catalog does, its license and whose it is.
fn lora_details(l: &catalog::CatalogLora) -> String {
    let license = l.license.as_deref().map(|l| format!(" · {l}"));
    format!(
        "{}{} · {}",
        l.description,
        license.unwrap_or_default(),
        l.repository
    )
}

/// The diagnosis as the Advanced page shows it.
fn inspection(d: &TargetDiagnosis) -> TargetInspection {
    let (i, c) = (&d.info, &d.caps);
    let (verdict, backend) = match d.verdict() {
        Verdict::Anchor(b) => (0, format!("{b:?}")),
        Verdict::FocusHop => (1, String::new()),
        Verdict::NotepadOnly => (2, String::new()),
    };
    TargetInspection {
        process: format!("{} (pid {})", i.process_name, i.process_id).into(),
        window_class: d.window_class.as_str().into(),
        control_class: d.control_class.as_str().into(),
        control_type: format!("{} ({})", control_type_name(i.control_type), i.control_type).into(),
        automation_id: i.automation_id.as_str().into(),
        name: i.name.as_str().into(),
        elevated: c.elevated,
        win32_edit: c.win32_edit,
        uia_text: c.uia_text,
        value_pattern: match (c.value_pattern, c.value_read_only) {
            (false, _) => 0,
            (true, true) => 1,
            (true, false) => 2,
        },
        word: c.word,
        text_readable: c.text_readable,
        text_length: i32::try_from(c.text_len).unwrap_or(i32::MAX),
        caret_readable: c.caret_readable,
        verdict,
        backend: backend.into(),
    }
}

/// Counts down 3 s (time to click into the other app's field), then shows
/// the diagnosis. Its own thread: it waits on the other app.
fn inspect_target(ctl: &Handle) {
    let ctl = Arc::clone(ctl);
    let spawned = std::thread::Builder::new()
        .name("inspect-target".into())
        .spawn(move || {
            for left in (1..=3).rev() {
                ctl.on_ui(move |w| {
                    let s = w.global::<SettingsState>();
                    s.set_inspect_done(false);
                    s.set_inspect_countdown(left);
                });
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            let result = match ctl.core() {
                Some(core) => core.diagnose_focused(),
                None => return,
            };
            if let Ok(d) = &result {
                log::info!("Target diagnosis:\n{d}");
            }
            ctl.on_ui(move |w| {
                let s = w.global::<SettingsState>();
                match result {
                    Ok(d) => {
                        s.set_inspection(inspection(&d));
                        s.set_inspect_error(SharedString::new());
                    }
                    Err(e) => s.set_inspect_error(e.to_string().into()),
                }
                s.set_inspect_countdown(0);
                s.set_inspect_done(true);
            });
        });
    if let Err(e) = spawned {
        warn!("Starting the target inspection: {e}");
    }
}
