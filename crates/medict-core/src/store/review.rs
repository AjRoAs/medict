//! The user's corrections of a dictation (spec §6.3): word-level diff of the
//! inserted text against the final text, each difference classified, and
//! the training reference rebuilt in the raw model text's space.

use super::{DictationRecord, RecordStatus};
use crate::target::locate::{words, Word};
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// A word the model gave below this probability counts as doubtful.
pub const LOW_CONFIDENCE: f32 = 0.5;
/// Character similarity (normalized Levenshtein) of a recognition fix.
pub const MIN_SIMILARITY: f64 = 0.5;
/// A recognition fix replaces at most this many words with as many.
const MAX_RECOGNITION_WORDS: usize = 3;

/// What kind of correction a difference is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CorrectionKind {
    /// The model misheard: worth training on.
    Recognition,
    /// In text the pipeline transformed (numbers, replacements): fixes rules.
    Pipeline,
    /// Rewording, long insertions or deletions: not for training.
    Editorial,
}

/// One difference between the inserted text and the user's final text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Correction {
    pub from: String,
    pub to: String,
    pub kind: CorrectionKind,
    /// Byte range of `from` in the inserted text (empty for an insertion).
    pub inserted: Range<usize>,
    /// Audio time of `from` (0 when the model gave no times).
    pub t0_ms: i64,
    pub t1_ms: i64,
}

/// The `Reviewed` status for `rec` with the user's `final_text`.
pub fn reviewed(rec: &DictationRecord, final_text: &str) -> RecordStatus {
    let corrections = classify(rec, final_text);
    let reference = reference(rec, &corrections);
    RecordStatus::Reviewed {
        final_text: final_text.to_string(),
        corrections,
        reference: Some(reference),
    }
}

/// Every difference between `rec.inserted_text` and `final_text`, classified.
pub fn classify(rec: &DictationRecord, final_text: &str) -> Vec<Correction> {
    let ins = &rec.inserted_text;
    let a = words(ins);
    let b = words(final_text);
    // Inserted ranges the pipeline changed beyond case and punctuation.
    let transformed: Vec<Range<usize>> = rec
        .raw_to_inserted
        .iter()
        .filter(|m| {
            let key = |s: Option<&str>| {
                words(s.unwrap_or_default())
                    .into_iter()
                    .map(|w| w.key)
                    .collect::<Vec<_>>()
            };
            key(rec.raw_text.get(m.raw.clone())) != key(ins.get(m.inserted.clone()))
        })
        .map(|m| m.inserted.clone())
        .collect();
    blocks(&a, &b)
        .into_iter()
        .map(|(ar, br)| {
            let span = span_of(&a, &ar, ins.len());
            let to = if br.is_empty() {
                String::new()
            } else {
                final_text[b[br.start].range.start..b[br.end - 1].range.end].to_string()
            };
            let from = ins[span.clone()].to_string();
            let in_pipeline = transformed.iter().any(|t| {
                // A pure insertion counts when strictly inside the span.
                let end = if span.is_empty() {
                    span.start + 1
                } else {
                    span.end
                };
                !t.is_empty() && t.start < end && span.start < t.end
            });
            let few = |r: &Range<usize>| (1..=MAX_RECOGNITION_WORDS).contains(&r.len());
            let kind = if in_pipeline {
                CorrectionKind::Pipeline
            } else if few(&ar)
                && few(&br)
                && (strsim::normalized_levenshtein(&from.to_lowercase(), &to.to_lowercase())
                    >= MIN_SIMILARITY
                    || doubtful(rec, &span))
            {
                CorrectionKind::Recognition
            } else {
                CorrectionKind::Editorial
            };
            let (t0_ms, t1_ms) = times(rec, &span);
            Correction {
                from,
                to,
                kind,
                inserted: span,
                t0_ms,
                t1_ms,
            }
        })
        .collect()
}

/// `rec.raw_text` with only its recognition corrections applied (through
/// the raw -> inserted trace): the training reference, free of the
/// pipeline's formatting.
pub fn reference(rec: &DictationRecord, corrections: &[Correction]) -> String {
    reference_in(rec, corrections, 0..rec.raw_text.len())
}

/// [`reference`] restricted to `raw` (a byte range of the raw text): the
/// corrections wholly inside it are applied.
pub fn reference_in(
    rec: &DictationRecord,
    corrections: &[Correction],
    raw: Range<usize>,
) -> String {
    let mut edits: Vec<(Range<usize>, &str)> = corrections
        .iter()
        .filter(|c| c.kind == CorrectionKind::Recognition)
        .map(|c| (raw_range(rec, &c.inserted), c.to.as_str()))
        .filter(|(r, _)| raw.start <= r.start && r.end <= raw.end)
        .collect();
    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    let mut out = rec
        .raw_text
        .get(raw.clone())
        .unwrap_or_default()
        .to_string();
    let mut limit = raw.end;
    for (r, to) in edits {
        let (s, e) = (r.start - raw.start, r.end - raw.start);
        // Overlapping edits (a wide span) keep the later one only.
        if r.end > limit || !out.is_char_boundary(s) || !out.is_char_boundary(e) {
            continue;
        }
        out.replace_range(s..e, to);
        limit = r.start;
    }
    out
}

/// The raw text range an inserted range came from.
pub fn raw_range(rec: &DictationRecord, inserted: &Range<usize>) -> Range<usize> {
    let start = rec.raw_offset(inserted.start);
    let end = if inserted.is_empty() {
        start
    } else {
        rec.raw_offset(inserted.end)
    };
    start..end.max(start)
}

/// Inserted byte range of the words `r` (an empty range where they'd go).
fn span_of(a: &[Word], r: &Range<usize>, len: usize) -> Range<usize> {
    if r.is_empty() {
        let at = a.get(r.start).map_or(len, |w| w.range.start);
        at..at
    } else {
        a[r.start].range.start..a[r.end - 1].range.end
    }
}

/// Word index ranges (inserted, final) of each run of differences, from a
/// word-level Levenshtein alignment.
fn blocks(a: &[Word], b: &[Word]) -> Vec<(Range<usize>, Range<usize>)> {
    let (n, m) = (a.len(), b.len());
    let w = m + 1;
    let mut d = vec![0u32; (n + 1) * w];
    for i in 0..=n {
        for j in 0..=m {
            d[i * w + j] = match (i, j) {
                (0, _) => j as u32,
                (_, 0) => i as u32,
                _ => {
                    let sub = u32::from(a[i - 1].key != b[j - 1].key);
                    (d[(i - 1) * w + j - 1] + sub)
                        .min(d[(i - 1) * w + j] + 1)
                        .min(d[i * w + j - 1] + 1)
                }
            };
        }
    }
    // Walk back, marking each step as equal or not.
    let mut steps = Vec::new(); // (i_before, j_before, equal)
    let (mut i, mut j) = (n, m);
    while i > 0 || j > 0 {
        let here = d[i * w + j];
        if i > 0 && j > 0 {
            let sub = u32::from(a[i - 1].key != b[j - 1].key);
            if here == d[(i - 1) * w + j - 1] + sub {
                steps.push((i - 1, j - 1, sub == 0));
                i -= 1;
                j -= 1;
                continue;
            }
        }
        if i > 0 && here == d[(i - 1) * w + j] + 1 {
            steps.push((i - 1, j, false));
            i -= 1;
        } else {
            steps.push((i, j - 1, false));
            j -= 1;
        }
    }
    steps.reverse();
    let mut out: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    for (si, sj, equal) in steps {
        if equal {
            if let Some((oi, oj)) = open.take() {
                out.push((oi..si, oj..sj));
            }
        } else if open.is_none() {
            open = Some((si, sj));
        }
    }
    if let Some((oi, oj)) = open {
        out.push((oi..n, oj..m));
    }
    out
}

/// Whether any model word behind `span` had a low probability.
fn doubtful(rec: &DictationRecord, span: &Range<usize>) -> bool {
    let raw = raw_range(rec, span);
    rec.words.iter().zip(rec.raw_word_starts()).any(|(w, s)| {
        s.is_some_and(|s| raw.start <= s && s < raw.end.max(raw.start + 1))
            && w.p.is_some_and(|p| p < LOW_CONFIDENCE)
    })
}

/// Audio time of an inserted range: start of its first word, end of its last.
fn times(rec: &DictationRecord, span: &Range<usize>) -> (i64, i64) {
    if rec.words.is_empty() {
        return (0, 0);
    }
    let t0 = i64::try_from(rec.time_at(span.start)).unwrap_or(0);
    let raw_end = raw_range(rec, span).end;
    let t1 = rec
        .words
        .iter()
        .zip(rec.raw_word_starts())
        .filter(|(_, s)| s.is_some_and(|s| s < raw_end))
        .map(|(w, _)| w.t1_ms)
        .next_back()
        .unwrap_or(t0);
    (t0, t1.max(t0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AudioRef, WordTiming};
    use chrono::Utc;
    use uuid::Uuid;

    fn rec(raw: &str, inserted: &str, probs: &[f32]) -> DictationRecord {
        let words = raw
            .split_whitespace()
            .enumerate()
            .map(|(i, t)| WordTiming {
                text: format!(" {t}"),
                t0_ms: i as i64 * 500,
                t1_ms: i as i64 * 500 + 400,
                p: probs.get(i).copied(),
            })
            .collect();
        DictationRecord {
            id: Uuid::new_v4(),
            started_at: Utc::now(),
            ended_at: Utc::now(),
            profile_id: "general".into(),
            model_id: "m".into(),
            language: Some("es".into()),
            audio: AudioRef::default(),
            raw_text: raw.into(),
            inserted_text: inserted.into(),
            words,
            raw_to_inserted: crate::text::trace(raw, inserted),
            target: None,
            insertion: None,
            status: RecordStatus::Fresh,
            for_training: false,
        }
    }

    #[test]
    fn recognition_fix_goes_back_to_raw_space() {
        let r = rec(
            "hígado de ecogenicidad conservada",
            "Hígado de ecogenicidad conservada.",
            &[],
        );
        let c = classify(&r, "Hígado de hipoecogenicidad conservada.");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].kind, CorrectionKind::Recognition);
        assert_eq!(
            (c[0].from.as_str(), c[0].to.as_str()),
            ("ecogenicidad", "hipoecogenicidad")
        );
        assert_eq!((c[0].t0_ms, c[0].t1_ms), (1000, 1400));
        assert_eq!(reference(&r, &c), "hígado de hipoecogenicidad conservada");
    }

    #[test]
    fn pipeline_fix_is_not_applied_to_the_reference() {
        let r = rec("tome cinco miligramos al día", "Tome 5 mg al día", &[]);
        let c = classify(&r, "Tome 50 mg al día");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].kind, CorrectionKind::Pipeline);
        assert_eq!(reference(&r, &c), "tome cinco miligramos al día");
    }

    #[test]
    fn long_rewrites_are_editorial_and_doubtful_words_recognition() {
        let r = rec(
            "sin lesiones en el bazo",
            "sin lesiones en el bazo",
            &[0.9, 0.9, 0.9, 0.9, 0.2],
        );
        let c = classify(
            &r,
            "sin lesiones focales ni colecciones visibles en el páncreas",
        );
        let kinds: Vec<_> = c.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            vec![CorrectionKind::Editorial, CorrectionKind::Recognition]
        );
        assert_eq!(c[1].from, "bazo");
        assert!(classify(&r, "Sin lesiones, en el bazo.").is_empty());
    }
}
