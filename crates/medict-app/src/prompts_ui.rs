//! The "Vocabulary and prompts" window: edits what each profile sends to the
//! speech model besides the audio and shows what one model makes of it.
//!
//! Everything here runs on the UI thread except the jobs (reading from and
//! saving to `Core`, counting tokens), which go to one ordered worker.

use crate::jobs::{spawn_worker, Job};
use crate::settings_bridge as bridge;
use crate::{
    ContextFit, EditorProfile, PromptItem, PromptPack, PromptSlot, PromptWord, PromptsState,
    PromptsWindow,
};
use log::warn;
use medict_core::models::ModelInfo;
use medict_core::prompts::{
    Accepts, EnginePrompt, PromptCounter, PromptFit, WHISPER_PROMPT_TOKENS,
};
use medict_core::text::packs;
use medict_core::{Core, CoreEvent, Profile, PromptLibrary, PromptText};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};

/// How many terms the preview spells out.
const SHOWN_TERMS: usize = 14;

/// The profiles and the saved texts being edited, next to what is stored.
#[derive(Default)]
struct Draft {
    stored: Vec<Profile>,
    profiles: Vec<Profile>,
    stored_library: PromptLibrary,
    library: PromptLibrary,
}

/// The profile fields this window owns; the settings window has the others.
fn copy_owned(from: &Profile, to: &mut Profile) {
    to.vocabulary = from.vocabulary.clone();
    to.packs = from.packs.clone();
    to.context = from.context.clone();
    to.instructions = from.instructions.clone();
}

/// Readies the stored profile `new` to take the unsaved edits of `draft`
/// (made over `old`): it shows the mode they were made in, even if another
/// is in use by now. `false` when that mode is gone, and the edits with it.
pub(crate) fn takes_edits(new: &mut Profile, old: &Profile, draft: &Profile) -> bool {
    draft == old
        || new.use_mode(&draft.mode)
        // Not there but as many as before: it has another name.
        || new.modes().len() == old.modes().len()
}

/// Saves with `copy` the edits of `edited` into the mode they were made in,
/// whichever is in use.
pub(crate) fn save_edits(
    core: &Core,
    edited: &Profile,
    copy: fn(&Profile, &mut Profile),
) -> anyhow::Result<()> {
    let mut found = false;
    core.update_profile(&edited.id, |p| {
        found = p.edit_mode(&edited.mode, |p| copy(edited, p));
    })?;
    anyhow::ensure!(found, "the mode no longer exists");
    Ok(())
}

impl Draft {
    /// Takes what is stored now, keeping the fields edited here.
    fn refresh(&mut self, mut stored: Vec<Profile>, library: PromptLibrary) {
        self.profiles = stored
            .iter_mut()
            .map(|new| {
                let find = |list: &[Profile]| list.iter().find(|p| p.id == new.id).cloned();
                if let (Some(old), Some(draft)) = (find(&self.stored), find(&self.profiles)) {
                    if !takes_edits(new, &old, &draft) {
                        return new.clone();
                    }
                    let mut next = new.clone();
                    macro_rules! keep_edited {
                        ($($field:ident),*) => {
                            $(if draft.$field != old.$field {
                                next.$field = draft.$field;
                            })*
                        };
                    }
                    keep_edited!(vocabulary, packs, context, instructions);
                    return next;
                }
                new.clone()
            })
            .collect();
        if self.library == self.stored_library {
            self.library = library.clone();
        }
        self.stored = stored;
        self.stored_library = library;
    }

    fn discard(&mut self) {
        self.profiles = self.stored.clone();
        self.library = self.stored_library.clone();
    }

    /// The profiles with unsaved changes.
    fn changed(&self) -> Vec<Profile> {
        self.profiles
            .iter()
            .filter(|p| !self.stored.contains(p))
            .cloned()
            .collect()
    }

    fn dirty(&self) -> bool {
        self.library != self.stored_library || self.profiles != self.stored
    }

    fn remove_context(&mut self, id: &str) {
        self.library.contexts.retain(|t| t.id != id);
        for p in &mut self.profiles {
            if p.context.as_deref() == Some(id) {
                p.context = None;
            }
        }
    }

    fn remove_instruction(&mut self, id: &str) {
        self.library.instructions.retain(|t| t.id != id);
        for p in &mut self.profiles {
            p.instructions.retain(|_, chosen| chosen != id);
        }
    }
}

/// Adds the comma-separated `text` to `words`, without repeats.
pub(crate) fn add_words(words: &mut Vec<String>, text: &str) {
    for word in text.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        if !words
            .iter()
            .any(|w| w.to_lowercase() == word.to_lowercase())
        {
            words.push(word.to_string());
        }
    }
}

/// Adds an empty text called `name` and returns its id.
fn add_text(texts: &mut Vec<PromptText>, name: &str) -> String {
    let ids: Vec<String> = texts.iter().map(|t| t.id.clone()).collect();
    let id = bridge::profile_id_for(name, &ids);
    texts.push(PromptText {
        id: id.clone(),
        name: name.to_string(),
        text: String::new(),
    });
    id
}

/// How many terms of each pack of `profile` are among the first `kept` sent.
fn kept_per_pack(profile: &Profile, kept: usize) -> Vec<(String, usize)> {
    let mut upto = Profile {
        packs: Vec::new(),
        ..profile.clone()
    };
    let mut start = upto.engine_vocabulary().len();
    profile
        .packs
        .iter()
        .map(|id| {
            upto.packs.push(id.clone());
            let end = upto.engine_vocabulary().len();
            let n = kept.clamp(start, end) - start;
            start = end;
            (id.clone(), n)
        })
        .collect()
}

fn slot_of(model: &ModelInfo) -> PromptSlot {
    let accepts = model.accepts();
    match model.family.as_str() {
        "whisper" => PromptSlot::Previous,
        "qwen3_asr" => PromptSlot::System,
        "canary_qwen" => PromptSlot::Request,
        _ if accepts.instruction => PromptSlot::Request,
        _ if accepts.vocabulary => PromptSlot::Phrases,
        _ => PromptSlot::None,
    }
}

/// What one refresh reads from the core.
struct Stored {
    profiles: Vec<Profile>,
    library: PromptLibrary,
    active_profile: String,
    in_use: Option<String>,
    models: Vec<ModelInfo>,
}

impl Stored {
    fn read(core: &Core) -> Stored {
        let settings = core.settings();
        Stored {
            profiles: core.profiles(),
            library: settings.prompts,
            active_profile: core.active_profile().id,
            in_use: settings.model,
            models: core
                .models()
                .into_iter()
                .filter(|m| m.is_downloaded)
                .collect(),
        }
    }
}

/// The last count, and the model and profile it was for. `fit` is `None`
/// when the model's tokenizer could not be read.
struct Counted {
    model: String,
    profile: String,
    fit: Option<PromptFit>,
}

/// The tokenizer of the last model counted with (`None`: unreadable).
type Counter = Arc<Mutex<Option<(String, Option<PromptCounter>)>>>;

struct Ui {
    window: PromptsWindow,
    core: Weak<Core>,
    jobs: Sender<Job>,
    draft: Draft,
    /// The downloaded models.
    models: Vec<ModelInfo>,
    in_use: Option<String>,
    active_profile: String,
    /// The model and profile shown (ids).
    model: String,
    profile: String,
    counter: Counter,
    counted: Option<Counted>,
    /// Number of the last count asked for; older ones are dropped.
    count: Arc<AtomicU64>,
    /// The texts loaded in the two editors.
    editing: (Option<String>, Option<String>),
    words: Rc<VecModel<PromptWord>>,
    packs: Rc<VecModel<PromptPack>>,
    contexts: Rc<VecModel<PromptItem>>,
    instructions: Rc<VecModel<PromptItem>>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with(f: impl FnOnce(&mut Ui)) {
    UI.with(|u| {
        if let Some(ui) = u.borrow_mut().as_mut() {
            f(ui);
        }
    });
}

/// [`with`], from any thread.
fn later(f: impl FnOnce(&mut Ui) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with(f));
}

/// Makes `model` hold `rows`, touching only the rows that changed so the
/// others keep the keyboard focus.
pub(crate) fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, row) in rows.into_iter().enumerate() {
        match model.row_data(i) {
            Some(old) if old == row => {}
            Some(_) => model.set_row_data(i, row),
            None => model.push(row),
        }
    }
}

pub(crate) fn strings(items: impl Iterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from_iter(items.map(SharedString::from)))
}

/// Sets up the window (hidden). Call on the UI thread.
pub fn install(window: PromptsWindow, core: Weak<Core>) {
    let ui = Ui {
        core,
        jobs: spawn_worker("prompts-worker"),
        draft: Draft::default(),
        models: Vec::new(),
        in_use: None,
        active_profile: String::new(),
        model: String::new(),
        profile: String::new(),
        counter: Arc::default(),
        counted: None,
        count: Arc::default(),
        editing: (None, None),
        words: Rc::default(),
        packs: Rc::default(),
        contexts: Rc::default(),
        instructions: Rc::default(),
        window,
    };
    let state = ui.window.global::<PromptsState>();
    state.set_words(ModelRc::from(Rc::clone(&ui.words)));
    state.set_packs(ModelRc::from(Rc::clone(&ui.packs)));
    state.set_contexts(ModelRc::from(Rc::clone(&ui.contexts)));
    state.set_instructions(ModelRc::from(Rc::clone(&ui.instructions)));
    connect(&state);
    UI.with(|u| *u.borrow_mut() = Some(ui));
}

/// Opens the window on the profile `id`, for the model in use.
pub fn show(id: &str) {
    with(|ui| {
        ui.profile = id.to_string();
        ui.model.clear();
        ui.refresh();
        if let Err(e) = ui.window.show() {
            warn!("Showing the vocabulary window: {e}");
        }
    });
}

/// Follows changes made elsewhere while the window is open.
pub fn core_event(event: &CoreEvent) {
    if matches!(
        event,
        CoreEvent::SettingsChanged | CoreEvent::ProfilesChanged | CoreEvent::ModelsChanged
    ) {
        later(|ui| {
            if ui.window.window().is_visible() {
                ui.refresh();
            }
        });
    }
}

fn connect(state: &PromptsState<'_>) {
    state.on_select_model(|i| {
        with(|ui| {
            if let Some(m) = ui.models.get(i as usize) {
                ui.model = m.id.clone();
                ui.changed();
            }
        });
    });
    state.on_select_instruction_model(|i| {
        with(|ui| {
            let model = ui.models.iter().filter(|m| m.accepts().instruction);
            if let Some(m) = model.clone().nth(i as usize) {
                ui.model = m.id.clone();
                ui.changed();
            }
        });
    });
    state.on_select_profile(|i| {
        with(|ui| {
            if let Some(p) = ui.draft.profiles.get(i as usize) {
                ui.profile = p.id.clone();
                ui.changed();
            }
        });
    });
    state.on_add_words(|text| edit(|p, _| add_words(&mut p.vocabulary, &text)));
    state.on_move_word(|from, to| {
        edit(|p, _| {
            let (from, to) = (from as usize, to as usize);
            if from < p.vocabulary.len() && to < p.vocabulary.len() {
                p.vocabulary.swap(from, to);
            }
        });
    });
    state.on_remove_word(|i| {
        edit(|p, _| {
            if (i as usize) < p.vocabulary.len() {
                p.vocabulary.remove(i as usize);
            }
        });
    });
    state.on_toggle_pack(|i, on| {
        edit(|p, _| {
            let on_now = |id: &&&str| p.packs.iter().any(|x| x == **id);
            p.packs = packs::PACK_IDS
                .iter()
                .enumerate()
                .filter(|(at, id)| if *at == i as usize { on } else { on_now(id) })
                .map(|(_, id)| id.to_string())
                .collect();
        });
    });
    state.on_packs_off(|| edit(|p, _| p.packs.clear()));
    state.on_choose_context(|i| {
        with(|ui| {
            let id = ui.draft.library.contexts.get(i as usize);
            let id = id.map(|t| t.id.clone());
            if let Some(p) = ui.profile_mut() {
                p.context = id;
            }
            ui.changed();
        });
    });
    state.on_choose_instruction(|i| {
        with(|ui| {
            let id = ui.draft.library.instructions.get(i as usize);
            let id = id.map(|t| t.id.clone());
            ui.set_instruction(id);
            ui.changed();
        });
    });
    state.on_add_context(|| {
        with(|ui| {
            let name = ui.state().get_new_context_name();
            let id = add_text(&mut ui.draft.library.contexts, &name);
            if let Some(p) = ui.profile_mut() {
                p.context = Some(id);
            }
            ui.changed();
        });
    });
    state.on_add_instruction(|| {
        with(|ui| {
            let name = ui.state().get_new_instruction_name();
            let id = add_text(&mut ui.draft.library.instructions, &name);
            ui.set_instruction(Some(id));
            ui.changed();
        });
    });
    state.on_remove_context(|| {
        with(|ui| {
            if let Some(id) = ui.editing.0.clone() {
                ui.draft.remove_context(&id);
                ui.changed();
            }
        });
    });
    state.on_remove_instruction(|| {
        with(|ui| {
            if let Some(id) = ui.editing.1.clone() {
                ui.draft.remove_instruction(&id);
                ui.changed();
            }
        });
    });
    state.on_context_edited(|| {
        with(|ui| {
            let s = ui.state();
            let (name, text) = (s.get_context_edit_name(), s.get_context_edit_text());
            let id = ui.editing.0.clone();
            store_text(&mut ui.draft.library.contexts, id, &name, &text);
            ui.changed();
        });
    });
    state.on_instruction_edited(|| {
        with(|ui| {
            let s = ui.state();
            let name = s.get_instruction_edit_name();
            let text = s.get_instruction_edit_text();
            let id = ui.editing.1.clone();
            store_text(&mut ui.draft.library.instructions, id, &name, &text);
            ui.changed();
        });
    });
    state.on_save(|| with(Ui::save));
    state.on_discard(|| {
        with(|ui| {
            ui.draft.discard();
            ui.editing = (None, None);
            ui.state().set_error(SharedString::new());
            ui.changed();
        });
    });
}

/// Changes the profile shown.
fn edit(f: impl FnOnce(&mut Profile, &mut PromptLibrary)) {
    with(|ui| {
        let id = ui.profile.clone();
        let Draft {
            profiles, library, ..
        } = &mut ui.draft;
        if let Some(p) = profiles.iter_mut().find(|p| p.id == id) {
            f(p, library);
        }
        ui.changed();
    });
}

fn store_text(texts: &mut [PromptText], id: Option<String>, name: &str, text: &str) {
    if let Some(t) = texts.iter_mut().find(|t| Some(&t.id) == id.as_ref()) {
        t.name = name.to_string();
        t.text = text.to_string();
    }
}

impl Ui {
    fn state(&self) -> PromptsState<'_> {
        self.window.global()
    }

    fn profile_mut(&mut self) -> Option<&mut Profile> {
        let id = &self.profile;
        self.draft.profiles.iter_mut().find(|p| &p.id == id)
    }

    fn model_shown(&self) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.id == self.model)
    }

    fn set_instruction(&mut self, id: Option<String>) {
        let model = self.model.clone();
        if let Some(p) = self.profile_mut() {
            match id {
                Some(id) => p.instructions.insert(model, id),
                None => p.instructions.remove(&model),
            };
        }
    }

    fn job(&self, f: impl FnOnce() + Send + 'static) {
        if self.jobs.send(Box::new(f)).is_err() {
            warn!("The vocabulary window's worker is gone");
        }
    }

    /// Reads what is stored again and shows it.
    fn refresh(&self) {
        let core = self.core.clone();
        self.job(move || {
            let Some(stored) = core.upgrade().map(|core| Stored::read(&core)) else {
                return;
            };
            later(move |ui| ui.load(stored));
        });
    }

    fn load(&mut self, stored: Stored) {
        self.draft.refresh(stored.profiles, stored.library);
        self.models = stored.models;
        self.in_use = stored.in_use;
        self.active_profile = stored.active_profile;
        let known = |id: &str| self.models.iter().any(|m| m.id == id);
        if !known(&self.model) {
            let in_use = self.in_use.clone().filter(|id| known(id));
            self.model = in_use
                .or_else(|| self.models.first().map(|m| m.id.clone()))
                .unwrap_or_default();
        }
        if !self.draft.profiles.iter().any(|p| p.id == self.profile) {
            self.profile = self.active_profile.clone();
        }
        self.changed();
    }

    /// Something changed: shows it and counts the space again.
    fn changed(&mut self) {
        self.request_count();
        self.render();
    }

    /// Saves the texts first, so no profile points to one that isn't there.
    fn save(&mut self) {
        let s = self.state();
        let names = [s.get_new_context_name(), s.get_new_instruction_name()];
        s.set_error(SharedString::new());
        let library = &mut self.draft.library;
        for (texts, default) in [&mut library.contexts, &mut library.instructions]
            .into_iter()
            .zip(names)
        {
            for t in texts.iter_mut() {
                t.name = match t.name.trim() {
                    "" => default.to_string(),
                    name => name.to_string(),
                };
            }
        }
        // The editors show the trimmed names.
        self.editing = (None, None);
        self.render();

        let library = self.draft.library.clone();
        let library_changed = library != self.draft.stored_library;
        let profiles = self.draft.changed();
        let core = self.core.clone();
        self.job(move || {
            let Some(core) = core.upgrade() else { return };
            let save = || -> anyhow::Result<()> {
                if library_changed {
                    core.update_settings(|s| s.prompts = library)?;
                }
                for edited in &profiles {
                    save_edits(&core, edited, copy_owned)?;
                }
                Ok(())
            };
            let error = save().err();
            let stored = Stored::read(&core);
            later(move |ui| {
                if let Some(e) = error {
                    warn!("Saving the vocabulary and prompts: {e:#}");
                    ui.state().set_error(format!("{e:#}").into());
                }
                ui.load(stored);
            });
        });
    }

    /// Counts the space used with the model's own tokenizer, for the models
    /// whose vocabulary and context share one.
    fn request_count(&mut self) {
        let asked = self.count.fetch_add(1, Ordering::AcqRel) + 1;
        let Some(model) = self.model_shown().filter(|m| m.family == "whisper") else {
            self.counted = None;
            return;
        };
        let Some(profile) = self.draft.profiles.iter().find(|p| p.id == self.profile) else {
            return;
        };
        let (model_id, accepts) = (model.id.clone(), model.accepts());
        let resolve =
            |p: &Profile| EnginePrompt::resolve(p, &self.draft.library, &model_id, accepts);
        let prompt = resolve(profile);
        let own = Profile {
            packs: Vec::new(),
            ..profile.clone()
        };
        let own = resolve(&own).vocabulary.len();
        let profile_id = profile.id.clone();
        let (core, counter) = (self.core.clone(), Arc::clone(&self.counter));
        let count = Arc::clone(&self.count);
        self.job(move || {
            if count.load(Ordering::Acquire) != asked {
                return;
            }
            let mut cached = counter.lock().unwrap_or_else(|e| e.into_inner());
            if cached.as_ref().is_none_or(|(id, _)| id != &model_id) {
                let Some(core) = core.upgrade() else { return };
                let opened = core.prompt_counter(&model_id);
                let opened = opened.inspect_err(|e| warn!("Counting for {model_id}: {e:#}"));
                *cached = Some((model_id.clone(), opened.ok()));
            }
            let counter = cached.as_ref().and_then(|(_, c)| c.as_ref());
            let fit = counter.and_then(|c| {
                c.fit(&prompt, own)
                    .inspect_err(|e| warn!("Counting for {model_id}: {e:#}"))
                    .ok()
            });
            later(move |ui| {
                if ui.count.load(Ordering::Acquire) == asked {
                    ui.counted = Some(Counted {
                        model: model_id,
                        profile: profile_id,
                        fit,
                    });
                    ui.render();
                }
            });
        });
    }

    /// Shows the draft.
    fn render(&mut self) {
        let s = self.window.global::<PromptsState>();
        let library = &self.draft.library;
        let Some(at) = self
            .draft
            .profiles
            .iter()
            .position(|p| p.id == self.profile)
        else {
            return;
        };
        let profile = &self.draft.profiles[at];
        let model = self.model_shown();
        // With no model to check against, vocabulary and context can still
        // be written; an instruction belongs to a model.
        let accepts = model.map_or(
            Accepts {
                vocabulary: true,
                context: true,
                instruction: false,
            },
            ModelInfo::accepts,
        );
        let slot = model.map_or(PromptSlot::None, slot_of);
        let prompt = EnginePrompt::resolve(profile, library, &self.model, accepts);

        // Model.
        s.set_models(strings(self.models.iter().map(|m| m.name.clone())));
        s.set_model_index(
            self.models
                .iter()
                .position(|m| m.id == self.model)
                .map_or(-1, |i| i as i32),
        );
        s.set_has_model(model.is_some());
        s.set_model_name(model.map(|m| m.name.as_str()).unwrap_or_default().into());
        s.set_in_use(model.is_some_and(|m| self.in_use.as_ref() == Some(&m.id)));
        s.set_slot(slot);
        s.set_takes_vocabulary(accepts.vocabulary);
        s.set_takes_context(accepts.context);
        s.set_takes_instruction(accepts.instruction);
        let instructed = self.models.iter().filter(|m| m.accepts().instruction);
        s.set_instruction_models(strings(instructed.map(|m| m.name.clone())));

        // Profiles.
        s.set_profiles(ModelRc::new(VecModel::from_iter(
            self.draft.profiles.iter().map(|p| EditorProfile {
                name: p.name.as_str().into(),
                language: bridge::language_index(&p.language),
                mode: p.mode.as_str().into(),
                active: p.id == self.active_profile,
            }),
        )));
        s.set_profile_index(at as i32);

        // Vocabulary, with what fits when the model has little room.
        let counted = self
            .counted
            .as_ref()
            .filter(|c| c.model == self.model && c.profile == self.profile);
        let fit = counted.and_then(|c| c.fit.as_ref());
        let vocabulary = profile.engine_vocabulary();
        let kept = fit.map_or(vocabulary.len(), |f| f.terms.min(vocabulary.len()));
        let cut = kept < vocabulary.len();
        s.set_terms_total(vocabulary.len() as i32);
        s.set_terms_kept(kept as i32);
        s.set_terms_cut(cut);
        let fits: HashSet<String> = vocabulary[..kept]
            .iter()
            .map(|t| t.to_lowercase())
            .collect();
        sync(
            &self.words,
            profile
                .vocabulary
                .iter()
                .map(|w| PromptWord {
                    text: w.as_str().into(),
                    out: cut && !fits.contains(&w.to_lowercase()),
                })
                .collect(),
        );
        let per_pack = kept_per_pack(profile, kept);
        sync(
            &self.packs,
            packs::PACK_IDS
                .iter()
                .map(|id| {
                    let terms = packs::terms(id, &profile.language);
                    let kept = per_pack.iter().find(|(pack, _)| pack == id);
                    PromptPack {
                        on: kept.is_some(),
                        total: terms.len() as i32,
                        kept: kept.map_or(0, |(_, n)| *n as i32),
                        terms: terms.join(", ").into(),
                    }
                })
                .collect(),
        );

        // Saved texts and their editors.
        let items = |texts: &[PromptText]| -> Vec<PromptItem> {
            texts
                .iter()
                .map(|t| PromptItem {
                    name: t.name.as_str().into(),
                    text: t.text.replace('\n', " ").into(),
                })
                .collect()
        };
        sync(&self.contexts, items(&library.contexts));
        sync(&self.instructions, items(&library.instructions));
        let chosen = |texts: &[PromptText], id: Option<&String>| {
            let at = texts.iter().position(|t| Some(&t.id) == id);
            (at.map_or(-1, |i| i as i32), at.map(|i| texts[i].clone()))
        };
        let (index, context) = chosen(&library.contexts, profile.context.as_ref());
        s.set_context_index(index);
        let (index, instruction) =
            chosen(&library.instructions, profile.instructions.get(&self.model));
        s.set_instruction_index(index);
        // Only another text is loaded: the one being typed stays as it is.
        let editing = (
            context.as_ref().map(|t| t.id.clone()),
            instruction.as_ref().map(|t| t.id.clone()),
        );
        let (context, instruction) = (context.unwrap_or_default(), instruction.unwrap_or_default());
        if editing.0 != self.editing.0 {
            s.set_context_edit_name(context.name.as_str().into());
            s.set_context_edit_text(context.text.as_str().into());
        }
        if editing.1 != self.editing.1 {
            s.set_instruction_edit_name(instruction.name.as_str().into());
            s.set_instruction_edit_text(instruction.text.as_str().into());
        }
        // A chosen text with nothing in it does nothing, and shows so.
        let named = |name: &str, default: SharedString| match name.trim() {
            "" => default,
            name => name.into(),
        };
        s.set_context_name(if context.text.trim().is_empty() {
            SharedString::new()
        } else {
            named(&context.name, s.get_new_context_name())
        });
        s.set_instruction_name(if prompt.instruction.is_none() {
            SharedString::new()
        } else {
            named(&instruction.name, s.get_new_instruction_name())
        });
        s.set_context_fit(match fit {
            Some(f) if f.context_cut && f.context_tokens == 0 => ContextFit::Out,
            Some(f) if f.context_cut => ContextFit::Partly,
            _ => ContextFit::Whole,
        });

        // What the model receives.
        s.set_counted(fit.is_some());
        s.set_count_failed(counted.is_some_and(|c| c.fit.is_none()));
        s.set_tokens_max(WHISPER_PROMPT_TOKENS as i32);
        let (own, pack, ctx) = fit.map_or((0, 0, 0), |f| {
            (f.own_tokens, f.pack_tokens, f.context_tokens)
        });
        let share = |n: usize| n as f32 / WHISPER_PROMPT_TOKENS as f32;
        s.set_tokens_used((own + pack + ctx) as i32);
        s.set_share_own(share(own));
        s.set_share_packs(share(pack));
        s.set_share_context(share(ctx));
        let sent = &prompt.vocabulary[..kept.min(prompt.vocabulary.len())];
        let separator = if slot == PromptSlot::System {
            " "
        } else {
            ", "
        };
        let mut terms = sent[..sent.len().min(SHOWN_TERMS)].join(separator);
        if slot == PromptSlot::Request && !terms.is_empty() {
            terms.insert_str(0, "Keywords: ");
        }
        s.set_sent_terms(terms.into());
        s.set_sent_more(sent.len().saturating_sub(SHOWN_TERMS) as i32);
        s.set_sent_text(match (&prompt.instruction, fit) {
            (Some(instruction), _) => instruction.as_str().into(),
            (None, Some(f)) if f.context_cut && f.context.is_empty() => SharedString::new(),
            (None, Some(f)) if f.context_cut => format!("… {}", f.context).into(),
            _ => prompt.context.unwrap_or_default().into(),
        });
        s.set_dirty(self.draft.dirty());
        self.editing = editing;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(id: &str) -> Profile {
        Profile {
            id: id.into(),
            ..Profile::general()
        }
    }

    fn text(id: &str) -> PromptText {
        PromptText {
            id: id.into(),
            name: id.into(),
            text: id.into(),
        }
    }

    #[test]
    fn a_refresh_keeps_the_edits_and_takes_everything_else() {
        let mut d = Draft::default();
        d.refresh(vec![profile("a"), profile("b")], PromptLibrary::default());
        assert!(!d.dirty());
        d.profiles[0].vocabulary.push("Couinaud".into());

        // Meanwhile the settings window renames it and deletes the other.
        let mut renamed = profile("a");
        renamed.name = "Renamed".into();
        renamed.packs = vec!["medical".into()];
        d.refresh(vec![renamed.clone()], PromptLibrary::default());
        assert_eq!(d.profiles[0].name, "Renamed");
        assert_eq!(d.profiles[0].packs, ["medical"]);
        assert_eq!(d.profiles[0].vocabulary, ["Couinaud"]);
        assert_eq!(d.changed().len(), 1);

        // Saving writes only this window's fields; then nothing is pending.
        let mut stored = renamed;
        copy_owned(&d.profiles[0], &mut stored);
        d.refresh(vec![stored], PromptLibrary::default());
        assert!(!d.dirty());
    }

    #[test]
    fn deleting_a_text_clears_every_profile_that_used_it() {
        let mut d = Draft {
            profiles: vec![profile("a"), profile("b")],
            library: PromptLibrary {
                contexts: vec![text("c")],
                instructions: vec![text("i"), text("j")],
            },
            ..Draft::default()
        };
        for p in &mut d.profiles {
            p.context = Some("c".into());
            p.instructions.insert("m".into(), "i".into());
            p.instructions.insert("n".into(), "j".into());
        }
        d.remove_context("c");
        d.remove_instruction("i");
        for p in &d.profiles {
            assert_eq!(p.context, None);
            assert_eq!(p.instructions.len(), 1);
            assert_eq!(p.instructions["n"], "j");
        }
        assert!(d.library.contexts.is_empty());
        assert_eq!(d.library.instructions.len(), 1);
    }

    #[test]
    fn words_are_split_trimmed_and_not_repeated() {
        let mut words = vec!["Tönnis".to_string()];
        add_words(&mut words, " Couinaud, hallux valgus ,, tönnis,couinaud");
        assert_eq!(words, ["Tönnis", "Couinaud", "hallux valgus"]);
    }

    #[test]
    fn kept_terms_are_shared_out_in_list_order() {
        let p = Profile {
            vocabulary: vec!["a1".into(), "a2".into()],
            packs: vec!["medical".into(), "radiology".into()],
            ..Profile::general()
        };
        let medical = packs::terms("medical", &p.language).len();
        let kept = |n| -> Vec<usize> { kept_per_pack(&p, n).into_iter().map(|k| k.1).collect() };
        assert_eq!(kept(1), [0, 0]);
        assert_eq!(kept(5), [3, 0]);
        assert_eq!(kept(2 + medical + 4), [medical, 4]);
    }
}
