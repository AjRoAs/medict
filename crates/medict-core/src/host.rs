//! `Host`: the core's only link to the outside world (paths and events).

use crate::events::{CoreEvent, Notice};
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Directories the core reads and writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub data_dir: PathBuf,
    pub models_dir: PathBuf,
    pub profiles_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub resources_dir: PathBuf,
}

impl Paths {
    /// Per-user locations for the installed app.
    pub fn for_app() -> Result<Paths> {
        let dirs = directories::ProjectDirs::from("com", "ajroas", "medict")
            .context("could not determine the user's home directory")?;
        let data_dir = dirs.data_dir().to_path_buf();
        let resources_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.join("resources")))
            .unwrap_or_else(|| data_dir.join("resources"));
        Ok(Paths {
            models_dir: data_dir.join("models"),
            profiles_dir: data_dir.join("profiles"),
            logs_dir: data_dir.join("logs"),
            resources_dir,
            data_dir,
        })
    }

    /// Everything under `root`; for tests.
    pub fn in_dir(root: &Path) -> Paths {
        Paths {
            data_dir: root.to_path_buf(),
            models_dir: root.join("models"),
            profiles_dir: root.join("profiles"),
            logs_dir: root.join("logs"),
            resources_dir: root.join("resources"),
        }
    }
}

struct Inner {
    paths: Paths,
    tx: Sender<CoreEvent>,
}

/// Cheap to clone; shared by every core component.
#[derive(Clone)]
pub struct Host {
    inner: Arc<Inner>,
}

impl Host {
    pub fn new(paths: Paths) -> (Host, Receiver<CoreEvent>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (
            Host {
                inner: Arc::new(Inner { paths, tx }),
            },
            rx,
        )
    }

    /// Sends an event. Dropped silently if the receiver is gone (shutdown).
    pub fn emit(&self, e: CoreEvent) {
        let _ = self.inner.tx.send(e);
    }

    pub fn paths(&self) -> &Paths {
        &self.inner.paths
    }

    pub fn notice(&self, n: Notice) {
        self.emit(CoreEvent::Notice(n));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{DictationState, NoticeCode, NoticeLevel};

    #[test]
    fn host_emits_events_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let (host, rx) = Host::new(Paths::in_dir(tmp.path()));
        host.emit(CoreEvent::State(DictationState::Recording));
        host.emit(CoreEvent::Level(0.5));
        assert_eq!(
            rx.try_recv().unwrap(),
            CoreEvent::State(DictationState::Recording)
        );
        assert_eq!(rx.try_recv().unwrap(), CoreEvent::Level(0.5));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn notice_uses_code_level() {
        assert_eq!(NoticeCode::PasteFailed.level(), NoticeLevel::Error);
        assert_eq!(NoticeCode::MicrophoneSilent.level(), NoticeLevel::Warning);
        assert_eq!(
            NoticeCode::FocusChangedDuringProgressive.level(),
            NoticeLevel::Warning
        );
    }

    #[test]
    fn notice_shortcut_emits_notice_event() {
        let tmp = tempfile::tempdir().unwrap();
        let (host, rx) = Host::new(Paths::in_dir(tmp.path()));
        host.notice(Notice::new(NoticeCode::PasteFailed).with_detail("x"));
        match rx.try_recv().unwrap() {
            CoreEvent::Notice(n) => {
                assert_eq!(n.code, NoticeCode::PasteFailed);
                assert_eq!(n.level, NoticeLevel::Error);
                assert_eq!(n.detail.as_deref(), Some("x"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
