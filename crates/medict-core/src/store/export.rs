//! Training data export (spec §6.4): a NeMo-style `manifest.jsonl`, the
//! audio as plain 16 kHz PCM16 WAVs and a README, in a folder the user picks.
//! The files are not encrypted.

use super::review::{reference_in, Correction, CorrectionKind};
use super::{wav_bytes, DictationRecord, DictationStore, RecordStatus, COLUMNS, SAMPLE_RATE};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use log::{info, warn};
use serde::Serialize;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Where exports go by default: the user's Documents folder (or home).
pub fn default_export_parent() -> PathBuf {
    directories::UserDirs::new()
        .map(|u| {
            u.document_dir()
                .map_or_else(|| u.home_dir().to_path_buf(), Path::to_path_buf)
        })
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The usual training limit per example.
pub const MAX_EXAMPLE_SECS: u32 = 30;

/// Which dictations [`DictationStore::export`] writes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportFilter {
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    /// Only this profile's dictations.
    pub profile: Option<String>,
    /// Only dictations with at least one recognition correction.
    pub only_recognition: bool,
    /// Also dictations nobody reviewed (their model text as the reference).
    pub include_unreviewed: bool,
    /// Cut longer audio at word times into examples of at most this long.
    pub split_max_secs: Option<u32>,
}

impl ExportFilter {
    /// Only dictations from the last `days` days.
    pub fn last_days(mut self, days: u32) -> Self {
        self.since = Some(Utc::now() - chrono::TimeDelta::days(i64::from(days)));
        self
    }
}

/// What an export wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportSummary {
    pub dir: PathBuf,
    pub dictations: usize,
    pub examples: usize,
    /// Total audio exported.
    pub seconds: f64,
}

/// One manifest line.
#[derive(Debug, Serialize)]
struct Line<'a> {
    audio_filepath: String,
    duration: f64,
    text: String,
    pred_text: String,
    lang: Option<&'a str>,
    model: &'a str,
    profile: &'a str,
    corrections: Vec<LineCorrection<'a>>,
}

#[derive(Debug, Serialize)]
struct LineCorrection<'a> {
    from: &'a str,
    to: &'a str,
    t0_ms: i64,
    t1_ms: i64,
    kind: CorrectionKind,
}

/// One example cut from a dictation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Segment {
    /// Milliseconds into the dictation's audio.
    pub ms: Range<i64>,
    /// Byte range of the raw text.
    pub raw: Range<usize>,
}

/// The examples of `rec` (`total_ms` of audio): the whole dictation, or with
/// `max_secs`, pieces cut between words so each lasts at most that long (a
/// single longer word stays whole).
pub(crate) fn segments(
    rec: &DictationRecord,
    total_ms: i64,
    max_secs: Option<u32>,
) -> Vec<Segment> {
    let whole = vec![Segment {
        ms: 0..total_ms,
        raw: 0..rec.raw_text.len(),
    }];
    let Some(max_ms) = max_secs.map(|s| i64::from(s) * 1000) else {
        return whole;
    };
    if total_ms <= max_ms || rec.words.is_empty() {
        return whole;
    }
    let starts = rec.raw_word_starts();
    let mut out = Vec::new();
    let (mut ms0, mut raw0, mut words_in) = (0i64, 0usize, 0usize);
    for (w, s) in rec.words.iter().zip(&starts) {
        if words_in > 0 && w.t1_ms - ms0 > max_ms {
            if let Some(s) = *s {
                // In the silence before the word, never past the limit.
                let cut = w.t0_ms.min(ms0 + max_ms).max(ms0);
                out.push(Segment {
                    ms: ms0..cut,
                    raw: raw0..s,
                });
                (ms0, raw0, words_in) = (cut, s, 0);
            }
        }
        words_in += 1;
    }
    out.push(Segment {
        ms: ms0..total_ms,
        raw: raw0..rec.raw_text.len(),
    });
    out
}

/// The corrections to train with and whether `rec` was reviewed (its
/// final text known).
pub(super) fn reviewed(rec: &DictationRecord) -> Option<&[Correction]> {
    match &rec.status {
        RecordStatus::Reviewed {
            corrections,
            reference: Some(_),
            ..
        } => Some(corrections),
        _ => None,
    }
}

/// The samples of a recording of `len` samples that `ms` covers.
pub(super) fn sample_range(ms: &Range<i64>, len: usize) -> Range<usize> {
    let at = |ms: i64| ms.max(0) as usize * (SAMPLE_RATE as usize / 1000);
    let from = at(ms.start).min(len);
    from..at(ms.end).clamp(from, len)
}

fn selected(rec: &DictationRecord, f: &ExportFilter) -> bool {
    if f.since.is_some_and(|t| rec.started_at < t)
        || f.until.is_some_and(|t| rec.started_at > t)
        || f.profile.as_ref().is_some_and(|p| *p != rec.profile_id)
        || rec.status == RecordStatus::Discarded
    {
        return false;
    }
    match reviewed(rec) {
        Some(c) => !f.only_recognition || c.iter().any(|c| c.kind == CorrectionKind::Recognition),
        None => f.include_unreviewed && !f.only_recognition,
    }
}

/// The manifest line of one example (no trailing newline).
fn manifest_line(
    rec: &DictationRecord,
    seg: &Segment,
    file: &str,
    samples: usize,
) -> Result<String> {
    let corrections = reviewed(rec).unwrap_or_default();
    let raw = rec.raw_text.get(seg.raw.clone()).unwrap_or_default();
    let line = Line {
        audio_filepath: file.to_string(),
        duration: (samples as f64 / f64::from(SAMPLE_RATE) * 1000.0).round() / 1000.0,
        text: reference_in(rec, corrections, seg.raw.clone())
            .trim()
            .to_string(),
        pred_text: raw.trim().to_string(),
        lang: rec.language.as_deref(),
        model: &rec.model_id,
        profile: &rec.profile_id,
        corrections: corrections
            .iter()
            .filter(|c| {
                let r = super::review::raw_range(rec, &c.inserted);
                seg.raw.start <= r.start && r.end <= seg.raw.end
            })
            .map(|c| LineCorrection {
                from: &c.from,
                to: &c.to,
                t0_ms: c.t0_ms - seg.ms.start,
                t1_ms: c.t1_ms - seg.ms.start,
                kind: c.kind,
            })
            .collect(),
    };
    Ok(serde_json::to_string(&line)?)
}

fn readme(f: &ExportFilter, s: &ExportSummary) -> String {
    let date = |d: Option<DateTime<Utc>>| d.map_or("-".to_string(), |d| d.to_rfc3339());
    format!(
        "# medict training data export\n\n\
         Exported {now}.\n\n\
         **Warning:** these files are NOT encrypted and may contain patient data \
         (voices, names, findings). Keep them on protected storage and delete them \
         when no longer needed.\n\n\
         ## Contents\n\n\
         - `manifest.jsonl`: one example per line in NeMo manifest format \
         (`audio_filepath`, `duration`, `text`), plus `pred_text` (the model's \
         output), `lang`, `model`, `profile` and `corrections` (`from`, `to`, \
         `t0_ms`, `t1_ms`, `kind`: recognition, pipeline or editorial).\n\
         - `audio/`: 16 kHz mono PCM16 WAV files.\n\n\
         `text` is the reference: the model's text with only the user's \
         recognition corrections applied (no formatting by the text pipeline).\n\n\
         {dictations} dictations, {examples} examples, {secs:.1} s of audio.\n\n\
         ## Filters\n\n\
         - From: {since}\n- Until: {until}\n- Profile: {profile}\n\
         - Only with recognition corrections: {only}\n\
         - Including unreviewed dictations: {unrev}\n\
         - Split at: {split}\n",
        now = Utc::now().to_rfc3339(),
        dictations = s.dictations,
        examples = s.examples,
        secs = s.seconds,
        since = date(f.since),
        until = date(f.until),
        profile = f.profile.as_deref().unwrap_or("all"),
        only = f.only_recognition,
        unrev = f.include_unreviewed,
        split = f
            .split_max_secs
            .map_or("no split".to_string(), |s| format!("{s} s")),
    )
}

impl DictationStore {
    /// Writes the dictations `filter` selects to a new folder
    /// `export-YYYY-MM-DD` (`-2`, `-3`... if taken) inside `parent`:
    /// `manifest.jsonl`, `audio/*.wav` (decrypted) and `README.md`. A
    /// dictation whose audio can't be read is skipped (logged). Blocks: call
    /// it off the UI thread.
    pub fn export(&self, parent: &Path, filter: &ExportFilter) -> Result<ExportSummary> {
        let base = format!("export-{}", chrono::Local::now().format("%Y-%m-%d"));
        let dir = (1..)
            .map(|n| match n {
                1 => parent.join(&base),
                n => parent.join(format!("{base}-{n}")),
            })
            .find(|d| !d.exists())
            .context("no free export folder name")?;
        let dir = dir.as_path();
        let audio_dir = dir.join("audio");
        std::fs::create_dir_all(&audio_dir)
            .with_context(|| format!("creating {}", audio_dir.display()))?;
        let records = self.query(
            &format!("SELECT {COLUMNS} FROM dictations ORDER BY started_at"),
            [],
        )?;
        let mut summary = ExportSummary {
            dir: dir.to_path_buf(),
            dictations: 0,
            examples: 0,
            seconds: 0.0,
        };
        let mut manifest = String::new();
        for rec in records.iter().filter(|r| selected(r, filter)) {
            let samples = match self.audio(rec.id) {
                Ok(s) => s,
                Err(e) => {
                    warn!("Export: skipping dictation {}: {e:#}", rec.id);
                    continue;
                }
            };
            let total_ms = (samples.len() / (SAMPLE_RATE as usize / 1000)) as i64;
            let segs = segments(rec, total_ms, filter.split_max_secs);
            let several = segs.len() > 1;
            let mut wrote = false;
            for (k, seg) in segs.iter().enumerate() {
                let samples = &samples[sample_range(&seg.ms, samples.len())];
                if samples.is_empty() {
                    continue;
                }
                let name = if several {
                    format!("audio/{}_{k:03}.wav", rec.id)
                } else {
                    format!("audio/{}.wav", rec.id)
                };
                let line = manifest_line(rec, seg, &name, samples.len())?;
                std::fs::write(dir.join(&name), wav_bytes(samples)?)
                    .with_context(|| format!("writing {name}"))?;
                manifest.push_str(&line);
                manifest.push('\n');
                summary.examples += 1;
                summary.seconds += samples.len() as f64 / f64::from(SAMPLE_RATE);
                wrote = true;
            }
            summary.dictations += usize::from(wrote);
        }
        std::fs::write(dir.join("manifest.jsonl"), manifest).context("writing manifest.jsonl")?;
        std::fs::write(dir.join("README.md"), readme(filter, &summary))
            .context("writing README.md")?;
        info!(
            "Exported {} dictations ({} examples, {:.0} s) to {} with {filter:?}",
            summary.dictations,
            summary.examples,
            summary.seconds,
            dir.display()
        );
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AudioRef, WordTiming};
    use uuid::Uuid;

    fn rec(words: &[(&str, i64)]) -> DictationRecord {
        let raw = words.iter().map(|w| w.0).collect::<Vec<_>>().join(" ");
        DictationRecord {
            id: Uuid::new_v4(),
            started_at: Utc::now(),
            ended_at: Utc::now(),
            profile_id: "general".into(),
            model_id: "m".into(),
            language: Some("es".into()),
            audio: AudioRef::default(),
            inserted_text: raw.clone(),
            raw_to_inserted: crate::text::trace(&raw, &raw),
            raw_text: raw,
            words: words
                .iter()
                .map(|(t, t0)| WordTiming {
                    text: format!(" {t}"),
                    t0_ms: *t0,
                    t1_ms: t0 + 500,
                    p: None,
                })
                .collect(),
            target: None,
            insertion: None,
            status: RecordStatus::Fresh,
            for_training: false,
        }
    }

    #[test]
    fn splits_between_words_at_most_30_s() {
        let r = rec(&[
            ("uno", 0),
            ("dos", 20_000),
            ("tres", 29_000),
            ("cuatro", 45_000),
            ("cinco", 70_000),
        ]);
        let segs = segments(&r, 72_000, Some(MAX_EXAMPLE_SECS));
        assert!(
            segs.iter().all(|s| s.ms.end - s.ms.start <= 30_000),
            "{segs:?}"
        );
        assert_eq!(segs.first().map(|s| s.ms.start), Some(0));
        assert_eq!(segs.last().map(|s| s.ms.end), Some(72_000));
        let texts: Vec<&str> = segs
            .iter()
            .map(|s| r.raw_text[s.raw.clone()].trim())
            .collect();
        assert_eq!(texts, vec!["uno dos tres", "cuatro", "cinco"]);
        assert_eq!(segments(&r, 72_000, None).len(), 1);
    }

    #[test]
    fn manifest_line_has_the_nemo_fields() {
        let mut r = rec(&[("ecogénico", 0), ("homogéneo", 600)]);
        r.status = super::super::review::reviewed(&r, "hipoecogénico homogéneo");
        let seg = Segment {
            ms: 0..1200,
            raw: 0..r.raw_text.len(),
        };
        let line = manifest_line(&r, &seg, "audio/x.wav", 19_200).expect("line");
        let v: serde_json::Value = serde_json::from_str(&line).expect("json");
        assert_eq!(v["audio_filepath"], "audio/x.wav");
        assert_eq!(v["duration"], 1.2);
        assert_eq!(v["text"], "hipoecogénico homogéneo");
        assert_eq!(v["pred_text"], "ecogénico homogéneo");
        assert_eq!(v["lang"], "es");
        assert_eq!(v["corrections"][0]["from"], "ecogénico");
        assert_eq!(v["corrections"][0]["to"], "hipoecogénico");
        assert_eq!(v["corrections"][0]["kind"], "recognition");
        assert_eq!(v["corrections"][0]["t1_ms"], 500);
    }
}
