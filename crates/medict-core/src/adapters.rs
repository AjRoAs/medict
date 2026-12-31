//! The LoRA adapters trained on this computer, under `<data_dir>/adapters/`:
//! `<id>.gguf` (the weights) and `<id>.json` (what it is for and how well it
//! did). An adapter only fits the exact model file it was trained on: the
//! engine checks the architecture and the shapes alone, so that check is made
//! here.
//!
//! LoRAs made elsewhere are files in `<data_dir>/loras/`, put there by the
//! user or downloaded from the catalog: `chosen.json` there says which ones
//! each model uses. They fit any model the engine takes them with, and add up
//! with each other and with the trained one.

use crate::engine::check_lora;
use crate::models::catalog::CatalogLora;
use crate::models::ModelManager;
use crate::settings::atomic_write;
use anyhow::{bail, Context, Result};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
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
    /// Whose dictations it learnt from; `None` in one trained when the
    /// profiles were not told apart: everyone can use it.
    #[serde(default)]
    pub profile_id: Option<String>,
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

    pub fn is_for(&self, profile_id: &str) -> bool {
        self.profile_id.as_deref().is_none_or(|p| p == profile_id)
    }
}

/// One of the choices of a model's LoRA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoraId {
    /// The id of an [`Adapter`] trained here.
    Trained(String),
    /// The name of a file (or PEFT folder) in the LoRA folder.
    File(String),
}

/// The LoRAs a model can use.
#[derive(Debug, Clone, Default)]
pub struct LoraChoices {
    /// The trained ones that fit, newest first, with their date (Unix ms),
    /// then the files that fit, by name.
    pub trained: Vec<(String, i64)>,
    pub files: Vec<String>,
    /// The ones in use.
    pub current: Vec<LoraId>,
}

/// A LoRA and one of the models it is for.
#[derive(Debug, Clone)]
pub struct LoraEntry {
    /// `None`: a file in the folder that no downloaded model takes.
    pub model: Option<String>,
    pub lora: LoraId,
    /// What the catalog says about it.
    pub catalog: Option<&'static CatalogLora>,
    /// How it was trained here.
    pub trained: Option<Adapter>,
    /// In bytes.
    pub size: u64,
    /// The model uses it.
    pub on: bool,
    pub downloaded: bool,
    pub downloading: bool,
}

/// The LoRAs a person uses, with every model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoraSelection {
    /// The files each model uses.
    pub files: BTreeMap<String, Vec<String>>,
    /// The ids of the trained ones.
    pub trained: Vec<String>,
}

/// The LoRAs switched on for a model.
#[derive(Debug, Default)]
pub struct EnabledLoras {
    pub files: Vec<PathBuf>,
    pub trained: Option<PathBuf>,
    /// Why the others can't be used.
    pub problems: Vec<String>,
}

impl EnabledLoras {
    pub fn paths(&self) -> Vec<PathBuf> {
        self.files.iter().chain(&self.trained).cloned().collect()
    }
}

/// `chosen.json` held one name per model until several could be used.
#[derive(Deserialize)]
#[serde(untagged)]
enum Names {
    One(String),
    Many(Vec<String>),
}

pub struct AdapterStore {
    dir: PathBuf,
    /// Where the user puts LoRAs made elsewhere.
    files_dir: PathBuf,
    /// Held while changing files.
    changing: Mutex<()>,
    /// Whether each LoRA fits each model: finding out reads both files.
    fits: Mutex<HashMap<(Stamp, Stamp), bool>>,
}

/// A file as it was when it was read.
type Stamp = (PathBuf, Option<(u64, u64)>);

impl AdapterStore {
    /// The store under `data_dir`. Removes weights without a description,
    /// left by a run that was cut short.
    pub fn open(data_dir: &Path) -> Self {
        let store = Self {
            dir: data_dir.join("adapters"),
            files_dir: data_dir.join("loras"),
            changing: Mutex::new(()),
            fits: Mutex::default(),
        };
        for path in store.own_files("gguf") {
            if !path.with_extension("json").exists() {
                info!("Removing the unfinished adapter {}", path.display());
                if let Err(e) = std::fs::remove_file(&path) {
                    warn!("Could not remove {}: {e}", path.display());
                }
            }
        }
        store
    }

    fn own_files(&self, extension: &str) -> Vec<PathBuf> {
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

    /// The size in bytes of a trained one.
    pub fn trained_size(&self, id: &str) -> u64 {
        std::fs::metadata(self.weights(id)).map_or(0, |m| m.len())
    }

    fn weights(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.gguf"))
    }

    /// Every adapter, newest first. An unreadable description is skipped and
    /// logged.
    pub fn list(&self) -> Vec<Adapter> {
        let mut adapters: Vec<Adapter> = self
            .own_files("json")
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

    /// What to load with the model file `model` of `model_id`.
    pub fn enabled_for(&self, model_id: &str, model: &Path) -> EnabledLoras {
        let mut enabled = EnabledLoras::default();
        for name in self.chosen().remove(model_id).unwrap_or_default() {
            let fits = self.file(&name).and_then(|path| {
                check_lora(model, &path)
                    .map_err(anyhow::Error::msg)
                    .with_context(|| name.clone())?;
                Ok(path)
            });
            match fits {
                Ok(path) => enabled.files.push(path),
                Err(e) => enabled.problems.push(format!("{e:#}")),
            }
        }
        if let Some(adapter) = self
            .list()
            .into_iter()
            .find(|a| a.enabled && a.model_id == model_id)
        {
            let weights = self.weights(&adapter.id);
            match adapter.base.is(model) {
                Ok(true) if weights.exists() => enabled.trained = Some(weights),
                Ok(true) => enabled
                    .problems
                    .push(format!("{} is missing", weights.display())),
                Ok(false) => enabled
                    .problems
                    .push("trained on another version of the model".into()),
                Err(e) => enabled.problems.push(format!("{e:#}")),
            }
        }
        enabled
    }

    /// Adds an adapter whose weights are already in place; an enabled one
    /// replaces the model's current trained one.
    pub fn add(&self, adapter: &Adapter) -> Result<()> {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        if adapter.enabled {
            self.switch_off(&adapter.model_id)?;
        }
        self.write(adapter)
    }

    /// Switches an adapter on (and the model's other trained one off: both
    /// learnt from the same dictations) or off.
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

    /// The folder for LoRAs made elsewhere. It may not exist yet.
    pub fn files_dir(&self) -> &Path {
        &self.files_dir
    }

    /// The LoRAs in the folder by name: `.gguf` and `.safetensors` files, and
    /// PEFT folders as they are downloaded.
    fn files(&self) -> BTreeMap<String, PathBuf> {
        let Ok(entries) = std::fs::read_dir(&self.files_dir) else {
            return BTreeMap::new();
        };
        entries
            .flatten()
            .filter_map(|e| {
                let (name, mut path) = (e.file_name().into_string().ok()?, e.path());
                if path.is_dir() {
                    path.push("adapter_model.safetensors");
                    path.is_file().then_some((name, path))
                } else {
                    let extension = path.extension()?;
                    (extension == "gguf" || extension == "safetensors").then_some((name, path))
                }
            })
            .collect()
    }

    /// The names of the LoRAs in the folder and their size in bytes.
    pub fn folder(&self) -> Vec<(String, u64)> {
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |m| m.len());
        self.files()
            .into_iter()
            .map(|(name, path)| (name, size(&path)))
            .collect()
    }

    /// Deletes a LoRA of the folder; no model uses it any more. Whatever else
    /// its own folder holds stays.
    pub fn delete_file(&self, name: &str) -> Result<()> {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.file(name)?;
        std::fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))?;
        if path.parent() != Some(&self.files_dir) {
            let dir = self.files_dir.join(name);
            // Left behind, they do no harm: without weights there is no LoRA.
            let _ = std::fs::remove_file(dir.join("adapter_config.json"));
            let _ = std::fs::remove_dir(&dir);
        }
        let mut chosen = self.chosen();
        for names in chosen.values_mut() {
            names.retain(|n| n != name);
        }
        self.write_chosen(&chosen)
    }

    fn file(&self, name: &str) -> Result<PathBuf> {
        self.files()
            .remove(name)
            .with_context(|| format!("{name} is not in {}", self.files_dir.display()))
    }

    /// The files each model uses.
    fn chosen(&self) -> BTreeMap<String, Vec<String>> {
        let chosen: BTreeMap<String, Names> = match std::fs::read(self.chosen_path()) {
            Ok(json) => serde_json::from_slice(&json).unwrap_or_else(|e| {
                warn!("Skipping {}: {e}", self.chosen_path().display());
                BTreeMap::new()
            }),
            // Nothing chosen yet.
            Err(_) => BTreeMap::new(),
        };
        let names = |n| match n {
            Names::One(name) => vec![name],
            Names::Many(names) => names,
        };
        chosen.into_iter().map(|(m, n)| (m, names(n))).collect()
    }

    fn chosen_path(&self) -> PathBuf {
        self.files_dir.join("chosen.json")
    }

    /// The LoRAs in use.
    pub fn selection(&self) -> LoraSelection {
        let enabled = self.list().into_iter().filter(|a| a.enabled);
        LoraSelection {
            files: self.chosen(),
            trained: enabled.map(|a| a.id).collect(),
        }
    }

    /// Puts other LoRAs in use. A trained one that is gone is skipped.
    pub fn select(&self, selection: &LoraSelection) -> Result<()> {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        for mut adapter in self.list() {
            let enabled = selection.trained.contains(&adapter.id);
            if adapter.enabled != enabled {
                adapter.enabled = enabled;
                self.write(&adapter)?;
            }
        }
        if selection.files != self.chosen() {
            std::fs::create_dir_all(&self.files_dir)
                .with_context(|| format!("creating {}", self.files_dir.display()))?;
            self.write_chosen(&selection.files)?;
        }
        Ok(())
    }

    /// What `profile_id` can use with `model_id` (the file `model`). Reads the
    /// LoRAs: not for the UI thread.
    pub fn choices(&self, model_id: &str, model: &Path, profile_id: &str) -> LoraChoices {
        let trained: Vec<Adapter> = self
            .list()
            .into_iter()
            .filter(|a| a.model_id == model_id && a.is_for(profile_id))
            .filter(|a| a.base.is(model).unwrap_or(false))
            .collect();
        let files = self.files().into_iter().filter(|(name, path)| {
            let as_is = |p: &Path| (p.to_path_buf(), stamp(p).ok());
            let key = (as_is(model), as_is(path));
            let mut known = self.fits.lock().unwrap_or_else(|e| e.into_inner());
            *known
                .entry(key)
                .or_insert_with(|| match check_lora(model, path) {
                    Ok(()) => true,
                    Err(e) => {
                        info!("The LoRA {name} doesn't fit {model_id}: {e}");
                        false
                    }
                })
        });
        let files: Vec<String> = files.map(|(name, _)| name).collect();
        let trained_on = trained.iter().find(|a| a.enabled);
        let current = self
            .chosen()
            .remove(model_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|name| files.contains(name))
            .map(LoraId::File)
            .chain(trained_on.map(|a| LoraId::Trained(a.id.clone())))
            .collect();
        LoraChoices {
            trained: trained.into_iter().map(|a| (a.id, a.created_at)).collect(),
            files,
            current,
        }
    }

    /// Makes `model_id` use this LoRA too, or stop using it.
    pub fn choose(&self, model_id: &str, lora: &LoraId, on: bool) -> Result<()> {
        let name = match lora {
            LoraId::Trained(id) => return self.set_enabled(id, on),
            LoraId::File(name) => name,
        };
        if on {
            self.file(name)?;
        }
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let mut chosen = self.chosen();
        let names = chosen.entry(model_id.to_string()).or_default();
        names.retain(|n| n != name);
        if on {
            names.push(name.clone());
        }
        self.write_chosen(&chosen)
    }

    fn write_chosen(&self, chosen: &BTreeMap<String, Vec<String>>) -> Result<()> {
        atomic_write(&self.chosen_path(), &serde_json::to_vec_pretty(chosen)?)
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
                profile_id: Some("ana".into()),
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

        let fits = |model_id: &str| {
            let e = store.enabled_for(model_id, &model);
            (e.trained.is_some() || !e.problems.is_empty()).then_some(e.problems.is_empty())
        };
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
    fn a_model_uses_several_loras_at_once() {
        use transcribe_core::gguf::{GgufWriter, MetaValue};
        use transcribe_core::lora::{LoraAdapter, LoraPair};
        let dir = tempfile::tempdir().expect("tempdir");
        let model = dir.path().join("model.gguf");
        let mut g = GgufWriter::new();
        g.meta("general.architecture", MetaValue::String("whisper".into()));
        g.tensor_f32("enc.weight", &[3, 2], &[0.0; 6]);
        g.write(&model).expect("model");

        let store = AdapterStore::open(dir.path());
        std::fs::create_dir_all(store.files_dir()).expect("folder");
        for (name, arch, in_dim) in [
            ("fits.gguf", "whisper", 3),
            ("too.gguf", "whisper", 3),
            ("shape.gguf", "whisper", 4),
            ("arch.gguf", "canary", 3),
        ] {
            let pair = LoraPair {
                rank: 1,
                in_dim,
                out_dim: 2,
                a: vec![1.0; in_dim],
                b: vec![1.0; 2],
                alpha: 1.0,
            };
            let lora = LoraAdapter {
                pairs: [("enc.weight".to_string(), pair)].into(),
                base_arch: Some(arch.into()),
                name: None,
            };
            lora.save(&store.files_dir().join(name)).expect("lora");
        }
        let trained = add(&store, "whisper", &model, true);
        let now = || store.choices("whisper", &model, "ana");
        assert_eq!(now().files, ["fits.gguf", "too.gguf"]);
        let own = LoraId::Trained(trained.clone());
        assert_eq!(now().current, std::slice::from_ref(&own));

        // As written when a model used only one.
        std::fs::write(store.chosen_path(), r#"{"whisper": "fits.gguf"}"#).expect("write");
        let (fits, too) = (
            LoraId::File("fits.gguf".into()),
            LoraId::File("too.gguf".into()),
        );
        assert_eq!(now().current, [fits.clone(), own.clone()]);
        let choose = |lora: &LoraId, on| store.choose("whisper", lora, on);
        choose(&too, true).expect("on");
        choose(&too, true).expect("still on");
        assert_eq!(now().current, [fits.clone(), too.clone(), own.clone()]);
        let used = store.enabled_for("whisper", &model);
        assert_eq!((used.paths().len(), used.problems.len()), (3, 0));

        choose(&own, false).expect("off");
        choose(&fits, false).expect("off");
        assert_eq!(now().current, [too]);

        assert!(choose(&LoraId::File("../model.gguf".into()), true).is_err());
        // The one that is gone doesn't take the others with it.
        choose(&fits, true).expect("on");
        std::fs::remove_file(store.files_dir().join("too.gguf")).expect("remove");
        let used = store.enabled_for("whisper", &model);
        assert_eq!((used.paths().len(), used.problems.len()), (1, 1));
        choose(&LoraId::File("too.gguf".into()), false).expect("off");
        assert!(store.enabled_for("whisper", &model).problems.is_empty());

        // A downloaded one has a folder; deleting it leaves what isn't its own.
        let peft = store.files_dir().join("peft");
        std::fs::create_dir(&peft).expect("folder");
        for file in ["adapter_model.safetensors", "adapter_config.json", "mine"] {
            std::fs::write(peft.join(file), b"x").expect("write");
        }
        store.delete_file("fits.gguf").expect("delete");
        store.delete_file("peft").expect("delete");
        assert_eq!(std::fs::read_dir(&peft).expect("kept").count(), 1);
        assert!(now().current.is_empty());
        assert!(store.delete_file("../model.gguf").is_err());
        let left: Vec<String> = store.folder().into_iter().map(|(name, _)| name).collect();
        assert_eq!(left, ["arch.gguf", "shape.gguf"]);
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
        assert!(store.enabled_for("canary", &model).paths().is_empty());
        assert!(store.delete(&first).is_err());
        assert!(store.delete("../model").is_err());

        // A run that was cut short leaves weights without a description.
        let (_, unfinished) = store.reserve().expect("reserve");
        std::fs::write(&unfinished, b"half").expect("write");
        let store = AdapterStore::open(dir.path());
        assert!(!unfinished.exists());
        assert_eq!(store.list().len(), 2);
        assert_eq!(store.own_files("gguf").len(), 2);
    }

    #[test]
    fn each_person_has_their_own_loras() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AdapterStore::open(dir.path());
        let model = dir.path().join("model.gguf");
        std::fs::write(&model, b"model").expect("model");
        let id = add(&store, "m", &model, true);
        let mut ana = store.selection();
        assert_eq!(ana.trained, std::slice::from_ref(&id));
        ana.files.insert("m".into(), vec!["Medical".into()]);

        // Nobody else sees it, and nothing of hers stays in use.
        store.select(&ana).expect("select");
        store.select(&LoraSelection::default()).expect("select");
        assert_eq!(store.selection(), LoraSelection::default());
        assert!(store.choices("m", &model, "luis").trained.is_empty());
        assert_eq!(store.choices("m", &model, "ana").trained.len(), 1);

        store.select(&ana).expect("select");
        assert_eq!(store.selection(), ana);
    }
}
