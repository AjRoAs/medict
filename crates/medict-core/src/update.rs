//! New versions of medict: finds them in the releases on GitHub, downloads
//! the installer and runs it. Only installed copies on Windows update
//! themselves; the user decides when (see `Core::download_update`).
//!
//! The notes of a release say what is new and what breaks in sections with
//! fixed headings ([`NEWS`], [`BREAKING`]): keep writing them in every release.

use crate::host::Paths;
use crate::models::model::ModelManager;
use anyhow::{bail, Context, Result};
use hf_hub::api::tokio::CancellationToken;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

const RELEASES_URL: &str = "https://api.github.com/repos/AjRoAs/medict/releases?per_page=30";
const INSTALLER: &str = "_x64-setup.exe";

/// Headings of a section of the notes, in English and in Spanish.
type Headings = [&'static str; 2];
const NEWS: Headings = ["New in this version", "Novedades"];
const BREAKING: Headings = ["Breaking changes", "Qué se rompe"];

/// A version newer than this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    url: String,
    size: u64,
    sha256: String,
    /// Version and notes of every release since this one, newest first.
    notes: Vec<(String, String)>,
}

/// What the notes say about things that stop working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Breaking {
    /// Some version doesn't say.
    Unstated,
    Nothing,
    /// Markdown.
    Changes(String),
}

impl Update {
    /// What is new, as Markdown, in `language` ("es" or "en") if it is written in it.
    pub fn news(&self, language: &str) -> String {
        self.join(|body| section(body, NEWS, language))
    }

    pub fn breaking(&self, language: &str) -> Breaking {
        let read = |body: &str| section(body, BREAKING, language);
        let changes = self.join(|body| read(body).filter(|s| !says_nothing(s)));
        if !changes.is_empty() {
            Breaking::Changes(changes)
        } else if self.notes.iter().all(|(_, body)| read(body).is_some()) {
            Breaking::Nothing
        } else {
            Breaking::Unstated
        }
    }

    /// The part `of` each version, under its number if there are several versions.
    fn join(&self, of: impl Fn(&str) -> Option<String>) -> String {
        let parts = self.notes.iter().filter_map(|(version, body)| {
            let part = of(body)?;
            Some(if self.notes.len() > 1 {
                format!("**{version}**\n{part}")
            } else {
                part
            })
        });
        parts.collect::<Vec<_>>().join("\n\n")
    }
}

fn section(body: &str, headings: Headings, language: &str) -> Option<String> {
    let find = |heading: &str| {
        let mut lines = body.lines().map(str::trim);
        lines.find(|l| {
            l.starts_with('#') && l.trim_matches(['#', ' ']).eq_ignore_ascii_case(heading)
        })?;
        let text: Vec<_> = lines
            .take_while(|l| !l.starts_with('#') && *l != "---")
            .collect();
        let text = text.join("\n").trim().to_string();
        (!text.is_empty()).then_some(text)
    };
    let [en, es] = headings;
    let (first, second) = if language == "es" { (es, en) } else { (en, es) };
    find(first).or_else(|| find(second))
}

fn says_nothing(section: &str) -> bool {
    let text = section.trim_matches(|c: char| !c.is_alphanumeric());
    ["nothing", "none", "nada"].contains(&text.to_lowercase().as_str())
}

/// "v0.80.0" or "0.80" as numbers.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let mut out = [0; 3];
    let parts: Vec<_> = version.trim_start_matches('v').split('.').collect();
    if parts.len() > out.len() {
        return None;
    }
    for (n, part) in out.iter_mut().zip(parts) {
        *n = part.parse().ok()?;
    }
    Some(out)
}

fn is_newer(version: &str) -> bool {
    numbers(version) > numbers(env!("CARGO_PKG_VERSION"))
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
    browser_download_url: String,
}

/// The newest release after `current` that can be installed.
fn newest(releases: Vec<Release>, current: [u64; 3]) -> Option<Update> {
    let mut newer: Vec<_> = releases
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let version = numbers(&r.tag_name).filter(|v| *v > current)?;
            // A release still being published has no installer yet.
            let asset = r.assets.iter().find(|a| a.name.ends_with(INSTALLER))?;
            let sha256 = asset.digest.as_deref()?.strip_prefix("sha256:")?;
            let file = (
                asset.browser_download_url.clone(),
                asset.size,
                sha256.to_lowercase(),
            );
            Some((version, file, r.body.unwrap_or_default()))
        })
        .collect();
    newer.sort_by_key(|(version, ..)| std::cmp::Reverse(*version));
    // Written again from the numbers: it goes into a file name.
    let text = |[a, b, c]: [u64; 3]| format!("{a}.{b}.{c}");
    let (version, (url, size, sha256), _) = newer.first()?.clone();
    Some(Update {
        version: text(version),
        url,
        size,
        sha256,
        notes: newer.into_iter().map(|(v, _, b)| (text(v), b)).collect(),
    })
}

/// Asks GitHub for a newer version.
pub(crate) async fn check() -> Result<Option<Update>> {
    let url = RELEASES_URL.to_string();
    // Debug builds only: try an update without publishing it.
    #[cfg(debug_assertions)]
    let url = std::env::var("MEDICT_UPDATE_URL").unwrap_or(url);
    let releases = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        // GitHub refuses requests without one.
        .user_agent("medict")
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let current = numbers(env!("CARGO_PKG_VERSION")).context("reading this version")?;
    Ok(newest(releases, current))
}

/// Whether this copy was put here by the installer, and so can be updated by it.
pub fn supported() -> bool {
    cfg!(windows)
        && std::env::current_exe().is_ok_and(|exe| exe.with_file_name("uninstall.exe").exists())
}

/// The installer waiting to run, as kept in `ready.json`.
#[derive(Serialize, Deserialize)]
struct Ready {
    version: String,
    sha256: String,
}

fn dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("updates")
}

fn installer(paths: &Paths, version: &str) -> PathBuf {
    dir(paths).join(format!("medict_{version}{INSTALLER}"))
}

fn read_ready(paths: &Paths) -> Option<Ready> {
    let json = std::fs::read(dir(paths).join("ready.json")).ok()?;
    let ready: Ready = serde_json::from_slice(&json).ok()?;
    is_newer(&ready.version).then_some(ready)
}

/// The version whose installer is downloaded and will run when medict closes.
pub fn ready(paths: &Paths) -> Option<String> {
    read_ready(paths).map(|r| r.version)
}

/// Downloads the installer and leaves it ready. `false` if it was cancelled.
pub(crate) async fn download(
    paths: &Paths,
    update: &Update,
    cancel: &CancellationToken,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> Result<bool> {
    let path = installer(paths, &update.version);
    std::fs::create_dir_all(dir(paths))?;
    let (url, size, sha256) = (&update.url, update.size, &update.sha256);
    // A whole file already there is only checked.
    if !ModelManager::download_checked("medict", url, &path, size, sha256, cancel, progress).await?
    {
        return Ok(false);
    }
    let ready = Ready {
        version: update.version.clone(),
        sha256: update.sha256.clone(),
    };
    std::fs::write(dir(paths).join("ready.json"), serde_json::to_vec(&ready)?)?;
    Ok(true)
}

/// Forgets the installer that was waiting.
pub(crate) fn discard(paths: &Paths) -> Result<()> {
    match std::fs::remove_file(dir(paths).join("ready.json")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Starts the installer that was waiting, if any; medict must exit right after,
/// because the installer replaces it. `restart` opens medict again at the end.
/// Each download is tried once: if it fails, the next check offers it again.
pub fn install(paths: &Paths, restart: bool) -> Result<bool> {
    let Some(ready) = read_ready(paths).filter(|_| supported()) else {
        // Left by an update that is done.
        let _ = std::fs::remove_dir_all(dir(paths));
        return Ok(false);
    };
    discard(paths)?;
    let path = installer(paths, &ready.version);
    if ModelManager::compute_sha256(&path)? != ready.sha256 {
        let _ = std::fs::remove_file(&path);
        bail!("{} has changed since it was downloaded", path.display());
    }
    let exe = std::env::current_exe()?;
    let folder = exe.parent().context("the folder of medict")?;
    let mut command = std::process::Command::new(&path);
    // Silent, and without putting back the desktop icon if the user deleted it.
    command.args(["/S", "/NS"]);
    if restart {
        command.arg("/R");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // NSIS wants it last and without quotes, even with spaces.
        command.raw_arg(format!("/D={}", folder.display()));
    }
    #[cfg(not(windows))]
    let _ = folder;
    command
        .spawn()
        .with_context(|| format!("starting {}", path.display()))?;
    log::info!("Installing medict {}", ready.version);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, body: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag, "draft": false, "prerelease": false, "body": body,
            "assets": [
                {"name": "SHA256SUMS.txt", "size": 1, "digest": "sha256:00", "browser_download_url": "sums"},
                {"name": format!("medict_{tag}_x64-setup.exe"), "size": 5, "digest": "sha256:AB", "browser_download_url": tag},
            ],
        })
    }

    fn find(releases: Vec<serde_json::Value>) -> Option<Update> {
        let releases = serde_json::from_value(releases.into()).unwrap();
        newest(releases, [0, 79, 0])
    }

    #[test]
    fn finds_the_newest_version_that_can_be_installed() {
        assert_eq!(
            find(vec![release("v0.79.0", ""), release("v0.9.0", "")]),
            None
        );
        let mut unfinished = release("v0.90.0", "");
        unfinished["assets"] = serde_json::json!([]);
        let mut preview = release("v0.91.0", "");
        preview["prerelease"] = true.into();
        let odd = release("v0.92.0-../x", "");
        let found = find(vec![
            release("v0.80.0", ""),
            unfinished,
            preview,
            odd,
            release("v0.100.0", ""),
        ]);
        let found = found.unwrap();
        assert_eq!(
            (found.version.as_str(), found.url.as_str()),
            ("0.100.0", "v0.100.0")
        );
        assert_eq!((found.size, found.sha256.as_str()), (5, "ab"));
    }

    #[test]
    fn says_what_is_new_and_what_breaks_since_this_version() {
        let safe = "### New in this version\n- Faster\n### Novedades\n- Más rápido\n\n### Breaking changes\nNothing.\n### Qué se rompe\nNada.\n---\nx";
        let update = find(vec![release("v0.80.0", safe)]).unwrap();
        assert_eq!(update.news("es"), "- Más rápido");
        assert_eq!(update.news("en"), "- Faster");
        assert_eq!(update.breaking("es"), Breaking::Nothing);

        // What an update skips over counts too, and English stands in for Spanish.
        let breaks = "## Breaking changes\n- Old LoRAs must be trained again";
        let update = find(vec![release("v0.81.0", safe), release("v0.80.0", breaks)]).unwrap();
        let text = "**0.80.0**\n- Old LoRAs must be trained again";
        assert_eq!(update.breaking("es"), Breaking::Changes(text.into()));

        let update = find(vec![release("v0.81.0", safe), release("v0.80.0", "")]).unwrap();
        assert_eq!(update.breaking("es"), Breaking::Unstated);
    }

    #[test]
    fn an_installer_waits_until_it_is_discarded_or_old() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(root.path());
        assert_eq!(ready(&paths), None);
        std::fs::create_dir_all(dir(&paths)).unwrap();
        let write = |version: &str| {
            let json = format!(r#"{{"version":"{version}","sha256":"ab"}}"#);
            std::fs::write(dir(&paths).join("ready.json"), json).unwrap();
        };
        write(env!("CARGO_PKG_VERSION"));
        assert_eq!(ready(&paths), None);
        write("999.0.0");
        assert_eq!(ready(&paths).as_deref(), Some("999.0.0"));
        discard(&paths).unwrap();
        discard(&paths).unwrap();
        assert_eq!(ready(&paths), None);
        // Nothing to install: the folder goes.
        assert!(!install(&paths, false).unwrap() && !dir(&paths).exists());
    }
}
