//! Apply an explicit terminal command to the unpasted utterance only.

use crate::profiles::{Profile, PunctuationMode};
use std::borrow::Cow;

fn enabled(profile: &Profile) -> bool {
    profile.punctuation == PunctuationMode::Dictated
        && profile.language.eq_ignore_ascii_case("es")
        && !profile
            .commands
            .iter()
            .any(|c| c.phrase.trim_start().to_lowercase().starts_with("medict"))
}

/// Only a standalone utterance can request an undo.
pub(crate) fn undo(raw: &str, profile: &Profile) -> bool {
    if !enabled(profile) {
        return false;
    }
    matches!(
        raw.trim().trim_end_matches('.').to_lowercase().as_str(),
        "medict deshaz el último dictado" | "medict deshaz el ultimo dictado"
    )
}

pub(crate) fn preview<'a>(raw: &'a str, profile: &Profile) -> Cow<'a, str> {
    let literal = Cow::Borrowed(raw);
    if !enabled(profile) {
        return literal;
    }
    static COMMAND: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)[ \t]+medict[ \t]+(?:corrige[ \t]+(\p{L}+)[ \t]+por[ \t]+(\p{L}+)|borra[ \t]+(?:la[ \t]+)?[úu]ltima[ \t]+palabra)\.?\s*\z",
        )
        .ok()
    });
    let Some(hit) = COMMAND.as_ref().and_then(|re| re.captures(raw)) else {
        return literal;
    };
    let Some(command) = hit.get(0) else {
        return literal;
    };
    let body = &raw[..command.start()];
    static WORD: std::sync::LazyLock<Option<regex::Regex>> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\w+").ok());
    let Some(word) = WORD.as_ref() else {
        return literal;
    };
    if word
        .find_iter(body)
        .any(|m| m.as_str().eq_ignore_ascii_case("medict"))
    {
        return literal;
    }
    let Some(old) = hit.get(1) else {
        // Delete only a standalone final word, never a figure, unit suffix or
        // part of a hyphenated expression. Keep the sentence punctuation.
        let stem = body.trim_end_matches(['.', ',', ';', ':']);
        let Some((before, last)) = stem.rsplit_once([' ', '\t']) else {
            return literal;
        };
        if before.trim().is_empty() || last.is_empty() || !last.chars().all(char::is_alphabetic) {
            return literal;
        }
        return Cow::Owned(format!("{}{}", before.trim_end(), &body[stem.len()..]));
    };
    let key = old.as_str().to_lowercase();
    let mut hits = word
        .find_iter(body)
        .filter(|m| m.as_str().to_lowercase() == key);
    let Some(target) = hits.next() else {
        return literal;
    };
    if hits.next().is_some() {
        return literal;
    }
    let range = target.range();
    if body[..range.start].ends_with(['-', '/']) || body[range.end..].starts_with(['-', '/']) {
        return literal;
    }
    let mut edited = body.to_owned();
    edited.replace_range(range, &hit[2]);
    Cow::Owned(edited)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_unique_target_and_explicit_final_command_apply() {
        let mut p = Profile::general();
        let raw = "lesión derecha. Medict corrige derecha por izquierda.";
        assert_eq!(preview(raw, &p), raw);
        p.punctuation = PunctuationMode::Dictated;
        assert_eq!(preview(raw, &p), "lesión izquierda.");
        assert_eq!(
            preview("sin cambios hoy. Medict borra la última palabra", &p),
            "sin cambios."
        );
        for literal in [
            "medida 12 medict borra última palabra",
            "L5-S1 medict borra última palabra",
            "BI-RADS medict corrige rads por otro",
            "normal medict borra la última palabra",
            "derecha derecha medict corrige derecha por izquierda",
            "derecha corrige derecha por izquierda",
            "derecha medict corrige derecha por izquierda ahora",
            "derecha medict corrige otra por izquierda",
            "derecha medict corrige derecha por 3",
        ] {
            assert_eq!(preview(literal, &p), literal);
        }
    }
}
