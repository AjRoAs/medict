//! The "Text format" window: edits how the text of each profile is written
//! and shows what medict's rules make of a sample.
//!
//! Everything here runs on the UI thread except reading from and saving to
//! `Core`, which go to one ordered worker.

use crate::jobs::{spawn_worker, Job};
use crate::markdown::escape_md;
use crate::prompts_ui::{add_words, save_edits, strings, sync, takes_edits};
use crate::settings_bridge as bridge;
use crate::{
    EditorProfile, FormatCommand, FormatPair, FormatReplacement, FormatState, FormatWindow,
    ModelSigns,
};
use log::warn;
use medict_core::models::model_capabilities::{FormatSupport, ModelPunctuation};
use medict_core::models::ModelInfo;
use medict_core::text::punctuation::same_phrase;
use medict_core::text::rules::{Command, WordAction};
use medict_core::text::{process_traced, LangRules};
use medict_core::{
    Capitals, CommandAction, Core, CoreEvent, DigitKinds, NumberStyle, OwnCommand, Profile,
    PunctuationMode, Replacement,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::Weak;

/// The profiles being edited, next to what is stored.
#[derive(Default)]
struct Draft {
    stored: Vec<Profile>,
    profiles: Vec<Profile>,
}

/// Runs `$do` with the profile fields this window owns; the other windows
/// have the others.
macro_rules! owned_fields {
    ($do:ident) => {
        $do!(
            punctuation,
            capitals,
            numbers,
            digit_kinds,
            decimal_separator,
            units,
            remove_fillers,
            fillers,
            collapse_repeats,
            replacements,
            commands
        )
    };
}

fn copy_owned(from: &Profile, to: &mut Profile) {
    macro_rules! copy {
        ($($field:ident),*) => {
            $(to.$field = from.$field.clone();)*
        };
    }
    owned_fields!(copy);
}

impl Draft {
    /// Takes what is stored now, keeping the fields edited here.
    fn refresh(&mut self, mut stored: Vec<Profile>) {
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
                    owned_fields!(keep_edited);
                    return next;
                }
                new.clone()
            })
            .collect();
        self.stored = stored;
    }

    fn dirty(&self) -> bool {
        self.profiles != self.stored
    }
}

/// The actions of an own command, in the order of their dropdown.
const ACTIONS: [CommandAction; 4] = [
    CommandAction::Write,
    CommandAction::Line,
    CommandAction::Paragraph,
    CommandAction::Capitalize,
];

/// The rules of the profile's language (automatic: Spanish, as the text
/// pipeline does).
fn rules_of(profile: &Profile) -> Option<&'static LangRules> {
    match profile.language.as_str() {
        "auto" => LangRules::builtin("es"),
        code => LangRules::builtin(code),
    }
}

fn language_separator(p: &Profile) -> Option<char> {
    rules_of(p).map(|r| r.decimal_separator)
}

fn capital(s: &str) -> String {
    let mut chars = s.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    first.unwrap_or_default() + chars.as_str()
}

/// What a model would hand over for the same dictation with `profile`: an
/// example, not a transcription.
fn sample(profile: &Profile, support: FormatSupport) -> String {
    let dictated = profile.punctuation == PunctuationMode::Dictated;
    let plain = support.punctuation == ModelPunctuation::Never
        || (support.punctuation == ModelPunctuation::OnRequest && dictated);
    let figures = support.figures || (support.digits && profile.numbers == NumberStyle::Digits);
    let spanish = rules_of(profile).is_none_or(|r| r.lang == "es");
    let (filler, start, vitals, dose) = match (spanish, figures) {
        (true, true) => (
            "Ehh, ",
            "paciente con fa",
            "tensión 120 sobre 80 y temperatura 37,2 grados",
            "toma 5 miligramos de apixabán",
        ),
        (true, false) => (
            "Ehh, ",
            "paciente con fa",
            "tensión ciento veinte sobre ochenta y temperatura treinta y siete coma dos grados",
            "toma cinco miligramos de apixabán",
        ),
        (false, true) => (
            "Uhm, ",
            "patient with af",
            "pressure 120 over 80 and temperature 37.2 degrees",
            "takes 5 milligrams of apixaban",
        ),
        (false, false) => (
            "Uhm, ",
            "patient with af",
            "pressure one hundred twenty over eighty and temperature thirty seven point two degrees",
            "takes five milligrams of apixaban",
        ),
    };
    let (stop, paragraph) = if spanish {
        (" punto y seguido", " punto y aparte")
    } else {
        (" period", " new paragraph")
    };
    let said = |on: bool, command: &'static str| if on { command } else { "" };
    let commands = profile.punctuation != PunctuationMode::Auto;
    if plain {
        return format!(
            "{} {start}{} {vitals}{} {dose}",
            filler.trim_end_matches(", ").to_lowercase(),
            said(commands, stop),
            said(commands, paragraph)
        );
    }
    let filler = if support.clean && profile.remove_fillers {
        ""
    } else {
        filler
    };
    format!(
        "{}{}. {}{}. {}.",
        capital(&format!("{filler}{start}")),
        said(dictated, stop),
        capital(vitals),
        said(commands, paragraph),
        capital(dose)
    )
}

/// What `profile` writes for `raw`: as Markdown with the changed words in
/// bold, and plain.
fn written(raw: &str, profile: &Profile) -> (String, String) {
    let (out, spans) = process_traced(raw, profile);
    let mut md = String::new();
    let mut at = 0;
    for piece in out.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end();
        let same = spans.iter().any(|s| {
            s.inserted == (at..at + word.len()) && raw[s.raw.clone()] == out[s.inserted.clone()]
        });
        if word.is_empty() || same {
            escape_md(word, &mut md);
        } else {
            md.push_str("**");
            escape_md(word, &mut md);
            md.push_str("**");
        }
        // A line of the text is a paragraph in Markdown.
        match &piece[word.len()..] {
            "\n" => md.push_str("\n\n"),
            space => md.push_str(space),
        }
        at += piece.len();
    }
    (md, out)
}

/// What one refresh reads from the core.
struct Stored {
    profiles: Vec<Profile>,
    active_profile: String,
    in_use: Option<String>,
    models: Vec<ModelInfo>,
}

impl Stored {
    fn read(core: &Core) -> Stored {
        Stored {
            profiles: core.profiles(),
            active_profile: core.active_profile().id,
            in_use: core.settings().model,
            models: core
                .models()
                .into_iter()
                .filter(|m| m.is_downloaded)
                .collect(),
        }
    }
}

struct Ui {
    window: FormatWindow,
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
    /// The test text is the user's, not the sample.
    own_test: bool,
    replacements: Rc<VecModel<FormatReplacement>>,
    commands: Rc<VecModel<FormatCommand>>,
    fillers: Rc<VecModel<SharedString>>,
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

/// Sets up the window (hidden). Call on the UI thread.
pub fn install(window: FormatWindow, core: Weak<Core>) {
    let ui = Ui {
        core,
        jobs: spawn_worker("format-worker"),
        draft: Draft::default(),
        models: Vec::new(),
        in_use: None,
        active_profile: String::new(),
        model: String::new(),
        profile: String::new(),
        own_test: false,
        replacements: Rc::default(),
        commands: Rc::default(),
        fillers: Rc::default(),
        window,
    };
    let state = ui.window.global::<FormatState>();
    state.set_replacements(ModelRc::from(Rc::clone(&ui.replacements)));
    state.set_own_commands(ModelRc::from(Rc::clone(&ui.commands)));
    state.set_own_fillers(ModelRc::from(Rc::clone(&ui.fillers)));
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
            warn!("Showing the text format window: {e}");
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

fn connect(state: &FormatState<'_>) {
    state.on_select_model(|i| {
        with(|ui| {
            if let Some(m) = ui.models.get(i as usize) {
                ui.model = m.id.clone();
                ui.render();
            }
        });
    });
    state.on_select_profile(|i| {
        with(|ui| {
            if let Some(p) = ui.draft.profiles.get(i as usize) {
                ui.profile = p.id.clone();
                ui.render();
            }
        });
    });
    state.on_edited(|| edit(read_choices));
    state.on_add_replacement(|| {
        edit(|_, p| {
            p.replacements.push(Replacement {
                from: String::new(),
                to: String::new(),
                case_sensitive: false,
            });
        });
    });
    state.on_edit_replacement(|i, from, to, case_sensitive| {
        with(|ui| {
            // The field already shows its text: its row follows now, so
            // `render` finds nothing to build again and the cursor stays.
            if ui.replacements.row_data(i as usize).is_some() {
                let row = FormatReplacement {
                    from: from.clone(),
                    to: to.clone(),
                    case_sensitive,
                };
                ui.replacements.set_row_data(i as usize, row);
            }
            ui.edit(|_, p| {
                if let Some(r) = p.replacements.get_mut(i as usize) {
                    r.from = from.to_string();
                    r.to = to.to_string();
                    r.case_sensitive = case_sensitive;
                }
            });
        });
    });
    state.on_remove_replacement(|i| {
        edit(|_, p| {
            if (i as usize) < p.replacements.len() {
                p.replacements.remove(i as usize);
            }
        });
    });
    state.on_add_command(|| {
        edit(|_, p| {
            p.commands.push(OwnCommand {
                phrase: String::new(),
                action: CommandAction::Write,
                text: String::new(),
            });
        });
    });
    state.on_edit_command(|i, phrase, action, text| {
        with(|ui| {
            // As with the replacements: the row follows its fields.
            if ui.commands.row_data(i as usize).is_some() {
                let row = FormatCommand {
                    phrase: phrase.clone(),
                    action,
                    text: text.clone(),
                };
                ui.commands.set_row_data(i as usize, row);
            }
            ui.edit(|_, p| {
                if let Some(c) = p.commands.get_mut(i as usize) {
                    c.phrase = phrase.to_string();
                    c.action = ACTIONS.get(action as usize).copied().unwrap_or_default();
                    c.text = text.to_string();
                }
            });
        });
    });
    state.on_remove_command(|i| {
        edit(|_, p| {
            if (i as usize) < p.commands.len() {
                p.commands.remove(i as usize);
            }
        });
    });
    state.on_add_fillers(|text| edit(|_, p| add_words(&mut p.fillers, &text)));
    state.on_remove_filler(|i| {
        edit(|_, p| {
            if (i as usize) < p.fillers.len() {
                p.fillers.remove(i as usize);
            }
        });
    });
    state.on_test_edited(|| {
        with(|ui| {
            ui.own_test = true;
            ui.render();
            // An emptied field gets the sample back with the next change.
            ui.own_test = !ui.window.global::<FormatState>().get_test_text().is_empty();
        });
    });
    state.on_save(|| with(Ui::save));
    state.on_discard(|| {
        with(|ui| {
            ui.draft.profiles = ui.draft.stored.clone();
            ui.set_error(SharedString::new());
            ui.render();
        });
    });
}

/// Changes the profile shown.
fn edit(f: impl FnOnce(&FormatState<'_>, &mut Profile)) {
    with(|ui| ui.edit(f));
}

/// Copies the options and switches of the window to `p`.
fn read_choices(s: &FormatState<'_>, p: &mut Profile) {
    p.punctuation = bridge::punctuation_from_index(s.get_punctuation());
    p.capitals = match s.get_capitals() {
        1 => Capitals::Model,
        2 => Capitals::Upper,
        _ => Capitals::Sentence,
    };
    p.numbers = bridge::numbers_from_index(s.get_numbers());
    p.digit_kinds = DigitKinds {
        counts: s.get_counts(),
        decimals: s.get_decimals(),
        ratios: s.get_ratios(),
    };
    let separator = if s.get_separator() == 1 { '.' } else { ',' };
    // The language's own is not stored, so it follows the language.
    p.decimal_separator = Some(separator).filter(|c| Some(*c) != language_separator(p));
    p.units = s.get_units();
    p.remove_fillers = s.get_fillers() == 0;
    p.collapse_repeats = s.get_repeats();
}

impl Ui {
    fn set_error(&self, error: SharedString) {
        self.window.global::<FormatState>().set_error(error);
    }

    fn edit(&mut self, f: impl FnOnce(&FormatState<'_>, &mut Profile)) {
        let id = &self.profile;
        if let Some(p) = self.draft.profiles.iter_mut().find(|p| &p.id == id) {
            f(&self.window.global(), p);
        }
        self.render();
    }

    fn job(&self, f: impl FnOnce() + Send + 'static) {
        if self.jobs.send(Box::new(f)).is_err() {
            warn!("The text format window's worker is gone");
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
        self.draft.refresh(stored.profiles);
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
        self.render();
    }

    fn save(&mut self) {
        self.set_error(SharedString::new());
        for p in &mut self.draft.profiles {
            p.replacements.retain(|r| !r.from.trim().is_empty());
            p.commands.retain(|c| !c.phrase.trim().is_empty());
        }
        self.render();
        let changed: Vec<Profile> = self
            .draft
            .profiles
            .iter()
            .filter(|p| !self.draft.stored.contains(p))
            .cloned()
            .collect();
        let core = self.core.clone();
        self.job(move || {
            let Some(core) = core.upgrade() else { return };
            let error = changed
                .iter()
                .try_for_each(|edited| save_edits(&core, edited, copy_owned))
                .err();
            let stored = Stored::read(&core);
            later(move |ui| {
                if let Some(e) = error {
                    warn!("Saving the text format: {e:#}");
                    ui.set_error(format!("{e:#}").into());
                }
                ui.load(stored);
            });
        });
    }

    /// Shows the draft.
    fn render(&mut self) {
        let s = self.window.global::<FormatState>();
        let Some(at) = self
            .draft
            .profiles
            .iter()
            .position(|p| p.id == self.profile)
        else {
            return;
        };
        let p = &self.draft.profiles[at];
        let model = self.models.iter().position(|m| m.id == self.model);
        let shown = model.map(|i| &self.models[i]);
        let support = shown.map(ModelInfo::format_support).unwrap_or_default();

        // Model.
        s.set_models(strings(self.models.iter().map(|m| m.name.clone())));
        s.set_model_index(model.map_or(-1, |i| i as i32));
        s.set_has_model(shown.is_some());
        s.set_model_name(shown.map(|m| m.name.as_str()).unwrap_or_default().into());
        s.set_in_use(shown.is_some_and(|m| self.in_use.as_ref() == Some(&m.id)));
        s.set_signs(match support.punctuation {
            ModelPunctuation::Fixed => ModelSigns::Fixed,
            ModelPunctuation::OnRequest => ModelSigns::OnRequest,
            ModelPunctuation::Never => ModelSigns::Never,
        });
        s.set_asks_digits(support.digits);
        s.set_figures(support.figures);
        s.set_cleans(support.clean);
        s.set_other_language(shown.is_some_and(|m| {
            p.language != "auto"
                && !m.supported_languages.is_empty()
                && !m
                    .supported_languages
                    .iter()
                    .any(|l| l.split('-').next() == Some(p.language.as_str()))
        }));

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

        // Choices.
        s.set_punctuation(bridge::punctuation_index(p.punctuation));
        s.set_capitals(match p.capitals {
            Capitals::Sentence => 0,
            Capitals::Model => 1,
            Capitals::Upper => 2,
        });
        s.set_numbers(bridge::numbers_index(p.numbers));
        s.set_counts(p.digit_kinds.counts);
        s.set_decimals(p.digit_kinds.decimals);
        s.set_ratios(p.digit_kinds.ratios);
        let separator = p.decimal_separator.or_else(|| language_separator(p));
        s.set_separator(i32::from(separator == Some('.')));
        s.set_units(p.units);
        s.set_fillers(i32::from(!p.remove_fillers));
        s.set_repeats(p.collapse_repeats);

        // What the rules of the language have.
        let rules = rules_of(p);
        let commands = rules.map_or(&[][..], |r| &r.commands);
        let used = |c: &Command| {
            (p.punctuation != PunctuationMode::Hybrid || c.hybrid)
                && !p
                    .commands
                    .iter()
                    .any(|own| same_phrase(&own.phrase, &c.phrase))
        };
        s.set_commands_on(commands.iter().filter(|c| used(c)).count() as i32);
        let commands = commands.iter().map(|c| FormatPair {
            from: c.phrase.as_str().into(),
            to: match (c.action, c.output.as_str()) {
                (Some(WordAction::Capitalize), _) => "Aa".into(),
                (Some(WordAction::Uppercase), _) => "AA".into(),
                (Some(WordAction::Lowercase), _) => "aa".into(),
                (Some(WordAction::Roman), _) => "IV".into(),
                (None, "\n") => s.get_new_line(),
                (None, "\n\n") => s.get_new_paragraph(),
                (None, "\t") => s.get_tab_stop(),
                (None, output) => match output.strip_suffix('\n') {
                    Some(sign) => format!("{sign} + {}", s.get_new_line()).into(),
                    None => output.into(),
                },
            },
            off: !used(c),
        });
        s.set_commands(ModelRc::new(VecModel::from_iter(commands)));
        let units = rules.map_or(&[][..], |r| &r.units);
        let units = units.iter().map(|u| FormatPair {
            from: u.phrases.first().cloned().unwrap_or_default().into(),
            to: u.symbol.as_str().into(),
            off: !p.units,
        });
        s.set_unit_list(ModelRc::new(VecModel::from_iter(units)));

        // A field that was typed in no longer follows its row, so a changed
        // list is built again.
        let rows: Vec<FormatReplacement> = p
            .replacements
            .iter()
            .map(|r| FormatReplacement {
                from: r.from.as_str().into(),
                to: r.to.as_str().into(),
                case_sensitive: r.case_sensitive,
            })
            .collect();
        if !self.replacements.iter().eq(rows.iter().cloned()) {
            self.replacements.set_vec(rows);
        }
        let rows: Vec<FormatCommand> = p
            .commands
            .iter()
            .map(|c| FormatCommand {
                phrase: c.phrase.as_str().into(),
                action: ACTIONS.iter().position(|a| *a == c.action).unwrap_or(0) as i32,
                text: c.text.as_str().into(),
            })
            .collect();
        if !self.commands.iter().eq(rows.iter().cloned()) {
            self.commands.set_vec(rows);
        }
        sync(
            &self.fillers,
            p.fillers.iter().map(SharedString::from).collect(),
        );

        // Test.
        if !self.own_test {
            s.set_test_text(sample(p, support).into());
        }
        let (markdown, plain) = written(&s.get_test_text(), p);
        s.set_test_result(
            slint::StyledText::from_markdown(&markdown)
                .unwrap_or_else(|_| slint::StyledText::from_plain_text(&plain)),
        );
        s.set_test_plain(plain.into());
        s.set_dirty(self.draft.dirty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refresh_keeps_the_edits_and_saving_leaves_the_rest_alone() {
        let mut d = Draft::default();
        d.refresh(vec![Profile::general()]);
        assert!(!d.dirty());
        d.profiles[0].numbers = NumberStyle::Words;
        d.profiles[0].fillers.push("digamos".into());

        // Meanwhile the other windows change theirs.
        let mut stored = Profile::general();
        stored.name = "Renamed".into();
        stored.vocabulary.push("Couinaud".into());
        d.refresh(vec![stored.clone()]);
        assert_eq!(d.profiles[0].name, "Renamed");
        assert_eq!(d.profiles[0].numbers, NumberStyle::Words);
        assert!(d.dirty());

        copy_owned(&d.profiles[0], &mut stored);
        assert_eq!(stored.vocabulary, ["Couinaud"]);
        d.refresh(vec![stored]);
        assert!(!d.dirty());
    }

    #[test]
    fn a_change_of_mode_leaves_the_edits_in_theirs() {
        let mut d = Draft::default();
        let mut stored = Profile::general();
        stored.add_mode("Informes");
        d.refresh(vec![stored.clone()]);
        d.profiles[0].numbers = NumberStyle::Words;

        // F1 while editing.
        assert!(stored.use_mode("General"));
        d.refresh(vec![stored.clone()]);
        assert_eq!(d.profiles[0].mode, "Informes");
        assert!(d.dirty());
        let edited = d.profiles[0].clone();
        assert!(stored.edit_mode(&edited.mode, |p| copy_owned(&edited, p)));
        assert_eq!(stored.mode, "General");
        assert_eq!(stored.numbers, NumberStyle::Digits);
        assert_eq!(stored.modes()[1].numbers, NumberStyle::Words);

        // Without edits the window follows.
        d = Draft::default();
        d.refresh(vec![stored.clone()]);
        assert!(stored.use_mode("Informes"));
        d.refresh(vec![stored]);
        assert_eq!(d.profiles[0].mode, "Informes");
        assert!(!d.dirty());
    }

    #[test]
    fn the_test_marks_what_changed() {
        let raw = "Ehh, hígado *normal* de cinco miligramos";
        let (md, plain) = written(raw, &Profile::general());
        assert_eq!(plain, "Hígado *normal* de 5 mg");
        assert_eq!(md, r"**Hígado** \*normal\* de **5** **mg**");
    }

    #[test]
    fn samples_show_the_rules_for_every_kind_of_model() {
        let mut p = Profile::general();
        for (language, vitals) in [
            ("es", "120/80 y temperatura 37,2 °C"),
            ("en", "120/80 and temperature 37.2 °C"),
            ("auto", "37,2 °C"),
            ("fr", ""),
        ] {
            p.language = language.into();
            for punctuation in [
                PunctuationMode::Auto,
                PunctuationMode::Dictated,
                PunctuationMode::Hybrid,
            ] {
                p.punctuation = punctuation;
                for signs in [
                    ModelPunctuation::Fixed,
                    ModelPunctuation::OnRequest,
                    ModelPunctuation::Never,
                ] {
                    for figures in [false, true] {
                        let support = FormatSupport {
                            punctuation: signs,
                            figures,
                            ..FormatSupport::default()
                        };
                        let (md, plain) = written(&sample(&p, support), &p);
                        assert!(slint::StyledText::from_markdown(&md).is_ok(), "{md}");
                        assert!(plain.contains(vitals), "{plain}");
                    }
                }
            }
        }
    }
}
