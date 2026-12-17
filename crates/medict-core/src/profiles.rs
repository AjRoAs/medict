//! Dictation profiles (`profiles/*.toml`).

use crate::events::{CoreEvent, Notice, NoticeCode};
use crate::host::Host;
use crate::settings::atomic_write;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PunctuationMode {
    #[default]
    Auto,
    Dictated,
    Hybrid,
}

/// How numbers are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NumberStyle {
    /// As the model wrote them.
    #[default]
    Keep,
    Digits,
    Words,
}

impl<'de> Deserialize<'de> for NumberStyle {
    /// Also reads the on/off setting of older profiles.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Switch(bool),
            Style(String),
        }
        Ok(match Stored::deserialize(d)? {
            Stored::Switch(true) => NumberStyle::Digits,
            Stored::Switch(false) => NumberStyle::Keep,
            Stored::Style(s) => match s.as_str() {
                "digits" => NumberStyle::Digits,
                "words" => NumberStyle::Words,
                "keep" => NumberStyle::Keep,
                other => {
                    return Err(serde::de::Error::unknown_variant(
                        other,
                        &["keep", "digits", "words"],
                    ))
                }
            },
        })
    }
}

/// What is written as digits under [`NumberStyle::Digits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DigitKinds {
    /// "cuarenta y cinco años" -> "45 años".
    pub counts: bool,
    /// "tres coma cinco" -> "3,5".
    pub decimals: bool,
    /// "ciento veinte sobre ochenta" -> "120/80".
    pub ratios: bool,
}

impl Default for DigitKinds {
    fn default() -> Self {
        DigitKinds {
            counts: true,
            decimals: true,
            ratios: true,
        }
    }
}

/// Who decides the capital letters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Capitals {
    /// Capitalize after periods and line breaks, continuing in lowercase after commas.
    #[default]
    Sentence,
    /// As the model wrote them.
    Model,
    /// The whole text in upper case.
    Upper,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replacement {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub case_sensitive: bool,
}

/// What a command of the user's own does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandAction {
    /// Writes [`OwnCommand::text`].
    #[default]
    Write,
    /// Starts a new line.
    Line,
    /// Starts a new paragraph.
    Paragraph,
    /// First letter of the next word in upper case.
    Capitalize,
}

/// A dictated command the user added. One with the phrase of a built-in
/// command takes its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnCommand {
    pub phrase: String,
    #[serde(default)]
    pub action: CommandAction,
    /// What [`CommandAction::Write`] writes: a sign or a text.
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// File name without `.toml`; not stored inside the file.
    #[serde(skip)]
    pub id: String,
    pub name: String,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub punctuation: PunctuationMode,
    #[serde(default)]
    pub capitals: Capitals,
    #[serde(default)]
    pub numbers: NumberStyle,
    #[serde(default)]
    pub digit_kinds: DigitKinds,
    /// `None`: the one of the profile's language.
    #[serde(default)]
    pub decimal_separator: Option<char>,
    /// Units after a number as symbols ("miligramos" -> "mg").
    #[serde(default = "on")]
    pub units: bool,
    /// Drop "ehh", "uhm" and the like, plus the profile's own `fillers`.
    #[serde(default = "on")]
    pub remove_fillers: bool,
    #[serde(default)]
    pub fillers: Vec<String>,
    /// Three or more of the same word in a row become one.
    #[serde(default = "on")]
    pub collapse_repeats: bool,
    #[serde(default)]
    pub vocabulary: Vec<String>,
    #[serde(default)]
    pub replacements: Vec<Replacement>,
    /// Dictated commands of the user, next to the language's own.
    #[serde(default)]
    pub commands: Vec<OwnCommand>,
    /// Built-in vocabulary packs turned on (ids from [`crate::text::packs`]).
    #[serde(default)]
    pub packs: Vec<String>,
    /// The context text in use (an id in [`crate::PromptLibrary`]).
    #[serde(default)]
    pub context: Option<String>,
    /// The instruction in use per model id; a model without one transcribes.
    #[serde(default)]
    pub instructions: BTreeMap<String, String>,
}

fn default_language() -> String {
    "es".to_string()
}

fn on() -> bool {
    true
}

impl Profile {
    /// The built-in "General" profile (Spanish, automatic punctuation,
    /// numbers on, no vocabulary): what a fresh install starts with.
    pub fn general() -> Profile {
        Profile {
            id: "general".into(),
            name: "General".into(),
            language: "es".into(),
            punctuation: PunctuationMode::Auto,
            capitals: Capitals::default(),
            numbers: NumberStyle::Digits,
            digit_kinds: DigitKinds::default(),
            decimal_separator: None,
            units: true,
            remove_fillers: true,
            fillers: Vec::new(),
            collapse_repeats: true,
            vocabulary: Vec::new(),
            replacements: Vec::new(),
            commands: Vec::new(),
            packs: Vec::new(),
            context: None,
            instructions: BTreeMap::new(),
        }
    }

    /// What the engine is biased with: the profile's own words first (they
    /// win when the model's prompt budget runs out), then the terms of its
    /// packs in its language, without repeats.
    pub fn engine_vocabulary(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let packed = self
            .packs
            .iter()
            .flat_map(|id| crate::text::packs::terms(id, &self.language));
        self.vocabulary
            .iter()
            .map(String::as_str)
            .chain(packed)
            .filter(|t| seen.insert(t.to_lowercase()))
            .map(str::to_string)
            .collect()
    }
}

struct StoreInner {
    host: Host,
    dir: PathBuf,
    profiles: Mutex<BTreeMap<String, Profile>>,
}

/// Cheap to clone; all clones share the same profiles.
#[derive(Clone)]
pub struct ProfileStore {
    inner: Arc<StoreInner>,
}

impl ProfileStore {
    pub fn load(host: &Host) -> ProfileStore {
        let dir = host.paths().profiles_dir.clone();
        let mut profiles = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for path in entries.flatten().map(|e| e.path()) {
                if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                    continue;
                }
                let Some(id) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
                    continue;
                };
                let parsed = std::fs::read_to_string(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|t| toml::from_str::<Profile>(&t).map_err(|e| e.to_string()));
                match parsed {
                    Ok(mut p) => {
                        p.id = id.clone();
                        profiles.insert(id, p);
                    }
                    Err(_) => host.notice(
                        Notice::new(NoticeCode::InvalidConfig)
                            .with_detail(path.display().to_string()),
                    ),
                }
            }
        }
        let store = ProfileStore {
            inner: Arc::new(StoreInner {
                host: host.clone(),
                dir,
                profiles: Mutex::new(profiles),
            }),
        };
        // Only create the default when the folder had no profile files at
        // all; a folder of broken files must not be overwritten.
        let has_toml = std::fs::read_dir(&store.inner.dir)
            .map(|rd| {
                rd.flatten()
                    .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("toml"))
            })
            .unwrap_or(false);
        if !has_toml {
            let general = Profile::general();
            match store.write(&general) {
                Ok(()) => {
                    store
                        .inner
                        .profiles
                        .lock()
                        .unwrap()
                        .insert(general.id.clone(), general);
                }
                Err(e) => host.notice(
                    Notice::new(NoticeCode::InvalidConfig)
                        .with_detail(format!("{}: {e:#}", store.inner.dir.display())),
                ),
            }
        }
        store
    }

    fn write(&self, p: &Profile) -> Result<()> {
        let text = toml::to_string_pretty(p)?;
        atomic_write(
            &self.inner.dir.join(format!("{}.toml", p.id)),
            text.as_bytes(),
        )
    }

    pub fn list(&self) -> Vec<Profile> {
        self.inner
            .profiles
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<Profile> {
        self.inner.profiles.lock().unwrap().get(id).cloned()
    }

    pub fn save(&self, p: Profile) -> Result<()> {
        if p.id.is_empty()
            || p.id.contains(['/', '\\', '.', ':'])
            || p.id.chars().any(char::is_control)
        {
            bail!("invalid profile id {:?}", p.id);
        }
        self.write(&p)?;
        self.inner.profiles.lock().unwrap().insert(p.id.clone(), p);
        self.inner.host.emit(CoreEvent::ProfilesChanged);
        Ok(())
    }

    /// Changes part of a saved profile, keeping what `f` doesn't touch as it
    /// is now (two windows edit different parts of the same profile).
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Profile)) -> Result<()> {
        let mut guard = self.inner.profiles.lock().unwrap();
        let current = guard
            .get_mut(id)
            .with_context(|| format!("profile {id:?} does not exist"))?;
        let mut next = current.clone();
        f(&mut next);
        self.write(&next)?;
        *current = next;
        drop(guard);
        self.inner.host.emit(CoreEvent::ProfilesChanged);
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let mut guard = self.inner.profiles.lock().unwrap();
        if !guard.contains_key(id) {
            bail!("profile {id:?} does not exist");
        }
        if guard.len() <= 1 {
            bail!("cannot delete the last profile");
        }
        let path = self.inner.dir.join(format!("{id}.toml"));
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        guard.remove(id);
        drop(guard);
        self.inner.host.emit(CoreEvent::ProfilesChanged);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::packs;

    #[test]
    fn engine_vocabulary_puts_own_words_first_and_drops_repeats() {
        let mut p = Profile::general();
        p.vocabulary = vec!["Medict".into(), "Ecotomografía".into()];
        assert_eq!(p.engine_vocabulary(), p.vocabulary);
        p.packs = vec![packs::RADIOLOGY.into()];
        let vocab = p.engine_vocabulary();
        assert_eq!(vocab[..2], p.vocabulary[..]);
        // The pack's "ecotomografía" is the user's word again, in other case.
        let pack = packs::terms(packs::RADIOLOGY, "es");
        assert_eq!(vocab.len(), 2 + pack.len() - 1);
        assert!(!vocab.iter().any(|t| t == "ecotomografía"));
    }

    #[test]
    fn update_keeps_the_other_fields_and_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _events) = Host::new(crate::Paths::in_dir(dir.path()));
        let store = ProfileStore::load(&host);
        let mut p = Profile::general();
        p.commands = vec![OwnCommand {
            phrase: "otra línea".into(),
            action: CommandAction::Line,
            text: String::new(),
        }];
        p.replacements = vec![Replacement {
            from: "eco".into(),
            to: "ecotomografía".into(),
            case_sensitive: false,
        }];
        store.save(p.clone()).unwrap();
        // One window saves the prompts, the other one the name.
        store
            .update("general", |p| {
                p.context = Some("c1".into());
                p.instructions
                    .insert("granite-4.1.gguf".into(), "i1".into());
            })
            .unwrap();
        store.update("general", |p| p.name = "Otro".into()).unwrap();
        let saved = ProfileStore::load(&host).get("general").unwrap();
        assert_eq!(saved.name, "Otro");
        assert_eq!(saved.replacements, p.replacements);
        assert_eq!(saved.commands, p.commands);
        assert_eq!(saved.context.as_deref(), Some("c1"));
        assert_eq!(saved.instructions["granite-4.1.gguf"], "i1");
        assert!(store.update("gone", |_| {}).is_err());
    }
}
