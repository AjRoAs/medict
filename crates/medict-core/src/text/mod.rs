//! Text post-processing pipeline. Stages operate on [`TextChunk`]s so they can
//! run on streamed fragments: whatever a stage cannot resolve yet (for example
//! a number that might continue in the next fragment) is returned in `carry`
//! and prepended to the next fragment.
//!
//! Fixed order: `numbers` -> `punctuation` -> `spell` -> `vocabulary` ->
//! `cleanup`.

pub mod cleanup;
pub mod numbers;
pub mod packs;
pub mod punctuation;
mod radiology;
pub mod rules;
pub mod spell;
pub mod vocabulary;
pub(crate) mod voice_edit;

pub use rules::{Command, LangRules, NumberWords, Unit};

use crate::profiles::{DigitKinds, NumberStyle, Profile};
use cleanup::OutputLanguageEvidence;
use std::ops::Range;

/// A piece of text flowing through the pipeline.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextChunk {
    /// Text that is final for this stage.
    pub text: String,
    /// Unresolved tail the stage hands to the next fragment.
    pub carry: String,
}

/// Rules for the profile language; `auto` falls back to Spanish. `None` for
/// languages without built-in rules (only vocabulary and cleanup run).
fn rules_for(profile: &Profile) -> Option<&'static LangRules> {
    if profile.language.eq_ignore_ascii_case("auto") {
        LangRules::builtin("es")
    } else {
        LangRules::builtin(&profile.language)
    }
}

fn evidence(profile: &Profile) -> OutputLanguageEvidence {
    if profile.language.eq_ignore_ascii_case("auto") {
        OutputLanguageEvidence::Unknown
    } else {
        OutputLanguageEvidence::UserSelected(profile.language.clone())
    }
}

/// Numbers stage over `text`; `is_final` also resolves the withheld carry.
fn numbered(text: &str, profile: &Profile, is_final: bool) -> String {
    let normalized;
    let text = if profile.language.eq_ignore_ascii_case("es")
        && profile.numbers == NumberStyle::Digits
        && profile.digit_kinds.counts
        && profile.packs.iter().any(|id| id == packs::RADIOLOGY)
    {
        normalized = radiology::normalize(text, is_final);
        &normalized
    } else {
        text
    };
    let options = match profile.numbers {
        NumberStyle::Keep => None,
        NumberStyle::Digits => Some(numbers::Options::of(profile)),
        // Dictated decimals become figures until `spell`, or the punctuation
        // stage would take their "coma" for a command.
        NumberStyle::Words => Some(numbers::Options {
            kinds: DigitKinds {
                counts: false,
                decimals: true,
                ratios: false,
            },
            units: false,
            separator: None,
        }),
    };
    match (rules_for(profile), &options) {
        (Some(r), Some(options)) => {
            let out = numbers::apply(
                &TextChunk {
                    text: text.to_string(),
                    carry: String::new(),
                },
                r,
                options,
            );
            let mut resolved = out.text;
            if is_final {
                resolved.push_str(&numbers::flush(&out.carry, r, options));
            }
            if options.units && r.lang == "es" {
                numbers::dimensions(&resolved, r, options, is_final)
            } else {
                resolved
            }
        }
        _ => text.to_string(),
    }
}

/// Punctuation, spelled numbers, vocabulary and cleanup over text whose numbers are resolved.
fn render(text: &str, profile: &Profile) -> String {
    let rules = rules_for(profile);
    let punctuated = match rules {
        Some(r) => {
            let text = punctuation::apply(text, r, profile.punctuation, &profile.commands);
            if profile.numbers == NumberStyle::Words {
                spell::apply(&text, r)
            } else {
                text
            }
        }
        None => text.to_string(),
    };
    let vocab = vocabulary::apply(&punctuated, &profile.replacements, &profile.vocabulary);
    let units = rules.map_or(&[][..], |r| &r.units);
    cleanup::clean(&vocab, &evidence(profile), profile, units)
}

/// Runs the whole pipeline over a complete text.
pub fn process(text: &str, profile: &Profile) -> String {
    render(&numbered(text, profile, true), profile)
}

/// One stretch of the raw model text and the inserted text it became
/// (byte ranges). Either side may be empty: a dropped filler maps to an
/// empty inserted range, added punctuation to an empty raw one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SpanMap {
    /// Byte range in the raw model text.
    pub raw: Range<usize>,
    /// Byte range in the inserted (processed) text.
    pub inserted: Range<usize>,
}

/// [`process`] plus the raw -> inserted trace (spec §4.4). The text is
/// exactly what [`process`] returns.
pub fn process_traced(text: &str, profile: &Profile) -> (String, Vec<SpanMap>) {
    let out = process(text, profile);
    let spans = trace(text, &out);
    (out, spans)
}

/// Raw -> inserted trace of two texts, in order, covering every word of
/// both. Words equal after case and punctuation folding map one to one;
/// each stretch between two such words (a number written out, a
/// replacement, a removed filler) maps as one span.
///
/// shortcut: aligned after the fact (word LCS) instead of traced through
/// each stage; a stage that reorders words would show up as one wide span.
pub fn trace(raw: &str, inserted: &str) -> Vec<SpanMap> {
    let a = words(raw);
    let b = words(inserted);
    let (n, m) = (a.len(), b.len());
    // The walk always takes equal leading words. Only align the remaining
    // suffixes, keeping two LCS rows and one direction bit per cell.
    let prefix = a
        .iter()
        .zip(&b)
        .take_while(|(x, y)| !x.1.is_empty() && x.1 == y.1)
        .count();
    let width = m - prefix;
    let mut skip_raw = vec![0u64; ((n - prefix) * width).div_ceil(64)];
    let mut next = vec![0usize; width + 1];
    let mut row = vec![0usize; width + 1];
    for i in (prefix..n).rev() {
        for j in (0..width).rev() {
            row[j] = if !a[i].1.is_empty() && a[i].1 == b[prefix + j].1 {
                next[j + 1] + 1
            } else if next[j] >= row[j + 1] {
                let bit = (i - prefix) * width + j;
                skip_raw[bit / 64] |= 1 << (bit % 64);
                next[j]
            } else {
                row[j + 1]
            };
        }
        std::mem::swap(&mut next, &mut row);
    }
    let mut spans = Vec::new();
    let (mut i, mut j, mut gi, mut gj) = (0, 0, 0, 0);
    let gap = |spans: &mut Vec<SpanMap>, gi: usize, i: usize, gj: usize, j: usize| {
        if gi == i && gj == j {
            return;
        }
        let at = |w: &[(Range<usize>, String)], from: usize, to: usize, len: usize| {
            if from == to {
                // Empty side: sits where the next word starts (or at the end).
                let p = w.get(from).map_or(len, |x| x.0.start);
                p..p
            } else {
                w[from].0.start..w[to - 1].0.end
            }
        };
        spans.push(SpanMap {
            raw: at(&a, gi, i, raw.len()),
            inserted: at(&b, gj, j, inserted.len()),
        });
    };
    while i < n && j < m {
        if !a[i].1.is_empty() && a[i].1 == b[j].1 {
            gap(&mut spans, gi, i, gj, j);
            spans.push(SpanMap {
                raw: a[i].0.clone(),
                inserted: b[j].0.clone(),
            });
            i += 1;
            j += 1;
            (gi, gj) = (i, j);
        } else {
            let bit = (i - prefix) * width + (j - prefix);
            if skip_raw[bit / 64] & (1 << (bit % 64)) != 0 {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    gap(&mut spans, gi, n, gj, m);
    spans
}

/// Whitespace-separated words with their byte ranges and a folded key
/// (lowercase letters and digits only; empty for pure punctuation).
fn words(text: &str) -> Vec<(Range<usize>, String)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in text
        .char_indices()
        .chain(std::iter::once((text.len(), ' ')))
    {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(i),
            (true, Some(s)) => {
                let key = text[s..i]
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .flat_map(char::to_lowercase)
                    .collect();
                out.push((s..i, key));
                start = None;
            }
            _ => {}
        }
    }
    out
}

/// Incremental version of [`process`] for streamed fragments (whole words;
/// fragments are joined with a single space). `push` returns only text that
/// can no longer change; concatenating every `push` result and `finish`
/// equals `process` over the joined fragments.
pub struct StreamProcessor {
    profile: Profile,
    raw: String,
    emitted: String,
}

impl StreamProcessor {
    pub fn new(profile: Profile) -> Self {
        Self {
            profile,
            raw: String::new(),
            emitted: String::new(),
        }
    }

    /// Words at the end of `text` that later fragments could still change.
    fn hold(&self, text: &str) -> usize {
        let p = &self.profile;
        let punct = rules_for(p)
            .map(|r| punctuation::pending_tail(text, r, p.punctuation, &p.commands))
            .unwrap_or(0);
        let vocab = vocabulary::pending_tail(&p.replacements, &p.vocabulary);
        // A run of 2+ equal words (fillers in between ignored) may grow into
        // a collapsible stutter; hold from the start of the run.
        let ev = evidence(p);
        let words: Vec<String> = text.split_whitespace().map(|w| w.to_lowercase()).collect();
        let dropped = cleanup::dropped(&words, &ev, p);
        let kept: Vec<usize> = (0..words.len()).filter(|&i| !dropped[i]).collect();
        let mut run = 0;
        if let Some(&last) = kept.last() {
            let n = kept
                .iter()
                .rev()
                .take_while(|&&i| words[i] == words[last])
                .count();
            if n >= 2 {
                run = words.len() - kept[kept.len() - n];
            }
        }
        // The start of a filler phrase, and a figure whose wording depends on
        // the word that follows.
        let phrase = if p.remove_fillers {
            let longest = p.fillers.iter().map(|f| f.split_whitespace().count());
            longest.max().unwrap_or(0).saturating_sub(1)
        } else {
            0
        };
        let figure = p.numbers == NumberStyle::Words
            && words
                .last()
                .is_some_and(|w| w.contains(|c: char| c.is_ascii_digit()));
        punct
            .max(vocab)
            .max(run)
            .max(phrase)
            .max(usize::from(figure))
    }

    /// New text of `full` beyond what was already emitted.
    fn delta(&mut self, full: String) -> String {
        debug_assert!(
            full.starts_with(self.emitted.as_str()),
            "stream output changed after emission: {:?} -> {:?}",
            self.emitted,
            full
        );
        let d = full
            .strip_prefix(self.emitted.as_str())
            .unwrap_or_default()
            .to_string();
        if !d.is_empty() {
            self.emitted = full;
        }
        d
    }

    /// Adds a fragment; returns the text that is now final.
    pub fn push(&mut self, fragment: &str) -> String {
        let frag = fragment.trim();
        if frag.is_empty() {
            return String::new();
        }
        if !self.raw.is_empty() {
            self.raw.push(' ');
        }
        self.raw.push_str(frag);
        let text = numbered(&self.raw, &self.profile, false);
        let hold = self.hold(&text);
        // Only the held suffix matters. Walk backwards without collecting
        // the byte offsets of every word in the utterance.
        let mut prefix = text.trim_end();
        for _ in 0..hold {
            let Some(at) = prefix.rfind(char::is_whitespace) else {
                return String::new();
            };
            prefix = prefix[..at].trim_end();
        }
        if prefix.is_empty() {
            return String::new();
        }
        let mut stable = render(prefix, &self.profile);
        if hold != 0 {
            // A vocabulary match may reach into the withheld words.
            let len = stable_prefix_len(&stable, &render(&text, &self.profile));
            stable.truncate(len);
        } else {
            stable.truncate(stable.trim_end().len());
        }
        if stable.len() <= self.emitted.len() {
            return String::new();
        }
        self.delta(stable)
    }

    /// End of stream: flushes everything and resets for the next utterance.
    pub fn finish(&mut self) -> String {
        let text = numbered(&self.raw, &self.profile, true);
        let full = render(&text, &self.profile);
        let d = self.delta(full);
        self.raw.clear();
        self.emitted.clear();
        d
    }
}

/// Longest common prefix of `a` and `b`, cut back to a word boundary.
fn stable_prefix_len(a: &str, b: &str) -> usize {
    let common: usize = a
        .chars()
        .zip(b.chars())
        .take_while(|(x, y)| x == y)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let at_boundary = |s: &str| s[common..].chars().next().is_none_or(char::is_whitespace);
    let mut end = common;
    if !(at_boundary(a) && at_boundary(b)) {
        end = a[..common].rfind(char::is_whitespace).unwrap_or(0);
    }
    a[..end].trim_end().len()
}
