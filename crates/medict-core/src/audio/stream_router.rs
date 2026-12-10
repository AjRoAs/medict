//! Routes real-time audio frames to the active streaming transcription
//! worker. Shared between the transcription side (opens/closes the route) and
//! the audio recorder's per-frame callback (feeds frames). The recorder holds
//! an `Arc<StreamRouter>` directly, so a frame with no stream pending costs a
//! single relaxed atomic load: no lock, no lookup.

use crate::engine::EngineError;
use crate::transcription::RunOutcome;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

/// What a finalize request answers: what the live decode (a stream, or chunks
/// decoded while recording) produced, or `None` when there is no usable live
/// result (the caller falls back to batch transcription). `Err(Cancelled)` if
/// the finalize itself was cancelled.
pub type StreamFinalizeReply = Result<Option<RunOutcome>, EngineError>;

/// Commands sent to the streaming worker thread. Audio frames and the finalize
/// request travel the same channel so FIFO ordering guarantees every fed frame
/// is processed before finalize runs.
pub enum StreamCmd {
    Feed(Vec<f32>),
    /// Flush the live decode and reply with what it decoded. `samples` is the
    /// whole recording's length, for a chunked decode that checks it saw it all.
    Finalize {
        reply: mpsc::Sender<StreamFinalizeReply>,
        samples: usize,
    },
    Cancel,
}

/// One streaming worker's command channel.
pub struct Route {
    pub tx: mpsc::Sender<StreamCmd>,
    /// Set on cancel, so the worker drops audio still queued ahead of the
    /// `Cancel` instead of decoding it.
    pub cancelled: Arc<AtomicBool>,
}

pub struct StreamRouter {
    /// The active streaming worker's route, present from `open` until
    /// `take`/`clear`.
    route: Mutex<Option<Route>>,
    /// True while a stream is pending or active (channel is open). The audio
    /// callback checks this first to avoid the mutex lock when no stream runs.
    open: Arc<AtomicBool>,
}

impl Default for StreamRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamRouter {
    pub fn new() -> Self {
        Self {
            route: Mutex::new(None),
            open: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Open a fresh command channel for a new streaming session, returning the
    /// receiver the worker should drain and its cancel flag. Caller must
    /// ensure no prior channel is still open.
    pub fn open(&self) -> (mpsc::Receiver<StreamCmd>, Arc<AtomicBool>) {
        let (tx, rx) = mpsc::channel::<StreamCmd>();
        let cancelled = Arc::new(AtomicBool::new(false));
        *self.route.lock().unwrap() = Some(Route {
            tx,
            cancelled: Arc::clone(&cancelled),
        });
        self.open.store(true, Ordering::Relaxed);
        (rx, cancelled)
    }

    /// Take the route out (closing the channel to new feeds), so the caller
    /// can send the final `Finalize`/`Cancel` command.
    pub fn take(&self) -> Option<Route> {
        self.open.store(false, Ordering::Relaxed);
        self.route.lock().unwrap().take()
    }

    /// Drop the channel and mark closed without sending a final command (used
    /// when the worker exits without a finalize/cancel handshake).
    pub fn clear(&self) {
        self.open.store(false, Ordering::Relaxed);
        *self.route.lock().unwrap() = None;
    }

    /// Forward a 16 kHz frame to the active streaming worker. Cheap no-op (a
    /// single relaxed atomic load) when no stream is pending.
    pub fn feed(&self, frame: &[f32]) {
        if !self.open.load(Ordering::Relaxed) {
            return;
        }
        if let Some(route) = self.route.lock().unwrap().as_ref() {
            let _ = route.tx.send(StreamCmd::Feed(frame.to_vec()));
        }
    }

    /// Whether a stream is pending or active.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_reaches_only_an_open_route() {
        let router = StreamRouter::new();
        router.feed(&[0.1]); // no route: dropped
        let (rx, _cancelled) = router.open();
        assert!(router.is_open());
        router.feed(&[0.2, 0.3]);
        match rx.try_recv().unwrap() {
            StreamCmd::Feed(frame) => assert_eq!(frame, vec![0.2, 0.3]),
            _ => panic!("expected a frame"),
        }
        assert!(rx.try_recv().is_err(), "the earlier frame was dropped");
        assert!(router.take().is_some());
        assert!(!router.is_open());
        router.feed(&[0.4]);
        assert!(rx.try_recv().is_err());
    }
}
