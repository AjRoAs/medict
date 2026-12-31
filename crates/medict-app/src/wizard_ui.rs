//! The first-run wizard's behaviour: fills `WizardState` from `Core` and
//! turns its callbacks into core calls.
//!
//! Same threading rules as the settings window: Slint callbacks never block;
//! blocking `Core` calls go to one ordered worker (`jobs::spawn_worker`), and
//! results return through `upgrade_in_event_loop`. The model rows come from
//! the settings bridge, and the choice of steps and of the recommended model
//! is in `wizard.rs`.

use crate::jobs::Job;
use crate::settings_bridge as bridge;
use crate::settings_ui::model_row;
use crate::wizard::{recommend, Facts, Step};
use crate::{permissions, ModelRow, WizardState, WizardWindow};
use log::{debug, warn};
use medict_core::{Core, CoreEvent, DictationInput, DictationState, InputSource, NoticeCode};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// What the rest of the app holds.
pub type Handle = Arc<Ctl>;

pub struct Ctl {
    core: Weak<Core>,
    ui: slint::Weak<WizardWindow>,
    jobs: Mutex<Sender<Job>>,
    /// Last download fraction (0..1) per model.
    progress: Mutex<HashMap<String, f32>>,
    /// The model the user asked to download; selected once it is on disk.
    wanted: Mutex<Option<String>>,
}

/// State that only the UI thread touches.
struct Ui {
    recommended: Rc<VecModel<ModelRow>>,
    alternatives: Rc<VecModel<ModelRow>>,
    /// Re-checks the permissions while the wizard is open.
    _timer: slint::Timer,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&Ui) -> R) -> Option<R> {
    UI.with(|u| u.borrow().as_ref().map(f))
}

/// Whether the wizard should open at startup: no model is selected.
pub fn needed(core: &Core) -> bool {
    core.settings().model.is_none()
}

/// Sets up the window. Call on the UI thread, after `Core::start`.
pub fn install(window: &WizardWindow, core: Weak<Core>) -> Handle {
    let ctl = Arc::new(Ctl {
        core,
        ui: window.as_weak(),
        jobs: Mutex::new(crate::jobs::spawn_worker("wizard-worker")),
        progress: Mutex::new(HashMap::new()),
        wanted: Mutex::new(None),
    });

    let timer = slint::Timer::default();
    {
        let ui = window.as_weak();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(1000),
            move || {
                if let Some(w) = ui.upgrade() {
                    if w.window().is_visible() {
                        push_permissions(&w);
                    }
                }
            },
        );
    }
    let ui = Ui {
        recommended: Rc::new(VecModel::default()),
        alternatives: Rc::new(VecModel::default()),
        _timer: timer,
    };
    let state = window.global::<WizardState>();
    state.set_recommended(ModelRc::from(Rc::clone(&ui.recommended)));
    state.set_alternatives(ModelRc::from(Rc::clone(&ui.alternatives)));
    state.set_step_count(Step::COUNT as i32);
    UI.with(|u| *u.borrow_mut() = Some(ui));

    connect(&ctl, &state);
    ctl
}

/// Opens the wizard at its first step. UI thread.
pub fn show(ctl: &Handle) {
    let Some(w) = ctl.ui.upgrade() else { return };
    let s = w.global::<WizardState>();
    s.set_step(Step::Welcome.index());
    s.set_test_text("".into());
    s.set_last_result("".into());
    s.set_show_alternatives(false);
    s.set_error_kind(0);
    push_permissions(&w);
    ctl.refresh();
    if let Err(e) = w.show() {
        warn!("Showing the wizard: {e}");
    }
}

fn push_permissions(w: &WizardWindow) {
    let s = w.global::<WizardState>();
    s.set_permissions_needed(permissions::required());
    s.set_microphone_granted(permissions::microphone_granted());
    s.set_accessibility_granted(permissions::accessibility_granted());
}

impl Ctl {
    fn job(self: &Arc<Self>, f: impl FnOnce(&Arc<Ctl>) + Send + 'static) {
        let me = Arc::clone(self);
        let tx = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if tx.send(Box::new(move || f(&me))).is_err() {
            warn!("The wizard worker is gone");
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    fn on_ui(&self, f: impl FnOnce(&WizardWindow) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(move |w| f(&w));
    }

    fn fail(&self, kind: i32, detail: String) {
        self.on_ui(move |w| {
            let s = w.global::<WizardState>();
            s.set_error_kind(kind);
            s.set_error_detail(detail.into());
        });
    }

    pub fn refresh(self: &Arc<Self>) {
        self.push_models();
        self.push_nav();
        self.push_shortcut();
    }

    fn push_shortcut(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let shortcut = core.settings().shortcut;
        self.on_ui(move |w| w.global::<WizardState>().set_shortcut(shortcut.into()));
    }

    /// "Next" and its label follow the step and what the core says.
    fn push_nav(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let facts = Facts {
            model_selected: core.settings().model.is_some(),
        };
        self.on_ui(move |w| set_nav(w, facts));
    }

    fn push_models(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let models = core.models();
        let selected = core.settings().model;
        let loaded = core.loaded_model();
        let language = core.active_profile().language;
        drop(core);
        let progress = {
            let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            p.retain(|id, _| models.iter().any(|m| &m.id == id && m.is_downloading));
            p.clone()
        };
        let choice = recommend(&models, &language);
        let rows = bridge::model_rows(&models, selected.as_deref(), loaded.as_deref(), &progress);
        let pick = |ids: &[String]| -> Vec<ModelRow> {
            ids.iter()
                .filter_map(|id| rows.iter().find(|r| &r.id == id).cloned())
                .map(model_row)
                .collect()
        };
        let primary: Vec<String> = choice.primary.into_iter().collect();
        let (primary, others) = (pick(&primary), pick(&choice.alternatives));
        self.on_ui(move |w| {
            w.global::<WizardState>().set_language(language.into());
            with_ui(|ui| {
                ui.recommended.set_vec(primary);
                ui.alternatives.set_vec(others);
            });
        });
    }

    /// Once the model the user asked for is on disk, selects it.
    fn select_wanted(self: &Arc<Self>) {
        let Some(core) = self.core() else { return };
        let Some(id) = self
            .wanted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return;
        };
        let ready = core.models().iter().any(|m| m.id == id && m.is_downloaded);
        if !ready || core.settings().model.as_deref() == Some(id.as_str()) {
            return;
        }
        *self.wanted.lock().unwrap_or_else(|e| e.into_inner()) = None;
        drop(core);
        self.job(move |c| {
            if let Some(Err(e)) = c.core().map(|core| core.select_model(&id)) {
                c.fail(2, format!("{e:#}"));
            }
        });
    }

    /// Events from the app's wiring thread.
    pub fn core_event(self: &Arc<Self>, event: &CoreEvent) {
        match event {
            CoreEvent::ModelsChanged | CoreEvent::SettingsChanged => {
                self.push_models();
                self.push_nav();
                self.select_wanted();
                if matches!(event, CoreEvent::SettingsChanged) {
                    self.push_shortcut();
                }
            }
            CoreEvent::DownloadProgress { model, done, total } => {
                let fraction = bridge::download_fraction(*done, *total);
                let previous = self
                    .progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(model.clone(), fraction);
                if previous.is_some_and(|p| (fraction - p).abs() < 0.005 && fraction < 1.0) {
                    return;
                }
                let model = model.clone();
                self.on_ui(move |_| {
                    with_ui(|ui| {
                        for rows in [&ui.recommended, &ui.alternatives] {
                            for i in 0..rows.row_count() {
                                if let Some(mut row) = rows.row_data(i) {
                                    if row.id == model.as_str() {
                                        row.progress = fraction;
                                        row.downloading = true;
                                        rows.set_row_data(i, row);
                                    }
                                }
                            }
                        }
                    });
                });
            }
            CoreEvent::Pasted { text } => {
                let text = text.clone();
                self.on_ui(move |w| w.global::<WizardState>().set_last_result(text.into()));
            }
            CoreEvent::State(state) => {
                let value = match state {
                    DictationState::Idle => 0,
                    DictationState::Recording => 1,
                    DictationState::Transcribing | DictationState::Pasting => 2,
                };
                self.on_ui(move |w| w.global::<WizardState>().set_dictation(value));
            }
            CoreEvent::Notice(n) => {
                let kind = match n.code {
                    NoticeCode::DownloadFailed => 1,
                    NoticeCode::ModelLoadFailed => 2,
                    _ => return,
                };
                debug!("Wizard shows notice {:?}", n.code);
                self.fail(kind, n.detail.clone().unwrap_or_default());
            }
            CoreEvent::NoticeCleared(NoticeCode::DownloadFailed | NoticeCode::ModelLoadFailed) => {
                self.on_ui(|w| w.global::<WizardState>().set_error_kind(0));
            }
            _ => {}
        }
    }
}

fn set_nav(w: &WizardWindow, facts: Facts) {
    let s = w.global::<WizardState>();
    let step = Step::from_index(s.get_step());
    s.set_can_next(step.can_next(facts));
    s.set_last_step(step.is_last());
}

fn connect(ctl: &Handle, state: &WizardState<'_>) {
    let clear_error = {
        let ui = ctl.ui.clone();
        move || {
            if let Some(w) = ui.upgrade() {
                w.global::<WizardState>().set_error_kind(0);
            }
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
    state.on_download_model({
        let (ctl, clear) = (Arc::clone(ctl), clear_error.clone());
        move |id| {
            clear();
            let id = id.to_string();
            *ctl.wanted.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
            ctl.job(move |c| {
                if let Some(core) = c.core() {
                    core.download_model(&id);
                }
            });
        }
    });
    state.on_cancel_download({
        let (ctl, clear) = (Arc::clone(ctl), clear_error.clone());
        move |id| {
            clear();
            *ctl.wanted.lock().unwrap_or_else(|e| e.into_inner()) = None;
            let id = id.to_string();
            ctl.job(move |c| {
                if let Some(Err(e)) = c.core().map(|core| core.cancel_download(&id)) {
                    c.fail(1, format!("{e:#}"));
                }
                c.push_models();
            });
        }
    });
    state.on_select_model({
        let (ctl, clear) = (Arc::clone(ctl), clear_error);
        move |id| {
            clear();
            let id = id.to_string();
            ctl.job(move |c| {
                if let Some(Err(e)) = c.core().map(|core| core.select_model(&id)) {
                    c.fail(2, format!("{e:#}"));
                }
            });
        }
    });
    state.on_next({
        let ctl = Arc::clone(ctl);
        move || {
            let Some(w) = ctl.ui.upgrade() else { return };
            let s = w.global::<WizardState>();
            if !s.get_can_next() {
                return;
            }
            match Step::from_index(s.get_step()).next() {
                Some(next) => {
                    s.set_step(next.index());
                    push_permissions(&w);
                    ctl.push_nav();
                }
                None => {
                    // Finished: the app lives on in the tray.
                    let _ = w.hide();
                }
            }
        }
    });
    state.on_back({
        let ctl = Arc::clone(ctl);
        move || {
            let Some(w) = ctl.ui.upgrade() else { return };
            let s = w.global::<WizardState>();
            if let Some(prev) = Step::from_index(s.get_step()).back() {
                s.set_step(prev.index());
                ctl.push_nav();
            }
        }
    });
    state.on_toggle_dictation({
        let ctl = Arc::clone(ctl);
        move || {
            ctl.job(move |c| {
                if let Some(core) = c.core() {
                    core.input(DictationInput::Toggle(InputSource::Tray));
                }
            });
        }
    });
    state.on_open_microphone_settings(permissions::open_microphone_settings);
    state.on_open_accessibility_settings(permissions::open_accessibility_settings);
}
