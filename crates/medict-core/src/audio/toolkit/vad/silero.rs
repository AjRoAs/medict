use anyhow::Result;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use transcribe_models::backend::Cpu;
use transcribe_models::gguf::GgufFile;
use transcribe_models::silero_vad::SileroVad as Silero;

use super::{check_whole_frames, SpeechScorer, VadFrame, VoiceActivityDetector};

/// Silero VAD on transcribe-rs's CPU backend, in Medict's own process.
pub struct SileroVad {
    // The trait requires Sync; the model is only Send. Only ever reached
    // through `get_mut`, so it is never locked and never poisoned.
    session: Mutex<Silero<Cpu>>,
    frame_samples: usize,
    threshold: f32,
}

impl SileroVad {
    pub fn new<P: AsRef<Path>>(model_path: P, threshold: f32) -> Result<Self> {
        if !(0.0..=1.0).contains(&threshold) {
            anyhow::bail!("threshold must be between 0.0 and 1.0");
        }
        let gguf = GgufFile::open(model_path.as_ref())
            .map_err(|e| anyhow::anyhow!("Failed to load VAD model: {e}"))?;
        let session = Silero::<Cpu>::load(&gguf, &Default::default())
            .map_err(|e| anyhow::anyhow!("Model does not support VAD: {e}"))?;
        // `load` rejects anything but 16 kHz and a positive frame size.
        let frame_samples = session.frame_samples();
        Ok(Self {
            session: Mutex::new(session),
            frame_samples,
            threshold,
        })
    }

    fn session(&mut self) -> &mut Silero<Cpu> {
        self.session
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl VoiceActivityDetector for SileroVad {
    fn push_frame<'a>(&'a mut self, frame: &'a [f32]) -> Result<VadFrame<'a>> {
        if frame.len() != self.frame_samples {
            anyhow::bail!(
                "expected {} samples, got {}",
                self.frame_samples,
                frame.len()
            );
        }
        if self.score(frame)?[0] > self.threshold {
            Ok(VadFrame::Speech(frame))
        } else {
            Ok(VadFrame::Noise)
        }
    }

    fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    fn reset(&mut self) {
        // Clear the Silero LSTM state and frame context so a new session
        // doesn't inherit recurrent context from the previous recording.
        self.session().reset();
    }
}

impl SpeechScorer for SileroVad {
    fn score(&mut self, frames: &[f32]) -> Result<Vec<f32>> {
        check_whole_frames(frames, self.frame_samples)?;
        let expected = frames.len() / self.frame_samples;
        let probs = self
            .session()
            .score_frames(frames, expected)
            .map_err(|e| anyhow::anyhow!("Silero VAD error: {e}"))?;
        // Whole frames in must score exactly that many frames; anything else
        // means the stream is out of step with the caller's framing.
        if probs.len() != expected {
            anyhow::bail!(
                "Silero VAD returned {} probabilities for {expected} frames",
                probs.len()
            );
        }
        Ok(probs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs the bundled model (crates/medict-app/assets/models); run with `--ignored`.
    #[test]
    #[ignore]
    fn scores_the_same_in_pieces_and_frame_by_frame() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../medict-app/assets/models/silero-vad-v6.2-F32.gguf"
        );
        let mut vad = SileroVad::new(path, 0.3).unwrap();
        let frame = vad.frame_samples();
        let pcm: Vec<f32> = (0..frame * 600)
            .map(|i| (i as f32 * 0.013).sin() * (i as f32 * 0.0007).cos() * 0.2)
            .collect();
        let whole = vad.score(&pcm).unwrap();
        assert_eq!(whole.len(), 600);

        let mut pieces = SileroVad::new(path, 0.3).unwrap();
        let mut scored = pieces.score(&pcm[..frame * 250]).unwrap();
        scored.extend(pieces.score(&pcm[frame * 250..]).unwrap());
        assert_eq!(scored, whole);

        let mut by_frame = SileroVad::new(path, 0.3).unwrap();
        let fed: Vec<f32> = pcm
            .chunks(frame)
            .flat_map(|chunk| by_frame.score(chunk).unwrap())
            .collect();
        assert_eq!(fed, whole);

        assert!(vad.score(&pcm[..frame + 1]).is_err());
    }
}
