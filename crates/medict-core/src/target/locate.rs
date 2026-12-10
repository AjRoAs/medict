//! Finds a dictation's inserted text inside a field whose text the user may
//! have edited since (spec §6.2). Pure: used by playback outside the notepad
//! (§7.2) and by the correction log (§6).
//!
//! Works on words (runs of non-whitespace compared case-insensitively
//! without surrounding punctuation), so line-break and spacing differences
//! between what was pasted and what the field reports don't matter.

use crate::store::Insertion;
use std::ops::Range;

/// Below this share of matching words a fuzzy match is rejected: the text
/// was rewritten too much to be the same dictation.
pub const MIN_SCORE: f32 = 0.6;

/// Words of context kept around an insertion ([`context`]).
pub const CONTEXT_WORDS: usize = 8;

/// shortcut: alignments bigger than this many cells are skipped (≈32 MB);
/// window the field around the hint if huge documents need it.
const MAX_CELLS: usize = 8_000_000;

/// Where the inserted text is in the field.
#[derive(Debug, Clone, PartialEq)]
pub struct Located {
    /// Byte range in the field's text.
    pub range: Range<usize>,
    /// Share of the inserted words found (1.0 for an exact match).
    pub score: f32,
    /// Aligned words: byte range in the field, byte range in the inserted text.
    pairs: Vec<(Range<usize>, Range<usize>)>,
}

impl Located {
    /// Whether the byte offset `at` in the field falls in (or at the edges
    /// of) the located text.
    pub fn contains(&self, at: usize) -> bool {
        self.range.start <= at && at <= self.range.end
    }

    /// The byte offset in the inserted text that `at` (a byte offset in the
    /// field) corresponds to: inside the aligned word at or before it.
    pub fn to_inserted(&self, at: usize) -> usize {
        match self.pairs.iter().rfind(|(f, _)| f.start <= at) {
            Some((f, i)) => i.start + (at - f.start).min(i.len()),
            None => self.pairs.first().map_or(0, |(_, i)| i.start),
        }
    }
}

/// One word: byte range in its text and its comparison key.
pub(crate) struct Word {
    pub(crate) range: Range<usize>,
    pub(crate) key: String,
}

/// The words of `text` (runs of non-whitespace), keyed lowercase without
/// surrounding punctuation.
pub(crate) fn words(text: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in text
        .char_indices()
        .chain(std::iter::once((text.len(), ' ')))
    {
        match (c.is_whitespace(), start) {
            (true, Some(s)) => {
                let raw = &text[s..i];
                let trimmed = raw.trim_matches(|c: char| !c.is_alphanumeric());
                let key = if trimmed.is_empty() { raw } else { trimmed };
                out.push(Word {
                    range: s..i,
                    key: key.to_lowercase(),
                });
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    out
}

/// Finds `inserted` in `field`. `hint` (the insertion's stored offset and
/// context) picks between several candidates. `None` when it isn't there
/// or matches less than [`MIN_SCORE`] of its words.
pub fn locate(field: &str, inserted: &str, hint: Option<&Insertion>) -> Option<Located> {
    let f = words(field);
    let p = words(inserted);
    let n = p.len();
    if n == 0 || f.is_empty() {
        return None;
    }
    let hint = hint.map(|h| (h.offset, words(&h.before), words(&h.after)));
    // Higher is better: context words that still match, then nearness.
    let rank = |s: usize, e: usize| -> (usize, i64) {
        let Some((offset, before, after)) = &hint else {
            return (0, 0);
        };
        let b = before
            .iter()
            .rev()
            .zip(f[..s].iter().rev())
            .take_while(|(a, b)| a.key == b.key)
            .count();
        let a = after
            .iter()
            .zip(&f[e..])
            .take_while(|(a, b)| a.key == b.key)
            .count();
        let at = f.get(s).map_or(field.len(), |w| w.range.start);
        (b + a, -(at.abs_diff(*offset) as i64))
    };

    // 1. Exact word sequence.
    let exact = (0..f.len().saturating_sub(n - 1))
        .filter(|&i| f[i..i + n].iter().zip(&p).all(|(a, b)| a.key == b.key))
        .max_by_key(|&i| rank(i, i + n));
    if let Some(i) = exact {
        let pairs = f[i..i + n]
            .iter()
            .zip(&p)
            .map(|(a, b)| (a.range.clone(), b.range.clone()))
            .collect();
        return Some(Located {
            range: f[i].range.start..f[i + n - 1].range.end,
            score: 1.0,
            pairs,
        });
    }

    // 2. Word-level edit distance, free to start and end anywhere in the field.
    let m = f.len();
    let w = n + 1;
    if (m + 1) * w > MAX_CELLS {
        return None;
    }
    let mut d = vec![0u32; (m + 1) * w];
    for (j, cell) in d[..w].iter_mut().enumerate() {
        *cell = j as u32;
    }
    for i in 1..=m {
        for j in 1..=n {
            let sub = u32::from(f[i - 1].key != p[j - 1].key);
            d[i * w + j] = (d[(i - 1) * w + j - 1] + sub)
                .min(d[(i - 1) * w + j] + 1)
                .min(d[i * w + j - 1] + 1);
        }
    }
    let best = (1..=m).map(|i| d[i * w + n]).min()?;
    let back = |end: usize| {
        let (mut i, mut j) = (end, n);
        let mut pairs = Vec::new();
        let mut matches = 0usize;
        while j > 0 {
            let here = d[i * w + j];
            if i > 0 {
                let sub = u32::from(f[i - 1].key != p[j - 1].key);
                if here == d[(i - 1) * w + j - 1] + sub {
                    matches += usize::from(sub == 0);
                    pairs.push((f[i - 1].range.clone(), p[j - 1].range.clone()));
                    i -= 1;
                    j -= 1;
                    continue;
                }
                if here == d[(i - 1) * w + j] + 1 {
                    i -= 1;
                    continue;
                }
            }
            j -= 1;
        }
        pairs.reverse();
        (i, pairs, matches)
    };
    let (start, end, pairs, matches) = (1..=m)
        .filter(|&i| d[i * w + n] == best)
        .take(16)
        .map(|end| {
            let (start, pairs, matches) = back(end);
            (start, end, pairs, matches)
        })
        .max_by_key(|(s, e, _, _)| rank(*s, *e))?;
    if start >= end {
        return None;
    }
    let score = matches as f32 / n.max(end - start) as f32;
    if score < MIN_SCORE || pairs.is_empty() {
        return None;
    }
    Some(Located {
        range: f[start].range.start..f[end - 1].range.end,
        score,
        pairs,
    })
}

/// Up to `n` words before and after `range` in `text`, each side joined
/// with single spaces: the context stored in [`Insertion`].
pub fn context(text: &str, range: &Range<usize>, n: usize) -> (String, String) {
    let all = words(text);
    let join = |ws: &[&Word]| {
        ws.iter()
            .map(|w| &text[w.range.clone()])
            .collect::<Vec<_>>()
            .join(" ")
    };
    let before: Vec<&Word> = all.iter().filter(|w| w.range.end <= range.start).collect();
    let after: Vec<&Word> = all
        .iter()
        .filter(|w| w.range.start >= range.end)
        .take(n)
        .collect();
    (
        join(&before[before.len().saturating_sub(n)..]),
        join(&after),
    )
}

/// Where `inserted` ended up in `field` read right after inserting it, with
/// the caret (after the insertion) as the hint. `None` when not found.
pub fn insertion(field: &str, inserted: &str, caret: Option<usize>) -> Option<Insertion> {
    let hint = caret.map(|c| Insertion {
        offset: c.saturating_sub(inserted.len()),
        ..Insertion::default()
    });
    let found = locate(field, inserted, hint.as_ref())?;
    let (before, after) = context(field, &found.range, CONTEXT_WORDS);
    Some(Insertion {
        offset: found.range.start,
        before,
        after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DICTATED: &str =
        "hígado de tamaño normal con ecogenicidad conservada sin lesiones focales";

    #[test]
    fn exact_match() {
        let field = format!("Informe.\n{DICTATED}\nFin.");
        let found = locate(&field, DICTATED, None).expect("found");
        assert_eq!(&field[found.range.clone()], DICTATED);
        assert_eq!(found.score, 1.0);
    }

    #[test]
    fn exact_match_shifted_by_edits_before_it() {
        let hint = Insertion {
            offset: 0,
            before: String::new(),
            after: String::new(),
        };
        let field = format!("Paciente de 54 años, estudio comparado con previo. {DICTATED}");
        let found = locate(&field, DICTATED, Some(&hint)).expect("found");
        assert_eq!(&field[found.range.clone()], DICTATED);
        // A caret on "ecogenicidad" maps to the same word in the dictation.
        let caret = field.find("ecogenicidad").expect("word");
        let ins = found.to_inserted(caret + 3);
        assert_eq!(ins, DICTATED.find("ecogenicidad").expect("word") + 3);
    }

    #[test]
    fn context_picks_between_repeats() {
        let field = "uno: sin cambios. dos: sin cambios.";
        let hint = Insertion {
            offset: 0,
            before: "dos:".into(),
            after: String::new(),
        };
        let found = locate(field, "sin cambios.", Some(&hint)).expect("found");
        assert_eq!(found.range.start, field.rfind("sin").expect("second"));
    }

    #[test]
    fn fuzzy_after_small_corrections() {
        let field = format!(
            "Datos: {}. Conclusión.",
            DICTATED
                .replace("ecogenicidad", "hipoecogenicidad")
                .replace("sin lesiones", "sin claras lesiones")
        );
        let found = locate(&field, DICTATED, None).expect("found");
        assert!(found.score >= MIN_SCORE && found.score < 1.0);
        assert!(field[found.range.clone()].starts_with("hígado"));
        assert!(field[found.range.clone()].ends_with("focales."));
        let caret = field.find("conservada").expect("word");
        assert_eq!(
            found.to_inserted(caret),
            DICTATED.find("conservada").expect("word")
        );
    }

    #[test]
    fn rejected_after_heavy_rewrite() {
        let field = "El hígado es normal. No se observan alteraciones en el resto del estudio.";
        assert_eq!(locate(field, DICTATED, None), None);
    }

    #[test]
    fn context_takes_words_around() {
        let text = "a b c d INSERTED TEXT e f";
        let start = text.find("INSERTED").expect("start");
        let end = text.find(" e").expect("end");
        let (before, after) = context(text, &(start..end), 2);
        assert_eq!(before, "c d");
        assert_eq!(after, "e f");
    }

    #[test]
    fn insertion_uses_the_caret_to_pick_the_copy() {
        let field = "sin cambios. sin cambios. fin";
        let caret = field.rfind(" fin").expect("caret");
        let ins = insertion(field, "sin cambios.", Some(caret)).expect("found");
        assert_eq!(ins.offset, field.rfind("sin").expect("second"));
        assert_eq!(ins.before, "sin cambios.");
        assert_eq!(ins.after, "fin");
    }
}
