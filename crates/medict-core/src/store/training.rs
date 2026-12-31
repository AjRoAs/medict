//! Examples for training a speech model on this computer (LoRA), straight
//! from the store: the audio is decrypted in memory and never written out.
//!
//! Only what the user corrected because the model misheard is worth
//! training on. Segments with other kinds of corrections are left out (their
//! text is not what was said), and segments the user left unchanged are added
//! up to the same number, so the model does not forget what it did right.

use super::export::{reviewed, sample_range, segments, Segment, MAX_EXAMPLE_SECS};
use super::review::{raw_range, reference_in};
use super::{CorrectionKind, DictationRecord, DictationStore, COLUMNS, SAMPLE_RATE};
use anyhow::Result;
use log::warn;
use std::ops::Range;
use uuid::Uuid;

/// Shorter segments have nothing to learn from.
const MIN_EXAMPLE_MS: i64 = 500;
/// One dictation in this many is held out: the trainer never sees it, and
/// the adapter is judged on it.
const HELD_OUT_ONE_IN: u128 = 5;
/// Audio limits of a run, so it ends in hours on a CPU.
const MAX_TRAIN_MS: i64 = 60 * 60_000;
const MAX_HELD_OUT_MS: i64 = 10 * 60_000;

/// One example, its audio still in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedExample {
    dictation: Uuid,
    ms: Range<i64>,
    /// What was said: the model's text with the recognition corrections.
    pub text: String,
    pub language: Option<String>,
    /// The user corrected something the model misheard in it.
    pub corrected: bool,
}

/// One example with its 16 kHz mono audio.
pub struct TrainingExample {
    pub audio: Vec<f32>,
    pub text: String,
    pub language: Option<String>,
}

/// The examples of one run. No dictation is on both sides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrainingPlan {
    pub train: Vec<PlannedExample>,
    pub held_out: Vec<PlannedExample>,
}

/// How much there is to train with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrainingCounts {
    /// Corrected examples to train on.
    pub train: usize,
    /// Corrected examples held out to judge the result.
    pub held_out: usize,
    /// All the audio to train on, unchanged examples included.
    pub train_ms: i64,
}

impl TrainingCounts {
    /// Fewer examples would teach nothing, or leave nothing to judge by.
    pub const MIN_TRAIN: usize = 20;
    pub const MIN_HELD_OUT: usize = 5;

    pub fn enough(&self) -> bool {
        self.train >= Self::MIN_TRAIN && self.held_out >= Self::MIN_HELD_OUT
    }
}

impl TrainingPlan {
    pub fn counts(&self) -> TrainingCounts {
        let corrected =
            |examples: &[PlannedExample]| examples.iter().filter(|e| e.corrected).count();
        TrainingCounts {
            train: corrected(&self.train),
            held_out: corrected(&self.held_out),
            train_ms: self.train.iter().map(|e| e.ms.end - e.ms.start).sum(),
        }
    }
}

fn is_held_out(dictation: Uuid) -> bool {
    dictation.as_u128().is_multiple_of(HELD_OUT_ONE_IN)
}

/// The example `seg` of a reviewed `rec` makes, if it is fit for training.
fn example(rec: &DictationRecord, seg: &Segment) -> Option<PlannedExample> {
    let length = seg.ms.end - seg.ms.start;
    if !(MIN_EXAMPLE_MS..=i64::from(MAX_EXAMPLE_SECS) * 1000).contains(&length) {
        return None;
    }
    let corrections = reviewed(rec)?;
    let mut corrected = false;
    for c in corrections {
        let raw = raw_range(rec, &c.inserted);
        let touches = raw.start <= seg.raw.end && seg.raw.start <= raw.end;
        let inside = seg.raw.start <= raw.start && raw.end <= seg.raw.end;
        match c.kind {
            _ if !touches => {}
            CorrectionKind::Recognition if inside => corrected = true,
            // Ends where the segment starts, or the other way round.
            CorrectionKind::Recognition if raw.end == seg.raw.start || raw.start == seg.raw.end => {
            }
            // The text of this segment is not what was said in it.
            _ => return None,
        }
    }
    let text = reference_in(rec, corrections, seg.raw.clone());
    let text = text.trim();
    (!text.is_empty()).then(|| PlannedExample {
        dictation: rec.id,
        ms: seg.ms.clone(),
        text: text.to_string(),
        language: rec.language.clone(),
        corrected,
    })
}

/// The corrected examples, each with an unchanged one while there are any, up
/// to `max_ms` of audio. Both come newest first.
fn balance(examples: Vec<PlannedExample>, max_ms: i64) -> Vec<PlannedExample> {
    let (corrected, unchanged): (Vec<_>, Vec<_>) = examples.into_iter().partition(|e| e.corrected);
    let mut unchanged = unchanged.into_iter();
    let mut left = max_ms;
    corrected
        .into_iter()
        .flat_map(|e| [Some(e), unchanged.next()])
        .flatten()
        .take_while(|e| {
            left -= e.ms.end - e.ms.start;
            left >= 0
        })
        .collect()
}

/// The run `records` (with their audio length in ms, newest first) allow.
fn plan(records: impl IntoIterator<Item = (DictationRecord, i64)>) -> TrainingPlan {
    let (mut train, mut held_out) = (Vec::new(), Vec::new());
    for (rec, total_ms) in records {
        let side = if is_held_out(rec.id) {
            &mut held_out
        } else {
            &mut train
        };
        side.extend(
            segments(&rec, total_ms, Some(MAX_EXAMPLE_SECS))
                .iter()
                .filter_map(|seg| example(&rec, seg)),
        );
    }
    TrainingPlan {
        train: balance(train, MAX_TRAIN_MS),
        held_out: balance(held_out, MAX_HELD_OUT_MS),
    }
}

impl DictationStore {
    /// What a training run of `model_id` for `profile_id` would use: that
    /// person's reviewed dictations the model transcribed. Reads the index: call it off the UI thread.
    pub fn training_plan(&self, model_id: &str, profile_id: &str) -> Result<TrainingPlan> {
        let records = self.query(
            &format!(
                "SELECT {COLUMNS} FROM dictations WHERE model_id = ?1 AND profile_id = ?2 \
                 ORDER BY started_at DESC"
            ),
            [model_id, profile_id],
        )?;
        Ok(plan(records.into_iter().filter_map(|rec| {
            reviewed(&rec)?;
            let bytes = std::fs::metadata(self.dir.join(&rec.audio.path))
                .ok()?
                .len();
            // 2 bytes per sample. The WAV header and the encryption add a few
            // ms; reading clamps to the real length.
            let ms = bytes / (u64::from(SAMPLE_RATE) / 1000 * 2);
            Some((rec, i64::try_from(ms).ok()?))
        })))
    }

    /// `example` with its audio; `None` (logged) if that can't be read, e.g.
    /// deleted meanwhile.
    pub fn training_example(&self, example: &PlannedExample) -> Option<TrainingExample> {
        let samples = self
            .audio(example.dictation)
            .inspect_err(|e| warn!("Training: skipping dictation {}: {e:#}", example.dictation))
            .ok()?;
        let samples = &samples[sample_range(&example.ms, samples.len())];
        (!samples.is_empty()).then(|| TrainingExample {
            audio: samples.to_vec(),
            text: example.text.clone(),
            language: example.language.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AudioRef, RecordStatus, WordTiming};
    use chrono::Utc;

    /// A dictation of words 1 s apart, reviewed to `final_text`.
    fn rec(id: u128, raw: &str, final_text: &str) -> DictationRecord {
        let mut rec = DictationRecord {
            id: Uuid::from_u128(id),
            started_at: Utc::now(),
            ended_at: Utc::now(),
            profile_id: "general".into(),
            model_id: "m".into(),
            language: Some("es".into()),
            audio: AudioRef::default(),
            inserted_text: raw.into(),
            raw_to_inserted: crate::text::trace(raw, raw),
            words: raw
                .split(' ')
                .zip(0..)
                .map(|(w, i)| WordTiming {
                    text: w.into(),
                    t0_ms: i * 1000,
                    t1_ms: i * 1000 + 800,
                    p: None,
                })
                .collect(),
            raw_text: raw.into(),
            target: None,
            insertion: None,
            status: RecordStatus::Fresh,
            for_training: false,
        };
        rec.status = crate::store::review::reviewed(&rec, final_text);
        rec
    }

    fn texts(examples: &[PlannedExample]) -> Vec<&str> {
        examples.iter().map(|e| e.text.as_str()).collect()
    }

    #[test]
    fn only_what_the_model_misheard_is_trained() {
        let fresh = DictationRecord {
            status: RecordStatus::Fresh,
            ..rec(6, "lóbulo ecogénico", "lóbulo ecogénico")
        };
        let p = plan([
            (rec(1, "nódulo ecogénico", "nódulo hipoecogénico"), 2000),
            // Rewritten: the audio does not say this.
            (
                rec(
                    2,
                    "sin hallazgos",
                    "se recomienda control ecográfico en seis meses",
                ),
                2000,
            ),
            (rec(3, "tiroides normal", "tiroides normal"), 2000),
            // No more unchanged examples than corrected ones.
            (rec(4, "bazo normal", "bazo normal"), 2000),
            (fresh, 2000),
        ]);
        assert_eq!(texts(&p.train), ["nódulo hipoecogénico", "tiroides normal"]);
        assert!(p.train[0].corrected && !p.train[1].corrected);
        assert!(p.held_out.is_empty());
    }

    #[test]
    fn examples_last_at_most_30_s() {
        let words: Vec<String> = (0..70).map(|i| format!("palabra{i}")).collect();
        let raw = words.join(" ");
        let p = plan([(
            rec(1, &raw, &raw.replace("palabra40 ", "palabro40 ")),
            70_000,
        )]);
        assert!(p.train.iter().all(|e| e.ms.end - e.ms.start <= 30_000));
        assert_eq!(p.train.iter().filter(|e| e.corrected).count(), 1);
        assert!(p.train[0].text.contains("palabro40"));

        // Too long and without word times to cut it at: not usable.
        let mut whole = rec(1, "nódulo ecogénico", "nódulo hipoecogénico");
        whole.words.clear();
        assert!(plan([(whole, 31_000)]).train.is_empty());
    }

    #[test]
    fn a_dictation_is_either_trained_or_held_out() {
        let p = plan((0..100).map(|i| (rec(i, "nódulo ecogénico", "nódulo hipoecogénico"), 2000)));
        assert_eq!((p.train.len(), p.held_out.len()), (80, 20));
        assert!(p
            .train
            .iter()
            .all(|t| p.held_out.iter().all(|h| h.dictation != t.dictation)));
        assert!(p.counts().enough());
        assert_eq!(p.counts().train_ms, 160_000);
    }

    #[test]
    fn a_run_is_limited_to_an_hour_of_the_newest_audio() {
        let p =
            plan((1..1000).map(|i| (rec(i, "nódulo ecogénico", "nódulo hipoecogénico"), 20_000)));
        assert_eq!(p.counts().train_ms, MAX_TRAIN_MS);
        assert_eq!(p.train[0].dictation, Uuid::from_u128(1));
    }
}
