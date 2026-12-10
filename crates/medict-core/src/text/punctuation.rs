//! Spoken punctuation and layout commands ("coma", "nueva línea", ...).
//!
//! `dictated` strips the punctuation the model produced (keeping digit
//! separators such as `3,5`) and applies every command; `hybrid` keeps the
//! model punctuation and applies only commands flagged `hybrid`; `auto`
//! leaves the text alone.

use super::{Command, LangRules};
use crate::profiles::PunctuationMode;

const MODEL_PUNCTUATION: &[char] = &['.', ',', ';', ':', '?', '!', '¿', '¡'];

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

fn apply_line(line: &str, cmds: &[(Vec<String>, &Command)]) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    let keys: Vec<String> = words.iter().map(|w| fold(w)).collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let hit = cmds
            .iter()
            .find(|(p, _)| i + p.len() <= words.len() && keys[i..i + p.len()] == p[..]);
        if let Some((p, c)) = hit {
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
        .map(|l| apply_line(l, &cmds))
        .collect::<Vec<_>>()
        .join("\n")
}

/// How many trailing words of `text` might still become part of a longer
/// command phrase once more words arrive (so they must be held back).
pub fn pending_tail(text: &str, rules: &LangRules, mode: PunctuationMode) -> usize {
    let cmds = applicable(rules, mode);
    if cmds.is_empty() {
        return 0;
    }
    let prepared = prepare(text, mode);
    let last = prepared.rsplit('\n').next().unwrap_or("");
    let keys: Vec<String> = last.split_whitespace().map(fold).collect();
    let max = cmds.iter().map(|(p, _)| p.len()).max().unwrap_or(0);
    for k in (1..max).rev() {
        if k > keys.len() {
            continue;
        }
        let tail = &keys[keys.len() - k..];
        if cmds.iter().any(|(p, _)| p.len() > k && p[..k] == *tail) {
            return k;
        }
    }
    0
}
