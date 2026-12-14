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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replacement {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub case_sensitive: bool,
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
    pub numbers: bool,
    #[serde(default)]
    pub vocabulary: Vec<String>,
    #[serde(default)]
    pub replacements: Vec<Replacement>,
    /// Built-in vocabulary packs turned on (ids from [`crate::text::packs`]).
    #[serde(default)]
    pub packs: Vec<String>,
}

fn default_language() -> String {
    "es".to_string()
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
            numbers: true,
            vocabulary: Vec::new(),
            replacements: Vec::new(),
            packs: Vec::new(),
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
}
