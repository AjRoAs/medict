//! The model catalog: a file of its own, not part of the program.
//!
//! `catalog.json` started as a copy of the `@handy-computer/models` package's
//! catalog and is now maintained in this repository. It lists every model transcribe.cpp publishes
//! and a few by other publishers (TinyASR, TheWhisper, Fluid Speech, Rumble),
//! with pinned revisions, per-quant hashes and benchmark results, and marks
//! the curated subset. Medict is installed with a copy in its resources, so the
//! list is complete without network access, and downloads the one on GitHub
//! ([`CATALOG_URL`]) into the data directory when the models are shown.
//!
//! Every supported transcription model is offered for download and mirrored
//! at the package's default quant, independently of recommendation ranking.
//!
//! Each entry is normalised into a [`ModelDescriptor`] — the same source-agnostic
//! shape every other producer (HF discovery, on-disk scans, the legacy table)
//! yields — so the catalog is "just another producer". Its explicit capabilities
//! become a [`CapabilityProbe`] with confident `Some(..)` values; the runtime
//! `GgufHeaderProber` is the same shape with `None` where a header omits a key,
//! which is why the two are interchangeable (the catalog is a baked probe).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::{ensure, Context, Result};
use log::warn;
use once_cell::sync::Lazy;
use serde::Deserialize;

use crate::host::Paths;
use crate::models::model::{default_quant_file, ModelDescriptor, ModelSource, QuantFile};
use crate::models::model_capabilities::{CapabilityProbe, Compatibility, KNOWN_ARCHES};

/// Catalog schema this loader understands. The package bumps it on any
/// breaking change; additive fields are ignored.
const SCHEMA: u32 = 2;

const FILE_NAME: &str = "catalog.json";

/// The published list: what is on `main` is what installed copies download.
pub(crate) const CATALOG_URL: &str = "https://raw.githubusercontent.com/AjRoAs/medict/main/crates/medict-core/src/models/catalog/catalog.json";

/// Base URLs tried in order when the Hugging Face download fails. The full
/// file URL is `{mirror}/{repo_id}/{revision}/{filename}` — the same three
/// values that form the HF resolve URL, so a mirror is a plain static host.
/// `scripts/mirror_models.py` populates it from this catalog.
const MIRRORS: &[&str] = &["https://blob.handy.computer"];

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CatalogRoot {
    schema: u32,
    models: Vec<CatalogModel>,
    /// Catalog id of the spoken-language detector for transcription models
    /// without their own language detection.
    #[serde(default)]
    #[allow(dead_code)]
    language_detector: Option<String>,
    /// Benchmark results keyed by catalog id.
    #[serde(default)]
    results: HashMap<String, ModelResults>,
    /// Medict's list order: catalog ids, best first.
    #[serde(default)]
    ranking: Vec<String>,
    /// The small badged onboarding subset, as catalog ids.
    #[serde(default)]
    recommended: Vec<String>,
    #[serde(default)]
    loras: Vec<CatalogLora>,
}

/// A LoRA adapter on Hugging Face, in PEFT format.
#[derive(Debug, Clone, Deserialize)]
pub struct CatalogLora {
    /// Also the name of its folder.
    pub id: String,
    pub name: String,
    pub description: String,
    pub repository: String,
    pub revision: String,
    pub license: Option<String>,
    /// Catalog ids of the models it was made for.
    pub models: Vec<String>,
    pub files: Vec<LoraFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LoraFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

impl LoraFile {
    /// The name it is saved with.
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

impl CatalogLora {
    /// Its id and files name what is written: nothing outside its folder.
    fn is_safe(&self) -> bool {
        !self.id.is_empty()
            && !self.id.starts_with('.')
            && self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            && self
                .files
                .iter()
                .all(|f| ["adapter_model.safetensors", "adapter_config.json"].contains(&f.name()))
    }

    pub fn size_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// One model as written in `catalog.json`. Only the fields Medict needs are
/// declared; serde ignores the rest (license, parameters, …).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogModel {
    /// Stable package id: the HF repo name without `-gguf`.
    id: String,
    name: String,
    /// Editorial copy; empty for models that aren't curated.
    description: String,
    /// HF repo id, e.g. `handy-computer/whisper-small-gguf`.
    repository: String,
    /// Commit the files and hashes are pinned to. Both HF acquisition and
    /// mirror keys use it, so downloaded bytes provably match the hashes.
    revision: String,
    /// The loader architecture (`general.architecture`).
    family: String,
    languages: Vec<String>,
    capabilities: CatalogCaps,
    /// Key of the default file in `files`.
    quant: String,
    /// `asr`, `langid`, `vad` or `diarize`; only `asr` models transcribe.
    role: String,
    /// Every published file, keyed by quant.
    files: HashMap<String, CatalogFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogCaps {
    streaming: bool,
    translate: bool,
    language_detection: bool,
    #[serde(default)]
    timestamps: bool,
}

#[derive(Deserialize)]
struct CatalogFile {
    filename: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize, Default)]
struct ModelResults {
    /// Error percent per language identity, measured at the default quant.
    #[serde(default)]
    accuracy: HashMap<String, AccuracyCell>,
    #[serde(default)]
    performance: Performance,
}

#[derive(Deserialize)]
struct AccuracyCell {
    error: f64,
}

#[derive(Deserialize, Default)]
struct Performance {
    /// Real-time factor on the benchmark GPU (Vulkan).
    accelerated: Option<f64>,
    cpu: Option<f64>,
}

impl CatalogModel {
    fn default_file(&self) -> Option<&CatalogFile> {
        self.files.get(&self.quant)
    }

    /// Medict uses a flat models directory for mirror downloads, so only
    /// transcription models with root-level default files can be offered,
    /// and only those whose family the engine loads. The flat-file rule must
    /// match `offered_models` in `scripts/mirror_models.py`.
    fn is_offered(&self) -> bool {
        self.role == "asr"
            && KNOWN_ARCHES.contains(&self.family.as_str())
            && self
                .default_file()
                .is_some_and(|file| !file.filename.contains(['/', '\\', ':']))
    }

    /// Files ordered largest first, so the list reads F32 → Q4 like the HF repo.
    fn quant_files(&self) -> Vec<QuantFile> {
        let mut files: Vec<QuantFile> = self
            .files
            .iter()
            .map(|(quant, file)| QuantFile {
                filename: file.filename.clone(),
                quant: quant.clone(),
                size_bytes: file.size,
            })
            .collect();
        files.sort_by_key(|f| std::cmp::Reverse(f.size_bytes));
        files
    }
}

// ───────────────────────── scores ─────────────────────────
// The list's 0–100 bars, from the package's benchmarks with the formulas the
// previous generator used.

/// speed = 100·(1 − e^(−rtf/8)), growing toward 100.
const SPEED_SCALE: f64 = 8.0;
/// accuracy = 100·e^(−error/15), decaying from 100.
const ACCURACY_SCALE: f64 = 15.0;
/// No benchmark speed (too heavy to measure): assume slow.
const SPEED_FLOOR: f64 = 10.0;

fn speed_score(results: Option<&ModelResults>) -> f32 {
    let rtf = results.and_then(|r| r.performance.accelerated.or(r.performance.cpu));
    let score = match rtf {
        Some(rtf) if rtf > 0.0 => 100.0 * (1.0 - (-rtf / SPEED_SCALE).exp()),
        _ => SPEED_FLOOR,
    };
    score.round() as f32
}

/// Accuracy on English when measured, else on the model's first language.
fn accuracy_score(model: &CatalogModel, results: Option<&ModelResults>) -> f32 {
    let Some(results) = results else {
        return 0.0;
    };
    let headline = std::iter::once("en".to_string())
        .chain(model.languages.first().map(|l| language_identity(l)))
        .find_map(|language| results.accuracy.get(&language));
    headline
        .map(|cell| (100.0 * (-cell.error / ACCURACY_SCALE).exp()).round() as f32)
        .unwrap_or(0.0)
}

/// The package's language identity (its `languageIdentity`): base code, with
/// the aliases its benchmark keys use.
pub(crate) fn language_identity(language: &str) -> String {
    crate::models::model::canonical_language_code(&language.to_ascii_lowercase()).to_string()
}

// ───────────────────────── descriptions ─────────────────────────

/// A factual one-liner for models the package has no editorial copy for.
fn generated_description(model: &CatalogModel) -> String {
    let mut features = Vec::new();
    if model.capabilities.translate {
        features.push("translation");
    }
    if model.capabilities.language_detection {
        features.push("auto language detection");
    }
    if model.capabilities.streaming {
        features.push("streaming");
    }
    if model.capabilities.timestamps {
        features.push("timestamps");
    }

    let languages: BTreeSet<String> = model
        .languages
        .iter()
        .map(|l| language_identity(l))
        .collect();
    let base = if languages.len() > 1 {
        format!("{}-language speech-to-text", languages.len())
    } else {
        let name = match languages.iter().next().map(String::as_str) {
            None | Some("en") => "English",
            Some("ar") => "Arabic",
            Some("ja") => "Japanese",
            Some("ko") => "Korean",
            Some("ru") => "Russian",
            Some("uk") => "Ukrainian",
            Some("vi") => "Vietnamese",
            Some("zh") => "Chinese",
            Some(other) => other,
        };
        format!("{name} speech-to-text")
    };

    if features.is_empty() {
        format!("{base}.")
    } else {
        format!("{base} with {}.", features.join(", "))
    }
}

impl CatalogRoot {
    fn descriptor(&self, m: &CatalogModel) -> ModelDescriptor {
        // The default download file. Its name is folded into the id so a catalog
        // entry collides (dedups) with the very same file later discovered in
        // the HF cache — both compute `"{repo_id}/{filename}"`.
        let files = m.quant_files();
        let default_filename = default_quant_file(&files, Some(&m.quant))
            .map(|f| f.filename.clone())
            .unwrap_or_default();
        let rank = self.ranking.iter().position(|id| *id == m.id);
        let results = self.results.get(&m.id);

        ModelDescriptor {
            id: format!("{}/{}", m.repository, default_filename),
            source: ModelSource::HuggingFace {
                repo_id: m.repository.clone(),
                // Acquire at the pin: `resolve/<sha>` is immutable (CDN-friendly)
                // and guarantees the bytes match the catalog's hashes.
                revision: m.revision.clone(),
            },
            name: m.name.clone(),
            description: if m.description.is_empty() {
                generated_description(m)
            } else {
                m.description.clone()
            },
            caps: CapabilityProbe {
                verdict: Compatibility::Compatible, // published by transcribe.cpp
                display_name: None,
                architecture: Some(m.family.clone()),
                variant: None,
                languages: Some(m.languages.clone()),
                supports_streaming: Some(m.capabilities.streaming),
                supports_translation: Some(m.capabilities.translate),
                supports_language_detect: Some(m.capabilities.language_detection),
            },
            files,
            default_quant: Some(m.quant.clone()),
            // ModelInfo / the UI bars use 0.0–1.0.
            speed_score: speed_score(results) / 100.0,
            accuracy_score: accuracy_score(m, results) / 100.0,
            recommended_rank: rank.map(|i| i as u32 + 1),
            recommended: self.recommended.contains(&m.id),
        }
    }
}

/// A parsed catalog and what is looked up in it.
#[derive(Default)]
struct Catalog {
    /// Kept for data that deliberately stays out of [`ModelDescriptor`]
    /// (mirrors, results).
    root: CatalogRoot,
    models: Vec<ModelDescriptor>,
    ranks: HashMap<String, u32>,
    languages: HashSet<String>,
}

impl Catalog {
    fn parse(json: &[u8]) -> Result<Catalog> {
        let root: CatalogRoot = serde_json::from_slice(json)?;
        ensure!(
            root.schema == SCHEMA,
            "unsupported catalog schema {}",
            root.schema
        );
        let models: Vec<ModelDescriptor> = root
            .models
            .iter()
            .filter(|m| m.is_offered())
            .map(|m| root.descriptor(m))
            .collect();
        ensure!(!models.is_empty(), "the catalog offers no models");
        Ok(Catalog {
            ranks: models
                .iter()
                .filter_map(|d| d.recommended_rank.map(|r| (d.id.clone(), r)))
                .collect(),
            languages: root
                .models
                .iter()
                .filter(|m| m.role == "asr")
                .flat_map(|m| m.languages.iter().map(|l| language_identity(l)))
                .collect(),
            models,
            root,
        })
    }

    /// The newest readable one of `files`.
    fn newest(files: &[PathBuf]) -> Option<Catalog> {
        let mut files: Vec<_> = files
            .iter()
            .filter_map(|f| Some((std::fs::metadata(f).ok()?.modified().ok()?, f)))
            .collect();
        files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        files.into_iter().find_map(|(_, file)| {
            std::fs::read(file)
                .map_err(anyhow::Error::from)
                .and_then(|json| Catalog::parse(&json))
                .map_err(|e| warn!("Model catalog {} not used: {e:#}", file.display()))
                .ok()
        })
    }
}

/// The catalog in use. Replaced ones are leaked, so that lookups can hand out
/// `'static` references: a few hundred KB each time the published list changes.
static CURRENT: Lazy<RwLock<&'static Catalog>> = Lazy::new(|| {
    // Tests have no resources directory.
    #[cfg(debug_assertions)]
    let catalog = Catalog::newest(&[
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/models/catalog/catalog.json")
    ]);
    #[cfg(not(debug_assertions))]
    let catalog = None;
    RwLock::new(Box::leak(Box::new(catalog.unwrap_or_default())))
});

fn current() -> &'static Catalog {
    *CURRENT.read().unwrap_or_else(|e| e.into_inner())
}

fn install(catalog: Catalog) {
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Box::leak(Box::new(catalog));
}

fn downloaded_file(paths: &Paths) -> PathBuf {
    paths.data_dir.join(FILE_NAME)
}

/// Reads the installed catalog or the downloaded one, whichever is newer: an
/// update of the program can bring a later list than the last download.
pub(crate) fn load(paths: &Paths) {
    match Catalog::newest(&[downloaded_file(paths), paths.resources_dir.join(FILE_NAME)]) {
        Some(catalog) => install(catalog),
        None => warn!("No model catalog in {}", paths.resources_dir.display()),
    }
}

/// Keeps `json` as the downloaded catalog and uses it from now on. `false` if
/// it is the one already kept; an unusable one changes nothing.
pub(crate) fn update(paths: &Paths, json: &[u8]) -> Result<bool> {
    let file = downloaded_file(paths);
    if std::fs::read(&file).is_ok_and(|kept| kept == json) {
        return Ok(false);
    }
    let catalog = Catalog::parse(json).context("the downloaded model catalog")?;
    crate::settings::atomic_write(&file, json)?;
    install(catalog);
    Ok(true)
}

/// Transcription models: the only role Medict can load. Language ID, VAD and
/// diarization models are published alongside them but produce no text.
fn transcription_models() -> impl Iterator<Item = &'static CatalogModel> {
    current().root.models.iter().filter(|m| m.role == "asr")
}

/// FLEURS test error percentage for the exact catalog download and language.
/// Different quantizations and unmeasured languages have no comparable result.
pub fn fleurs_error(id: &str, language: &str) -> Option<f64> {
    let (repo, filename) = id.rsplit_once('/')?;
    let model = transcription_models().find(|m| {
        m.repository == repo
            && m.quant == "Q8_0"
            && m.default_file().is_some_and(|f| f.filename == filename)
    })?;
    current()
        .root
        .results
        .get(&model.id)?
        .accuracy
        .get(&language_identity(language))
        .map(|cell| cell.error)
}

/// Whether the picker offers this language identity.
pub fn offers_language(identity: &str) -> bool {
    current().languages.contains(identity)
}

/// The LoRAs made for a model, by its registry id (any of its quants).
pub fn loras_for(model_id: &str) -> Vec<&'static CatalogLora> {
    let root = &current().root;
    let Some(model) = transcription_models().find(|m| {
        model_id
            .strip_prefix(m.repository.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|file| m.files.values().any(|f| f.filename == file))
    }) else {
        return Vec::new();
    };
    root.loras
        .iter()
        .filter(|l| l.models.contains(&model.id) && l.is_safe())
        .collect()
}

/// The LoRA with this id.
pub fn lora(id: &str) -> Option<&'static CatalogLora> {
    current()
        .root
        .loras
        .iter()
        .find(|l| l.id == id && l.is_safe())
}

/// Every transcription model Medict can download, normalised into descriptors.
pub fn models() -> &'static [ModelDescriptor] {
    &current().models
}

/// A mirror copy of a catalog model's file, with the expected content hash for
/// end-to-end verification. Mirrors are untrusted bit-pipes: the sha256 here
/// (from the catalog, which comes from Medict's own repository) is the trust
/// anchor.
pub struct MirrorFile {
    pub url: String,
    pub sha256: String,
    /// Catalog size — drives progress totals and resume sanity checks.
    pub size_bytes: u64,
}

/// Ordered mirror URLs for an offered catalog model's file — any listed quant,
/// not just the default — or empty when the model isn't offered from the
/// catalog. `model_id` is the registry id (`"{repo_id}/{filename}"`). (The
/// mirror only hosts default quants; a miss there just 404s and the caller
/// reports it, so listing every quant here costs nothing.)
pub fn mirror_fallbacks(model_id: &str) -> Vec<MirrorFile> {
    let Some((m, file)) = transcription_models()
        .filter(|m| m.is_offered())
        .find_map(|m| {
            m.files
                .values()
                .find(|f| format!("{}/{}", m.repository, f.filename) == model_id)
                .map(|f| (m, f))
        })
    else {
        return Vec::new();
    };
    mirror_files(
        &m.repository,
        &m.revision,
        &file.filename,
        &file.sha256,
        file.size,
    )
}

fn mirror_files(
    repository: &str,
    revision: &str,
    filename: &str,
    sha256: &str,
    size_bytes: u64,
) -> Vec<MirrorFile> {
    MIRRORS
        .iter()
        .map(|base| MirrorFile {
            url: format!(
                "{}/{}/{}/{}",
                base.trim_end_matches('/'),
                repository,
                revision,
                filename
            ),
            sha256: sha256.to_string(),
            size_bytes,
        })
        .collect()
}

/// The catalog descriptor + specific `files[]` entry owning `filename`,
/// matched across every listed quant (not just the default) of every offered
/// transcription model. `repo_id`, when given, must also match — the HF-cache
/// scan uses it to keep a foreign repo that happens to reuse a catalog
/// filename from masquerading as ours.
pub fn file_in_catalog(
    filename: &str,
    repo_id: Option<&str>,
) -> Option<(&'static ModelDescriptor, &'static QuantFile)> {
    models().iter().find_map(|d| {
        if let Some(repo) = repo_id {
            match &d.source {
                ModelSource::HuggingFace { repo_id: r, .. } if r == repo => {}
                _ => return None,
            }
        }
        d.files
            .iter()
            .find(|f| f.filename == filename)
            .map(|f| (d, f))
    })
}

/// Recommended rank for a model id (lower = higher priority). Returns
/// `u32::MAX` for unranked/unknown ids so they sort last in an ascending sort.
pub fn rank_of(model_id: &str) -> u32 {
    current().ranks.get(model_id).copied().unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_parses_and_offers_models() {
        assert!(!models().is_empty(), "the catalog should offer models");
    }

    #[test]
    fn ids_are_unique() {
        let mut ids: Vec<&str> = models().iter().map(|d| d.id.as_str()).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(before, ids.len(), "catalog descriptor ids must be unique");
    }

    #[test]
    fn only_transcription_models_are_loaded() {
        // Language ID (ecapa_tdnn), VAD (silero_vad) and diarization
        // (sortformer) models are published but produce no transcription text.
        for arch in ["ecapa_tdnn", "silero_vad", "sortformer"] {
            assert!(
                models()
                    .iter()
                    .all(|d| d.caps.architecture.as_deref() != Some(arch)),
                "{arch} must not be in the transcription catalog"
            );
        }
    }

    #[test]
    fn all_flat_asr_models_are_offered_at_the_package_default() {
        for m in transcription_models().filter(|m| {
            KNOWN_ARCHES.contains(&m.family.as_str())
                && m.default_file().is_some_and(|f| !f.filename.contains('/'))
        }) {
            let id = format!("{}/{}", m.repository, m.default_file().unwrap().filename);
            let desc = models()
                .iter()
                .find(|d| d.id == id)
                .expect("ASR model is offered");
            assert_eq!(desc.default_quant.as_deref(), Some(m.quant.as_str()));
            // Other publishers' repositories don't all have a Q8_0.
            if m.repository.starts_with("handy-computer/") {
                assert_eq!(m.quant, "Q8_0");
            }
        }
    }

    #[test]
    fn scores_are_normalised_0_to_1() {
        for d in models().iter() {
            assert!((0.0..=1.0).contains(&d.speed_score), "{} speed", d.id);
            assert!((0.0..=1.0).contains(&d.accuracy_score), "{} acc", d.id);
        }
    }

    #[test]
    fn every_description_is_filled() {
        for d in models().iter() {
            assert!(!d.description.is_empty(), "{}: empty description", d.id);
        }
    }

    #[test]
    fn ranking_names_offered_models() {
        let root = &current().root;
        assert!(!root.recommended.is_empty());
        for id in root.ranking.iter().chain(&root.recommended) {
            let model = transcription_models()
                .find(|m| m.id == *id)
                .unwrap_or_else(|| panic!("ranked model {id} is not in the catalog"));
            assert!(model.is_offered(), "ranked model {id} is not offered");
        }
    }

    #[test]
    fn every_lora_is_for_an_offered_model_and_stays_in_its_folder() {
        let loras = &current().root.loras;
        assert!(!loras.is_empty());
        let ids: HashSet<_> = loras.iter().map(|l| &l.id).collect();
        assert_eq!(ids.len(), loras.len());
        for l in loras {
            assert!(l.is_safe() && l.files.len() == 2, "{}", l.id);
            assert!(l.files.iter().all(|f| f.sha256.len() == 64), "{}", l.id);
            for id in &l.models {
                let model = transcription_models().find(|m| m.id == *id).unwrap();
                let file = &model.default_file().unwrap().filename;
                let registry_id = format!("{}/{file}", model.repository);
                assert!(loras_for(&registry_id).iter().any(|o| o.id == l.id));
            }
        }
        let large = "handy-computer/whisper-large-v3-gguf/whisper-large-v3-Q8_0.gguf";
        assert!(loras_for(large)
            .iter()
            .any(|l| l.id == "whisper-large-v3-chileno-lora"));

        let mut bad = loras[0].clone();
        bad.id = "../models".into();
        assert!(!bad.is_safe());
        bad.id = "fine".into();
        bad.files[0].path = "../chosen.json".into();
        assert!(!bad.is_safe());
    }

    #[test]
    fn an_unusable_download_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(dir.path());
        for json in [
            "404: Not Found",
            r#"{"schema": 3, "models": []}"#,
            r#"{"schema": 2, "models": []}"#,
        ] {
            assert!(update(&paths, json.as_bytes()).is_err(), "{json}");
        }
        assert!(!downloaded_file(&paths).exists());
        assert!(!models().is_empty());
    }

    #[test]
    fn the_newest_readable_catalog_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/models/catalog/catalog.json");
        let json = std::fs::read_to_string(source).unwrap();
        let file = |name: &str, text: &str, age: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let time = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
            path
        };
        let files = [
            file("old", &json, 300),
            file("new", &json.replace("whisper-tiny.en", "renamed"), 200),
            file("broken", "{", 100),
            dir.path().join("missing"),
        ];
        let catalog = Catalog::newest(&files).unwrap();
        assert!(catalog.root.models.iter().any(|m| m.id == "renamed"));
        assert!(Catalog::newest(&files[2..]).is_none());
    }

    #[test]
    fn every_offered_model_has_mirror_fallbacks_with_hashes() {
        // The mirror fallback is the safety net for HF outages and blocked
        // networks; an offered entry without one silently loses that net.
        for d in models().iter() {
            let mirrors = mirror_fallbacks(&d.id);
            assert!(!mirrors.is_empty(), "{}: no mirror fallbacks", d.id);
            for m in &mirrors {
                assert_eq!(m.sha256.len(), 64, "{}: mirror entry lacks a sha256", d.id);
                assert!(m.size_bytes > 0, "{}: mirror entry lacks a size", d.id);
                assert!(m.url.starts_with("https://"), "{}: bad url {}", d.id, m.url);
            }
        }
    }

    #[test]
    fn catalog_architectures_are_known_to_capability_probe() {
        let missing: BTreeSet<&str> = models()
            .iter()
            .filter_map(|d| d.caps.architecture.as_deref())
            .filter(|arch| !KNOWN_ARCHES.contains(arch))
            .collect();

        assert!(
            missing.is_empty(),
            "catalog architecture(s) missing from KNOWN_ARCHES: {:?}",
            missing
        );
    }

    #[test]
    fn generated_descriptions_read_naturally() {
        let english = transcription_models()
            .find(|m| m.id == "whisper-tiny.en")
            .unwrap();
        assert!(generated_description(english).starts_with("English speech-to-text"));
        let whisper = transcription_models()
            .find(|m| m.id == "whisper-tiny")
            .unwrap();
        assert!(generated_description(whisper).contains("-language speech-to-text with"));
    }
}
