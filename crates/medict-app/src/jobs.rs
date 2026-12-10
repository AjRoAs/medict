//! One ordered background thread for work that must not run on the UI thread
//! (blocking `Core` calls). Shared by the settings window and the wizard.

use log::warn;
use std::sync::mpsc::{self, Sender};

pub type Job = Box<dyn FnOnce() + Send>;

/// Starts a thread that runs the queued jobs in order. A panicking job is
/// logged and the next one still runs. The thread ends with the last sender.
pub fn spawn_worker(name: &str) -> Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    let label = name.to_string();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            for job in rx {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                    warn!("A {label} job panicked");
                }
            }
        })
        .expect("spawning a worker thread");
    tx
}
