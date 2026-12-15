//! Spoken punctuation and layout commands ("coma", "nueva línea", ...).
//!
//! `dictated` strips the punctuation the model produced (keeping digit
//! separators such as `3,5`) and applies every command; `hybrid` keeps the
//! model punctuation and applies only commands flagged `hybrid`; `auto`
//! leaves the text alone.

use super::rules::{NumberWords, WordAction};
use super::{Command, LangRules};
use crate::profiles::PunctuationMode;

const MODEL_PUNCTUATION: &[char] = &['.', ',', ';', ':', '?', '!', '¿', '¡'];

/// Signs a model leaves at the end of a word in hybrid mode, around a command
/// it did not understand ("sin fiebre, punto y aparte.").
const TRAILING: &[char] = &['.', ',', ';', ':'];

/// Lowercases and drops Spanish accents so "línea" and "linea" both match.
fn fold(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' => 'a',
            'é' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' | 'ü' => 'u',
            other => other,
        })
        .collect()
}

/// Commands that apply in `mode`, longest phrase first.
fn applicable(rules: &LangRules, mode: PunctuationMode) -> Vec<(Vec<String>, &Command)> {
    let mut v: Vec<(Vec<String>, &Command)> = rules
        .commands
        .iter()
        .filter(|c| match mode {
            PunctuationMode::Auto => false,
            PunctuationMode::Hybrid => c.hybrid,
            PunctuationMode::Dictated => true,
        })
        .map(|c| (c.phrase.split_whitespace().map(fold).collect(), c))
        .collect();
    v.sort_by_key(|(w, _)| std::cmp::Reverse(w.len()));
    v
}

/// Removes model-produced punctuation, except `.`/`,` between digits.
fn strip_model_punctuation(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        if !MODEL_PUNCTUATION.contains(&c) {
            out.push(c);
            continue;
        }
        let between_digits = (c == '.' || c == ',')
            && i > 0
            && chars[i - 1].is_ascii_digit()
            && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        out.push(if between_digits { c } else { ' ' });
    }
    out
}

fn prepare(text: &str, mode: PunctuationMode) -> String {
    if mode == PunctuationMode::Dictated {
        strip_model_punctuation(text)
    } else {
        text.to_string()
    }
}

struct Tok {
    text: String,
    space_before: bool,
    space_after: bool,
}

/// `n` (1..=3999) as a Roman numeral.
fn to_roman(mut n: u32) -> Option<String> {
    const TABLE: [(u32, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    if !(1..=3999).contains(&n) {
        return None;
    }
    let mut out = String::new();
    for (value, numeral) in TABLE {
        while n >= value {
            out.push_str(numeral);
            n -= value;
        }
    }
    Some(out)
}

/// `word` changed by `action`, keeping trailing punctuation ("dos." → "II.");
/// `None` when the action does not apply (a non-number after "romano").
fn act_on(action: WordAction, word: &str, numbers: &NumberWords) -> Option<String> {
    let end = word
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_alphanumeric())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let (core, tail) = word.split_at(end);
    if core.is_empty() {
        return None;
    }
    let changed = match action {
        WordAction::Capitalize => {
            let mut chars = core.chars();
            let first = chars.next()?;
            first.to_uppercase().chain(chars).collect()
        }
        WordAction::Uppercase => core.to_uppercase(),
        WordAction::Roman => {
            let n = core.parse::<u32>().ok().or_else(|| {
                let key = fold(core);
                numbers
                    .words
                    .iter()
                    .find(|(w, _)| fold(w) == key)
                    .map(|(_, v)| *v)
            })?;
            to_roman(n)?
        }
    };
    Some(changed + tail)
}

fn apply_line(line: &str, cmds: &[(Vec<String>, &Command)], numbers: &NumberWords) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    let keys: Vec<String> = words.iter().map(|w| fold(w)).collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let hit = cmds.iter().find(|(p, c)| {
            let Some((said, (last, start))) = keys.get(i..i + p.len()).zip(p.split_last()) else {
                return false;
            };
            let end = &said[p.len() - 1];
            said[..p.len() - 1] == *start
                && (end == last || (c.action.is_none() && end.trim_end_matches(TRAILING) == last))
        });
        if let Some((p, c)) = hit {
            if let Some(action) = c.action {
                // Changes the next word; without one that fits, the phrase
                // stays as the words that were said.
                let changed = words
                    .get(i + p.len())
                    .and_then(|next| act_on(action, next, numbers));
                let (text, used) = match changed {
                    Some(t) => (t, p.len() + 1),
                    None => (words[i].to_string(), 1),
                };
                toks.push(Tok {
                    text,
                    space_before: true,
                    space_after: true,
                });
                i += used;
                continue;
            }
            // A dictated sign replaces the one the model put before it.
            if c.output.starts_with(MODEL_PUNCTUATION) && !c.space_before {
                if let Some(before) = toks.last_mut() {
                    let kept = before.text.trim_end_matches(TRAILING).len();
                    if kept > 0 {
                        before.text.truncate(kept);
                    }
                }
            }
            toks.push(Tok {
                text: c.output.clone(),
                space_before: c.space_before,
                space_after: c.space_after,
            });
            i += p.len();
        } else {
            toks.push(Tok {
                text: words[i].to_string(),
                space_before: true,
                space_after: true,
            });
            i += 1;
        }
    }
    let mut out = String::new();
    for (n, t) in toks.iter().enumerate() {
        if n > 0 && toks[n - 1].space_after && t.space_before {
            out.push(' ');
        }
        out.push_str(&t.text);
    }
    out
}

/// Applies the commands of `mode` to `text`.
pub fn apply(text: &str, rules: &LangRules, mode: PunctuationMode) -> String {
    if mode == PunctuationMode::Auto {
        return text.to_string();
    }
    let cmds = applicable(rules, mode);
    prepare(text, mode)
        .split('\n')
        .map(|l| apply_line(l, &cmds, &rules.numbers))
        .collect::<Vec<_>>()
        .join("\n")
}

/// How many trailing words of `text` might still become part of a longer
/// command phrase once more words arrive (so they must be held back).
pub fn pending_tail(text: &str, rules: &LangRules, mode: PunctuationMode) -> usize {
    let held = pending_command(text, rules, mode);
    // The sign before a command goes away with it.
    let mut before = text.split_whitespace().rev().skip(held);
    let signed =
        mode != PunctuationMode::Auto && before.next().is_some_and(|w| w.ends_with(TRAILING));
    held + usize::from(signed)
}

fn pending_command(text: &str, rules: &LangRules, mode: PunctuationMode) -> usize {
    let cmds = applicable(rules, mode);
    if cmds.is_empty() {
        return 0;
    }
    let prepared = prepare(text, mode);
    let last = prepared.rsplit('\n').next().unwrap_or("");
    let keys: Vec<String> = last.split_whitespace().map(fold).collect();
    // A whole action phrase at the end waits for the word it changes.
    let action_hold = cmds
        .iter()
        .filter(|(p, c)| c.action.is_some() && keys.ends_with(p))
        .map(|(p, _)| p.len())
        .max()
        .unwrap_or(0);
    let max = cmds.iter().map(|(p, _)| p.len()).max().unwrap_or(0);
    for k in (action_hold.max(1)..max).rev() {
        if k > keys.len() {
            continue;
        }
        let tail = &keys[keys.len() - k..];
        if cmds.iter().any(|(p, _)| p.len() > k && p[..k] == *tail) {
            return k;
        }
    }
    action_hold
}
