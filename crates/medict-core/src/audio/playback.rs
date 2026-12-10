//! Plays a dictation's 16 kHz audio on the default output device (spec
//! §7.3): from a position, with pause/resume, stop, seek and progress.
//!
//! The output stream lives on its own thread (a cpal stream is not `Send`
//! everywhere); the audio callback reads the shared position, so pause and
//! seek take effect at the next buffer.

use crate::store::SAMPLE_RATE;
use anyhow::{anyhow, Context, Result};
use handy_cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use handy_cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use log::{debug, warn};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// How often the progress callback runs while playing.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// No seek pending (see [`Shared::seek_to`]).
const NO_SEEK: u64 = u64::MAX;

/// Where a playback is, for the progress callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackProgress {
    pub position_ms: u64,
    pub total_ms: u64,
    pub paused: bool,
    /// The last call: the audio ended or the playback was stopped.
    pub finished: bool,
}

/// Milliseconds to a sample index at the store's rate.
pub fn ms_to_sample(ms: u64) -> usize {
    usize::try_from(ms.saturating_mul(u64::from(SAMPLE_RATE)) / 1000).unwrap_or(usize::MAX)
}

/// A sample index to milliseconds at the store's rate.
pub fn sample_to_ms(sample: usize) -> u64 {
    (sample as u64).saturating_mul(1000) / u64::from(SAMPLE_RATE)
}

/// `pos` moved by `delta_ms`, kept inside `0..=len`.
pub fn seek_position(pos: usize, delta_ms: i64, len: usize) -> usize {
    let delta = ms_to_sample(delta_ms.unsigned_abs());
    if delta_ms < 0 {
        pos.saturating_sub(delta)
    } else {
        pos.saturating_add(delta).min(len)
    }
}

/// State shared by the audio callback, the progress thread and the caller.
struct Shared {
    samples: Arc<[f32]>,
    /// Current source position, as `f64` bits (written by the callback).
    pos: AtomicU64,
    /// A seek for the callback to apply (source sample index), or `NO_SEEK`.
    seek_to: AtomicU64,
    paused: AtomicBool,
    stop: AtomicBool,
}

impl Shared {
    fn position(&self) -> usize {
        let pending = self.seek_to.load(Ordering::Acquire);
        if pending != NO_SEEK {
            return pending as usize;
        }
        f64::from_bits(self.pos.load(Ordering::Acquire)) as usize
    }

    fn progress(&self, finished: bool) -> PlaybackProgress {
        PlaybackProgress {
            position_ms: sample_to_ms(self.position().min(self.samples.len())),
            total_ms: sample_to_ms(self.samples.len()),
            paused: self.paused.load(Ordering::Acquire),
            finished,
        }
    }
}

struct Session {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Session {
    fn end(mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One playback at a time. Cheap to share behind an `Arc`.
#[derive(Default)]
pub struct Playback {
    session: Mutex<Option<Session>>,
}

impl Playback {
    pub fn new() -> Playback {
        Playback::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Session>> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Plays `samples` (16 kHz mono) from `from_ms`, replacing any playback.
    /// `on_progress` runs on the playback thread every 100 ms and once more
    /// with `finished` at the end. Fails if no output device can be opened.
    pub fn play(
        &self,
        samples: Arc<[f32]>,
        from_ms: u64,
        on_progress: impl Fn(PlaybackProgress) + Send + 'static,
    ) -> Result<()> {
        self.stop();
        let start = ms_to_sample(from_ms).min(samples.len());
        let shared = Arc::new(Shared {
            samples,
            pos: AtomicU64::new((start as f64).to_bits()),
            seek_to: AtomicU64::new(NO_SEEK),
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("playback".into())
            .spawn(move || run(thread_shared, ready_tx, on_progress))
            .context("starting the playback thread")?;
        match ready_rx.recv() {
            Ok(Ok(())) => {
                *self.lock() = Some(Session {
                    shared,
                    thread: Some(thread),
                });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("the playback thread stopped"))
            }
        }
    }

    /// Whether a playback is running or paused.
    pub fn is_active(&self) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|s| !s.shared.stop.load(Ordering::Acquire))
    }

    /// Pauses a running playback or resumes a paused one; returns whether it
    /// is paused now (`false` when nothing is playing).
    pub fn toggle_pause(&self) -> bool {
        match self.lock().as_ref() {
            Some(s) => !s.shared.paused.fetch_xor(true, Ordering::AcqRel),
            None => false,
        }
    }

    /// Moves the playback by `delta_ms` (negative: back), within the audio.
    pub fn seek(&self, delta_ms: i64) {
        if let Some(s) = self.lock().as_ref() {
            let to = seek_position(s.shared.position(), delta_ms, s.shared.samples.len());
            s.shared.seek_to.store(to as u64, Ordering::Release);
        }
    }

    /// Stops and forgets the playback. Waits for its thread.
    pub fn stop(&self) {
        let session = self.lock().take();
        if let Some(session) = session {
            session.end();
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The playback thread: opens the stream, reports progress until the end
/// or a stop, then drops the stream.
fn run(
    shared: Arc<Shared>,
    ready: mpsc::Sender<Result<()>>,
    on_progress: impl Fn(PlaybackProgress),
) {
    let stream = match open_stream(&shared) {
        Ok(stream) => stream,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    while !shared.stop.load(Ordering::Acquire) {
        if shared.position() >= shared.samples.len() {
            break;
        }
        on_progress(shared.progress(false));
        std::thread::sleep(PROGRESS_EVERY);
    }
    shared.stop.store(true, Ordering::Release);
    drop(stream);
    on_progress(shared.progress(true));
    debug!("Playback ended");
}

fn open_stream(shared: &Arc<Shared>) -> Result<handy_cpal::Stream> {
    let host = handy_cpal::default_host();
    let device = host
        .default_output_device()
        .context("no audio output device")?;
    let supported = device
        .default_output_config()
        .context("reading the output device's format")?;
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, shared)?,
        SampleFormat::I16 => build::<i16>(&device, config, shared)?,
        SampleFormat::U16 => build::<u16>(&device, config, shared)?,
        SampleFormat::I32 => build::<i32>(&device, config, shared)?,
        other => return Err(anyhow!("unsupported output sample format {other:?}")),
    };
    stream.play().context("starting the output stream")?;
    Ok(stream)
}

fn build<T: SizedSample + FromSample<f32>>(
    device: &handy_cpal::Device,
    config: StreamConfig,
    shared: &Arc<Shared>,
) -> Result<handy_cpal::Stream> {
    let channels = usize::from(config.channels).max(1);
    let step = f64::from(SAMPLE_RATE) / f64::from(config.sample_rate.max(1));
    let shared = Arc::clone(shared);
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            let samples = &shared.samples;
            let seek = shared.seek_to.swap(NO_SEEK, Ordering::AcqRel);
            let mut pos = if seek == NO_SEEK {
                f64::from_bits(shared.pos.load(Ordering::Acquire))
            } else {
                seek as f64
            };
            let playing =
                !shared.paused.load(Ordering::Acquire) && !shared.stop.load(Ordering::Acquire);
            for frame in data.chunks_mut(channels) {
                let i = pos as usize;
                let v = if playing && i < samples.len() {
                    // Linear interpolation between the two nearest samples.
                    let next = samples.get(i + 1).copied().unwrap_or(samples[i]);
                    let t = (pos - i as f64) as f32;
                    samples[i] + (next - samples[i]) * t
                } else {
                    0.0
                };
                for s in frame.iter_mut() {
                    *s = T::from_sample(v);
                }
                if playing && i < samples.len() {
                    pos += step;
                }
            }
            shared.pos.store(pos.to_bits(), Ordering::Release);
        },
        |e| warn!("Playback stream error: {e}"),
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_math() {
        assert_eq!(ms_to_sample(1000), 16_000);
        assert_eq!(sample_to_ms(8_000), 500);
        assert_eq!(sample_to_ms(ms_to_sample(1234)), 1234);
    }

    #[test]
    fn seek_clamps_to_the_audio() {
        let len = ms_to_sample(10_000);
        let at = ms_to_sample(2_000);
        assert_eq!(seek_position(at, -3_000, len), 0);
        assert_eq!(seek_position(at, 3_000, len), ms_to_sample(5_000));
        assert_eq!(seek_position(at, 30_000, len), len);
        assert_eq!(seek_position(len, -1_000, len), ms_to_sample(9_000));
        assert_eq!(seek_position(0, i64::MIN, len), 0);
    }
}
