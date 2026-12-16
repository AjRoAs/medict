//! Long-form chunked decoding, shared by a live recording and a batch clip:
//! both cut the same audio at the same pauses and decode it the same way.

use std::time::{Duration, Instant};

use log::{debug, info, warn};
use transcribe_cpp_types::Transcript;

use super::{emit_stream_text, place_words, RunSetup, TranscriptionManager};
use crate::audio::toolkit::chunking::{join_transcripts, Chunker};
use crate::engine::{CancelMark, EngineError};
use crate::settings::Settings;

/// New audio needed before the interim text is decoded again.
const INTERIM_STEP: Duration = Duration::from_secs(1);
/// Most audio an interim run decodes: about what the preview can show, and it
/// bounds how long a stop waits behind a run already going.
const INTERIM_WINDOW: usize = 15 * 16_000;
/// A model slower than this on an interim run gets no more of them in this
/// recording: they would hold up the final text.
const INTERIM_MAX_RUN: Duration = Duration::from_secs(3);

/// Whether `new_samples` of audio since the last interim run, which took
/// `last_run`, call for another: at most a third of the time goes to them.
fn interim_due(new_samples: usize, last_run: Duration) -> bool {
    samples_duration(new_samples) >= INTERIM_STEP.max(last_run * 2)
}

fn samples_duration(samples: usize) -> Duration {
    Duration::from_secs_f64(samples as f64 / 16_000.0)
}

/// Interim text as `LiveText`'s `tentative`. `cut`: the audio started
/// mid-speech, so its first word is unreliable and goes.
fn interim_text(text: &str, cut: bool, after_committed: bool) -> String {
    let text = text.trim();
    let text = match text.split_once(char::is_whitespace) {
        Some((_, rest)) if cut => format!("…{}", rest.trim_start()),
        _ => text.to_string(),
    };
    if after_committed && !text.is_empty() {
        format!(" {text}")
    } else {
        text
    }
}

/// Cuts audio at pauses as it arrives and decodes each chunk once its cut is
/// certain, so a recording has only its last chunk left when it stops.
pub(super) struct ChunkedDecode<'a> {
    tm: &'a TranscriptionManager,
    /// Every chunk's run stops with one cancel.
    mark: CancelMark,
    /// How every chunk's run is set up. Known up front: the language comes
    /// from the active profile, not from the audio.
    setup: RunSetup,
    model_id: String,
    chunker: Chunker,
    transcripts: Vec<Transcript>,
    /// The first run that failed or was cancelled; nothing more is decoded
    /// after it.
    failure: Option<EngineError>,
    /// A live recording's decode: each decoded chunk is sent as `LiveText`.
    live: bool,
    /// The committed text last sent as `LiveText`.
    committed: String,
    /// Where the next chunk starts in the recording, in samples (chunks are
    /// contiguous), to put its word times on the recording's clock.
    offset: usize,
    /// `samples()` at the last interim run.
    interim_at: usize,
    /// How long the last interim run took; `None` once they are off.
    interim_run: Option<Duration>,
}

impl<'a> ChunkedDecode<'a> {
    pub(super) fn new(
        tm: &'a TranscriptionManager,
        mark: CancelMark,
        setup: RunSetup,
        settings: &Settings,
        model_id: &str,
    ) -> Self {
        Self {
            tm,
            mark,
            setup,
            model_id: model_id.to_string(),
            chunker: tm.chunker(settings),
            transcripts: Vec::new(),
            failure: None,
            live: false,
            committed: String::new(),
            offset: 0,
            interim_at: 0,
            interim_run: Some(Duration::ZERO),
        }
    }

    /// Sends the text decoded so far as `LiveText` after every chunk (a live
    /// recording's decode; a batch clip sends nothing).
    pub(super) fn with_live_text(mut self) -> Self {
        self.live = true;
        self
    }

    /// `LiveText` contract: `committed` is the join of every chunk decoded so
    /// far and is append-only within one recording; `tentative` is empty here
    /// ([`interim`](Self::interim) fills it). It is a preview: the authoritative text is the finalize/transcribe
    /// result, which for a chunked decode is this same join.
    fn emit_live_text(&mut self) {
        if !self.live {
            return;
        }
        let texts: Vec<&str> = self.transcripts.iter().map(|t| t.text.as_str()).collect();
        let committed = join_transcripts(&texts);
        if !committed.starts_with(self.committed.as_str()) {
            debug_assert!(
                false,
                "live committed text must only grow: {:?} -> {:?}",
                self.committed, committed
            );
            warn!("Live committed text did not extend the previous one");
        }
        emit_stream_text(&self.tm.host, &committed, "");
        self.committed = committed;
    }

    /// A whole clip's chunks, decoded in order, and the setup they ran with.
    pub(super) fn decode_clip(
        tm: &'a TranscriptionManager,
        mark: CancelMark,
        setup: RunSetup,
        settings: &Settings,
        audio: Vec<f32>,
        model_id: &str,
    ) -> Result<(Vec<Transcript>, RunSetup), EngineError> {
        let mut decode = Self::new(tm, mark, setup, settings, model_id);
        decode.push(audio);
        decode.finish()
    }

    /// Samples pushed so far.
    pub(super) fn samples(&self) -> usize {
        self.chunker.samples()
    }

    /// Chunks decoded so far.
    pub(super) fn decoded(&self) -> usize {
        self.transcripts.len()
    }

    /// Whether a failure already ended the decode; [`finish`](Self::finish)
    /// reports it.
    pub(super) fn failed(&self) -> bool {
        self.failure.is_some()
    }

    /// Adds audio, decoding each chunk it makes certain.
    pub(super) fn push(&mut self, pcm: Vec<f32>) {
        if self.failure.is_some() {
            return;
        }
        let chunks = self.chunker.push(pcm);
        self.decode(chunks);
    }

    /// Decodes the audio not yet in a chunk and sends it as `tentative`. Only
    /// a preview: that audio is decoded again, whole, once its chunk is cut.
    /// Call it when no audio is waiting.
    pub(super) fn interim(&mut self) {
        let Some(last_run) = self.interim_run else {
            return;
        };
        if self.failure.is_some() || !interim_due(self.samples() - self.interim_at, last_run) {
            return;
        }
        let pending = self.chunker.pending();
        let from = pending.len().saturating_sub(INTERIM_WINDOW);
        let pcm = pending[from..].to_vec();
        self.interim_at = self.samples();
        let started = Instant::now();
        match self
            .tm
            .run_batch(self.mark, pcm, &self.setup.run_options, &self.model_id)
        {
            Ok(transcript) => {
                let tentative =
                    interim_text(&transcript.text, from > 0, !self.committed.is_empty());
                emit_stream_text(&self.tm.host, &self.committed, &tentative);
                let took = started.elapsed();
                debug!("Interim text decoded in {:.2}s", took.as_secs_f64());
                self.interim_run = (took <= INTERIM_MAX_RUN).then_some(took);
                if self.interim_run.is_none() {
                    info!("The model is too slow for interim text; none in this recording");
                }
            }
            // Not a failure of the decode: the chunk's own run reports one.
            Err(e) => {
                info!("Interim text stopped: {}", e);
                self.interim_run = None;
            }
        }
    }

    /// Decodes what is left. Every chunk's transcript in order and the setup
    /// they ran with, or the run that failed or was cancelled.
    pub(super) fn finish(mut self) -> Result<(Vec<Transcript>, RunSetup), EngineError> {
        if self.failure.is_none() {
            let chunks = self.chunker.finish();
            self.decode(chunks);
        }
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if self.transcripts.len() > 1 {
            info!(
                "Decoded {:.1}s of audio in {} chunks",
                self.samples() as f64 / 16_000.0,
                self.transcripts.len()
            );
        }
        Ok((self.transcripts, self.setup))
    }

    fn decode(&mut self, chunks: Vec<Vec<f32>>) {
        for chunk in chunks {
            if self.failure.is_some() {
                return;
            }
            let audio_secs = chunk.len() as f64 / 16_000.0;
            let (start, len) = (self.offset, chunk.len());
            self.offset += len;
            let started = Instant::now();
            match self
                .tm
                .run_batch(self.mark, chunk, &self.setup.run_options, &self.model_id)
            {
                Ok(mut transcript) => {
                    place_words(&mut transcript, start, len);
                    self.transcripts.push(transcript);
                    self.emit_live_text();
                    // Real-time factor: audio seconds decoded per second of
                    // wall clock. Floored so a near-instant decode reports a
                    // large factor instead of infinity.
                    let elapsed_secs = started.elapsed().as_secs_f64().max(1e-6);
                    info!(
                        "Decoded long-form chunk {} ({:.1}s of audio) in {:.2}s ({:.0}x real time)",
                        self.transcripts.len(),
                        audio_secs,
                        elapsed_secs,
                        audio_secs / elapsed_secs
                    );
                }
                Err(e) => {
                    info!("Chunk decoding stopped: {}", e);
                    self.failure = Some(e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interim_runs_are_spaced_by_their_cost() {
        let secs = Duration::from_secs;
        assert!(!interim_due(15_999, Duration::ZERO));
        assert!(interim_due(16_000, Duration::ZERO));
        assert!(!interim_due(3 * 16_000, secs(2)));
        assert!(interim_due(4 * 16_000, secs(2)));
    }

    #[test]
    fn interim_text_drops_a_cut_first_word() {
        assert_eq!(interim_text(" uno dos ", false, false), "uno dos");
        assert_eq!(interim_text("no dos", true, true), " …dos");
        assert_eq!(interim_text("uno", true, false), "uno");
        assert_eq!(interim_text("  ", false, true), "");
    }
}
