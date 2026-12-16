//! The LoRA adapters trained on this computer, under `<data_dir>/adapters/`:
//! `<id>.gguf` (the weights) and `<id>.json` (what it is for and how well it
//! did). An adapter only fits the exact model file it was trained on: the
//! engine checks the architecture alone, so that check is made here.

use crate::models::ModelManager;
use crate::settings::atomic_write;
use anyhow::{bail, Context, Result};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;
use uuid::Uuid;

/// The identity of a model file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFile {
    sha256: String,
    /// Length and modification time: while both stay, the file is not hashed
    /// again.
    len: u64,
    modified_ms: u64,
}

impl ModelFile {
    /// Hashes the file: seconds for a large model.
    pub fn of(path: &Path) -> Result<Self> {
        let (len, modified_ms) = stamp(path)?;
        Ok(Self {
            sha256: ModelManager::compute_sha256(path)?,
            len,
            modified_ms,
        })
    }

    fn is(&self, path: &Path) -> Result<bool> {
        let (len, modified_ms) = stamp(path)?;
        Ok(len == self.len
            && (modified_ms == self.modified_ms
                || ModelManager::compute_sha256(path)? == self.sha256))
    }
}

fn stamp(path: &Path) -> Result<(u64, u64)> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    let modified = meta.modified()?.duration_since(UNIX_EPOCH)?;
    Ok((meta.len(), modified.as_millis() as u64))
}

/// One trained adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Adapter {
    /// Also its files' name.
    pub id: String,
    pub model_id: String,
    pub base: ModelFile,
    /// Unix time, ms.
    pub created_at: i64,
    /// What it was trained on.
    pub examples: usize,
    pub train_ms: i64,
    /// Words of the held-out dictations, and how many of them the model got
    /// wrong before (with the adapter then in use, if any) and with this one.
    pub held_out_words: usize,
    pub errors_before: usize,
    pub errors_after: usize,
    /// Dictation uses it. At most one per model.
    pub enabled: bool,
}

impl Adapter {
    pub fn improves(&self) -> bool {
        self.errors_after < self.errors_before
    }
}

pub struct AdapterStore {
    dir: PathBuf,
    /// Held while changing files.
    changing: Mutex<()>,
}

impl AdapterStore {
    /// The store under `data_dir`. Removes weights without a description,
    /// left by a run that was cut short.
    pub fn open(data_dir: &Path) -> Self {
        let store = Self {
            dir: data_dir.join("adapters"),
            changing: Mutex::new(()),
        };
        for path in store.files("gguf") {
            if !path.with_extension("json").exists() {
                info!("Removing the unfinished adapter {}", path.display());
                if let Err(e) = std::fs::remove_file(&path) {
                    warn!("Could not remove {}: {e}", path.display());
                }
            }
        }
        store
    }

    fn files(&self, extension: &str) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            // No adapter trained yet.
            return Vec::new();
        };
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == extension))
            .collect()
    }

    /// A new adapter's id and where its weights go. It exists once
    /// [`add`](Self::add)ed.
    pub fn reserve(&self) -> Result<(String, PathBuf)> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let id = Uuid::new_v4().to_string();
        let path = self.weights(&id);
        Ok((id, path))
    }

    fn weights(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.gguf"))
    }

    /// Every adapter, newest first. An unreadable description is skipped and
    /// logged.
    pub fn list(&self) -> Vec<Adapter> {
        let mut adapters: Vec<Adapter> = self
            .files("json")
            .iter()
            .filter_map(|path| {
                let read = || -> Result<Adapter> {
                    let a: Adapter = serde_json::from_slice(&std::fs::read(path)?)?;
                    if path.file_stem().and_then(|s| s.to_str()) != Some(a.id.as_str()) {
                        bail!("it describes another adapter");
                    }
                    Ok(a)
                };
                read()
                    .inspect_err(|e| warn!("Skipping adapter {}: {e:#}", path.display()))
                    .ok()
            })
            .collect();
        adapters.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        adapters
    }

    /// The weights to load with the model file `model` of `model_id`: `None`
    /// when no adapter is switched on, an error when the one that is can't be
    /// used with that file.
    pub fn enabled_for(&self, model_id: &str, model: &Path) -> Option<Result<PathBuf>> {
        let adapter = self
            .list()
            .into_iter()
            .find(|a| a.enabled && a.model_id == model_id)?;
        let weights = self.weights(&adapter.id);
        Some(match adapter.base.is(model) {
            Ok(true) if weights.exists() => Ok(weights),
            Ok(true) => Err(anyhow::anyhow!("{} is missing", weights.display())),
            Ok(false) => Err(anyhow::anyhow!("trained on another version of the model")),
            Err(e) => Err(e),
        })
    }

    /// Adds an adapter whose weights are already in place; an enabled one
    /// replaces the model's current one.
    pub fn add(&self, adapter: &Adapter) -> Result<()> {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        if adapter.enabled {
            self.switch_off(&adapter.model_id)?;
        }
        self.write(adapter)
    }

    /// Switches an adapter on (and the model's other one off) or off.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let mut adapter = self.find(id)?;
        if enabled {
            self.switch_off(&adapter.model_id)?;
        }
        adapter.enabled = enabled;
        self.write(&adapter)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        self.find(id)?;
        // The description first: weights alone are cleaned up at the next start.
        std::fs::remove_file(self.description(id)).context("deleting the adapter")?;
        match std::fs::remove_file(self.weights(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).context("deleting the adapter's weights")
            }
            _ => Ok(()),
        }
    }

    fn find(&self, id: &str) -> Result<Adapter> {
        self.list()
            .into_iter()
            .find(|a| a.id == id)
            .with_context(|| format!("no adapter {id}"))
    }

    fn switch_off(&self, model_id: &str) -> Result<()> {
        for mut other in self.list() {
            if other.enabled && other.model_id == model_id {
                other.enabled = false;
                self.write(&other)?;
            }
        }
        Ok(())
    }

    fn description(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn write(&self, adapter: &Adapter) -> Result<()> {
        atomic_write(
            &self.description(&adapter.id),
            &serde_json::to_vec_pretty(adapter)?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(store: &AdapterStore, model_id: &str, base: &Path, enabled: bool) -> String {
        let (id, weights) = store.reserve().expect("reserve");
        std::fs::write(&weights, b"weights").expect("weights");
        store
            .add(&Adapter {
                id: id.clone(),
                model_id: model_id.into(),
                base: ModelFile::of(base).expect("base"),
                created_at: 1,
                examples: 20,
                train_ms: 60_000,
                held_out_words: 50,
                errors_before: 5,
                errors_after: 2,
                enabled,
            })
            .expect("add");
        id
    }

    #[test]
    fn an_adapter_only_fits_the_exact_model_it_was_trained_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let model = dir.path().join("model.gguf");
        std::fs::write(&model, b"model v1").expect("model");
        let store = AdapterStore::open(dir.path());
        let id = add(&store, "canary", &model, true);

        let fits = |model_id: &str| store.enabled_for(model_id, &model).map(|r| r.is_ok());
        assert_eq!(fits("canary"), Some(true));
        assert_eq!(fits("parakeet"), None);

        // Same length, other contents.
        std::fs::write(&model, b"model v2").expect("model");
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let file = std::fs::File::options()
            .write(true)
            .open(&model)
            .expect("open");
        file.set_modified(later).expect("touch");
        assert_eq!(fits("canary"), Some(false));
        // Downloaded again: a new date, the same model.
        std::fs::write(&model, b"model v1").expect("model");
        file.set_modified(later).expect("touch");
        assert_eq!(fits("canary"), Some(true));

        std::fs::remove_file(store.weights(&id)).expect("remove");
        assert_eq!(fits("canary"), Some(false));
        store.set_enabled(&id, false).expect("off");
        assert_eq!(fits("canary"), None);
    }

    #[test]
    fn one_adapter_at_a_time_and_nothing_left_after_deleting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let model = dir.path().join("model.gguf");
        std::fs::write(&model, b"model").expect("model");
        let store = AdapterStore::open(dir.path());
        let first = add(&store, "canary", &model, true);
        let other = add(&store, "parakeet", &model, true);
        let second = add(&store, "canary", &model, true);
        let on = |id: &str| store.find(id).expect("find").enabled;
        assert_eq!((on(&first), on(&second), on(&other)), (false, true, true));
        store.set_enabled(&first, true).expect("on");
        assert_eq!((on(&first), on(&second), on(&other)), (true, false, true));

        store.delete(&first).expect("delete");
        assert!(store.enabled_for("canary", &model).is_none());
        assert!(store.delete(&first).is_err());
        assert!(store.delete("../model").is_err());

        // A run that was cut short leaves weights without a description.
        let (_, unfinished) = store.reserve().expect("reserve");
        std::fs::write(&unfinished, b"half").expect("write");
        let store = AdapterStore::open(dir.path());
        assert!(!unfinished.exists());
        assert_eq!(store.list().len(), 2);
        assert_eq!(store.files("gguf").len(), 2);
    }
}
