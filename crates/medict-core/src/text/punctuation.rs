//! Spoken punctuation and layout commands ("coma", "nueva línea", ...).
//!
//! `dictated` applies every command and keeps the model's `.,;:`, because
//! models write a spoken "coma" now as the word, now as the sign; `hybrid`
//! keeps all the model punctuation and applies only commands flagged
//! `hybrid`, which leaves out everyday words such as "coma"; `auto`
//! leaves the text alone. The profile's own commands are followed in both
//! and win over a built-in one with the same phrase.

use super::rules::{NumberWords, WordAction};
use super::{Command, LangRules};
use crate::profiles::{CommandAction, OwnCommand, PunctuationMode};
use std::borrow::Cow;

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

/// The words of a command phrase as they are compared. Signs typed in it are
/// not said.
fn phrase_words(phrase: &str) -> Vec<String> {
    phrase
        .split(|c: char| c.is_whitespace() || MODEL_PUNCTUATION.contains(&c))
        .filter(|w| !w.is_empty())
        .map(fold)
        .collect()
}

/// Whether two command phrases are said the same.
pub fn same_phrase(a: &str, b: &str) -> bool {
    phrase_words(a) == phrase_words(b)
}

/// `own` as a command of the language, spaced like the built-in one that
/// writes the same sign, or else by the signs it starts and ends with.
fn own_command(own: &OwnCommand, rules: &LangRules) -> Command {
    let output = match own.action {
        CommandAction::Write => own.text.trim(),
        CommandAction::Line => "\n",
        CommandAction::Paragraph => "\n\n",
        CommandAction::Capitalize => "",
    };
    let action = (own.action == CommandAction::Capitalize).then_some(WordAction::Capitalize);
    let same_sign = rules
        .commands
        .iter()
        .find(|c| c.action.is_none() && c.output == output);
    let (space_before, space_after) = match same_sign {
        Some(c) => (c.space_before, c.space_after),
        None => (
            !output.starts_with(['.', ',', ';', ':', '?', '!', ')', ']', '}', '»', '”', '%']),
            !output.is_empty() && !output.ends_with(['(', '[', '{', '¿', '¡', '«', '“']),
        ),
    };
    Command {
        phrase: own.phrase.clone(),
        output: output.to_string(),
        hybrid: true,
        space_before,
        space_after,
        capitalize_next: false,
        action,
    }
}

/// Commands that apply in `mode`, longest phrase first and, among equals, the
/// user's `own` before the built-in ones.
fn applicable<'a>(
    rules: &'a LangRules,
    mode: PunctuationMode,
    own: &[OwnCommand],
) -> Vec<(Vec<String>, Cow<'a, Command>)> {
    if mode == PunctuationMode::Auto {
        return Vec::new();
    }
    let built_in = rules
        .commands
        .iter()
        .filter(|c| c.hybrid || mode == PunctuationMode::Dictated)
        .map(Cow::Borrowed);
    let mut v: Vec<(Vec<String>, Cow<Command>)> = own
        .iter()
        .map(|c| Cow::Owned(own_command(c, rules)))
        .chain(built_in)
        .map(|c| (phrase_words(&c.phrase), c))
        .filter(|(words, _)| !words.is_empty())
        .collect();
    v.sort_by_key(|(w, _)| std::cmp::Reverse(w.len()));
    v
}

/// Commands with the words of their phrases.
type Commands<'a> = [(Vec<String>, Cow<'a, Command>)];

/// Whether `words` start with a command that writes a sign or a line break.
fn sign_follows(rest: &str, cmds: &Commands) -> bool {
    // Match the same winning command as apply_line, folding each word once.
    let limit = cmds.first().map_or(0, |(phrase, _)| phrase.len());
    let keys: Vec<_> = rest
        .split('\n')
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .take(limit)
        .map(|w| fold(w.trim_matches(MODEL_PUNCTUATION)))
        .collect();
    cmds.iter()
        .find(|(phrase, _)| keys.starts_with(phrase))
        .is_some_and(|(_, c)| c.action.is_none() && !c.output.contains(char::is_alphanumeric))
}

/// Removes the model punctuation nobody dictated: `?!¿¡`, whose commands are
/// always written as words, and the comma of the pause before a command.
/// A dictated `.,;:` can't be told from one the model added, so those stay.
fn strip_model_punctuation(text: &str, cmds: &Commands) -> String {
    text.char_indices()
        .map(|(i, c)| {
            let drop = if TRAILING.contains(&c) {
                c == ',' && sign_follows(&text[i + 1..], cmds)
            } else {
                MODEL_PUNCTUATION.contains(&c)
            };
            if drop {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn prepare(text: &str, mode: PunctuationMode, cmds: &Commands) -> String {
    if mode == PunctuationMode::Dictated {
        strip_model_punctuation(text, cmds)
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
        WordAction::Lowercase => core.to_lowercase(),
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

fn apply_line(line: &str, cmds: &Commands, numbers: &NumberWords) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    let keys: Vec<String> = words
        .iter()
        .map(|w| fold(w.trim_matches(MODEL_PUNCTUATION)))
        .collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let hit = cmds.iter().find(|(p, _)| keys[i..].starts_with(p));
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
            let mut text = c.output.clone();
            // A text, unlike a sign, keeps the one the model put after it. A
            // closing sign keeps a period: "(normal)."
            let last = words[i + p.len() - 1];
            let closes = last.ends_with('.') && !c.space_before && c.space_after;
            if (text.contains(char::is_alphanumeric) || closes)
                && !text.ends_with(MODEL_PUNCTUATION)
            {
                text.push_str(&last[last.trim_end_matches(TRAILING).len()..]);
            }
            toks.push(Tok {
                text,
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

/// Applies the commands of `mode`, and the user's `own`, to `text`.
pub fn apply(text: &str, rules: &LangRules, mode: PunctuationMode, own: &[OwnCommand]) -> String {
    if mode == PunctuationMode::Auto {
        return text.to_string();
    }
    let cmds = applicable(rules, mode, own);
    prepare(text, mode, &cmds)
        .split('\n')
        .map(|l| apply_line(l, &cmds, &rules.numbers))
        .collect::<Vec<_>>()
        .join("\n")
}

/// How many trailing words of `text` might still become part of a longer
/// command phrase once more words arrive (so they must be held back).
pub fn pending_tail(
    text: &str,
    rules: &LangRules,
    mode: PunctuationMode,
    own: &[OwnCommand],
) -> usize {
    let held = pending_command(text, rules, mode, own);
    // The sign before a command goes away with it.
    let mut before = text.split_whitespace().rev().skip(held);
    let signed =
        mode != PunctuationMode::Auto && before.next().is_some_and(|w| w.ends_with(TRAILING));
    held + usize::from(signed)
}

fn pending_command(
    text: &str,
    rules: &LangRules,
    mode: PunctuationMode,
    own: &[OwnCommand],
) -> usize {
    let cmds = applicable(rules, mode, own);
    if cmds.is_empty() {
        return 0;
    }
    let prepared = prepare(text, mode, &cmds);
    let last = prepared.rsplit('\n').next().unwrap_or("");
    let keys: Vec<String> = last
        .split_whitespace()
        .map(|w| fold(w.trim_matches(MODEL_PUNCTUATION)))
        .collect();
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
