//! Text post-processing pipeline. Stages operate on [`TextChunk`]s so they can
//! run on streamed fragments: whatever a stage cannot resolve yet (for example
//! a number that might continue in the next fragment) is returned in `carry`
//! and prepended to the next fragment.
//!
//! Fixed order: `numbers` -> `punctuation` -> `vocabulary` -> `cleanup`.

pub mod cleanup;
pub mod numbers;
pub mod punctuation;
pub mod rules;
pub mod vocabulary;

pub use rules::{Command, LangRules, NumberWords, Unit};

use crate::profiles::Profile;
use cleanup::OutputLanguageEvidence;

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
    match rules_for(profile) {
        Some(r) if profile.numbers => {
            let out = numbers::apply(
                &TextChunk {
                    text: text.to_string(),
                    carry: String::new(),
                },
                r,
            );
            if is_final {
                format!("{}{}", out.text, numbers::flush(&out.carry, r))
            } else {
                out.text
            }
        }
        _ => text.to_string(),
    }
}

/// Punctuation, vocabulary and cleanup over text whose numbers are resolved.
fn render(text: &str, profile: &Profile) -> String {
    let punctuated = match rules_for(profile) {
        Some(r) => punctuation::apply(text, r, profile.punctuation),
        None => text.to_string(),
    };
    let vocab = vocabulary::apply(&punctuated, &profile.replacements, &profile.vocabulary);
    cleanup::clean(&vocab, &evidence(profile))
}

/// Runs the whole pipeline over a complete text.
pub fn process(text: &str, profile: &Profile) -> String {
    render(&numbered(text, profile, true), profile)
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
            .map(|r| punctuation::pending_tail(text, r, p.punctuation))
            .unwrap_or(0);
        let vocab = vocabulary::pending_tail(&p.replacements, &p.vocabulary);
        // A run of 2+ equal words may grow into a collapsible stutter.
        let words: Vec<String> = text.split_whitespace().map(|w| w.to_lowercase()).collect();
        let run = words
            .last()
            .map(|last| words.iter().rev().take_while(|w| *w == last).count())
            .filter(|n| *n >= 2)
            .unwrap_or(0);
        punct.max(vocab).max(run)
    }

    fn delta(&mut self, full: String) -> String {
        if let Some(rest) = full.strip_prefix(self.emitted.as_str()) {
            let d = rest.to_string();
            self.emitted = full;
            d
        } else if full.len() > self.emitted.len() {
            // Earlier output turned out different (should not happen): emit
            // what follows the common prefix so nothing is lost.
            let common: usize = self
                .emitted
                .chars()
                .zip(full.chars())
                .take_while(|(a, b)| a == b)
                .map(|(c, _)| c.len_utf8())
                .sum();
            let d = full[common..].to_string();
            self.emitted = full;
            d
        } else {
            String::new()
        }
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
        // Byte offsets just past each word.
        let mut ends: Vec<usize> = Vec::new();
        for (i, c) in text.char_indices() {
            let end = i + c.len_utf8();
            if !c.is_whitespace() && text[end..].chars().next().is_none_or(char::is_whitespace) {
                ends.push(end);
            }
        }
        if hold >= ends.len() {
            return String::new();
        }
        let prefix = &text[..ends[ends.len() - 1 - hold]];
        let full = render(prefix, &self.profile);
        if full.len() <= self.emitted.len() {
            return String::new();
        }
        self.delta(full)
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
