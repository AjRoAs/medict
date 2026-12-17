use super::Unit;
use crate::profiles::{Capitals, Profile};
use regex::Regex;
use std::sync::LazyLock as Lazy;

/// Evidence for the language of the text being cleaned.
///
/// This intentionally describes the transcription output, not Medict's UI
/// language. Unknown output languages fail closed: built-in filler removal is
/// skipped rather than applying a language profile speculatively.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputLanguageEvidence {
    UserSelected(String),
    ModelConstrained(String),
    /// The transcription model itself identified the language (audio-based
    /// LID, e.g. Whisper in auto mode).
    ModelDetected(String),
    /// Medict's spoken-language detector picked it, and the model ran with it.
    Detected(String),
    /// Detected from the transcribed text with high confidence, constrained to
    /// the model's supported languages. Weakest accepted evidence.
    TextDetected(String),
    TranslatedToEnglish,
    Unknown,
}

impl OutputLanguageEvidence {
    pub(crate) fn language(&self) -> Option<&str> {
        match self {
            Self::UserSelected(language)
            | Self::ModelConstrained(language)
            | Self::ModelDetected(language)
            | Self::Detected(language)
            | Self::TextDetected(language) => Some(language),
            Self::TranslatedToEnglish => Some("en"),
            Self::Unknown => None,
        }
    }
}

/// Filler tokens that are not lexical words in any language Medict's models can
/// output, so removing them cannot corrupt text regardless of the (possibly
/// unknown) output language. Kept deliberately conservative: anything that is a
/// real word somewhere ("um" pt/de, "ha" es, "ah"/"eh" interjections, "mm"
/// millimetres) belongs in the language-gated lists instead.
const UNIVERSAL_FILLER_WORDS: &[&str] = &[
    "uh", "uhm", "umm", "uhh", "uhhh", "ehh", "ehm", "ahm", "hmm", "hm", "mmm", "хм", "ммм",
];

/// Filler words that are only safe to remove with evidence for the output
/// language, because the same token is a real word elsewhere (e.g. Portuguese
/// "um" = "a/an", German "um" = "at/around", Spanish "ha" = "has").
fn gated_filler_words_for_language(lang: &str) -> &'static [&'static str] {
    let base_lang = lang.split(&['-', '_'][..]).next().unwrap_or(lang);

    match base_lang {
        "en" => &["um", "ah", "eh"],
        "de" => &["äh", "ähm"],
        "fr" => &["euh"],
        _ => &[],
    }
}

static UNIVERSAL_PATTERNS: Lazy<Vec<Regex>> = Lazy::new(|| {
    UNIVERSAL_FILLER_WORDS
        .iter()
        .map(|word| Regex::new(&format!(r"(?i)\b{}\b[,.]?", regex::escape(word))).unwrap())
        .collect()
});

/// Whether `word` (possibly with trailing `,`/`.`) is a built-in filler for
/// the given language evidence.
pub fn is_filler_word(word: &str, language: &OutputLanguageEvidence) -> bool {
    let bare = word.trim_end_matches([',', '.']);
    if bare == "UH" && language.language().is_some_and(|l| l.starts_with("es")) {
        return false;
    }
    let w = bare.to_lowercase();
    UNIVERSAL_FILLER_WORDS.contains(&w.as_str())
        || language
            .language()
            .is_some_and(|l| gated_filler_words_for_language(l).contains(&w.as_str()))
}

static MULTI_SPACE_PATTERN: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s{2,}").unwrap());

/// Collapses repeated words (3+ repetitions) to a single instance.
/// E.g., "wh wh wh wh" -> "wh", "I I I I" -> "I"
fn collapse_stutters(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return text.to_string();
    }

    let mut result: Vec<&str> = Vec::new();
    let mut i = 0;

    while i < words.len() {
        let word = words[i];
        let word_lower = word.to_lowercase();

        if word_lower.chars().all(|c| c.is_alphabetic()) {
            // Count consecutive repetitions (case-insensitive)
            let mut count = 1;
            while i + count < words.len() && words[i + count].to_lowercase() == word_lower {
                count += 1;
            }

            // If 3+ repetitions, collapse to single instance
            if count >= 3 {
                result.push(word);
                i += count;
            } else {
                result.push(word);
                i += 1;
            }
        } else {
            result.push(word);
            i += 1;
        }
    }

    result.join(" ")
}

/// Whether a word appended to `kept` would open a sentence: nothing but
/// whitespace so far, or the last visible character ends a sentence.
fn opens_sentence(kept: &str) -> bool {
    kept.trim_end()
        .chars()
        .next_back()
        .is_none_or(|c| matches!(c, '.' | '!' | '?' | '…'))
}

/// Appends `segment` to `kept`. While `capital_owed` is set, the first
/// alphanumeric character of `segment` is uppercased and the debt is settled.
fn push_restoring_capital(kept: &mut String, segment: &str, capital_owed: &mut bool) {
    if *capital_owed {
        if let Some((index, first)) = segment.char_indices().find(|(_, c)| c.is_alphanumeric()) {
            *capital_owed = false;
            kept.push_str(&segment[..index]);
            kept.extend(first.to_uppercase());
            kept.push_str(&segment[index + first.len_utf8()..]);
            return;
        }
    }
    kept.push_str(segment);
}

/// Deletes every match of one filler pattern. A capitalized filler that opened
/// a sentence hands its capital to the word that takes its place, so
/// "Um, so I think" becomes "So I think" rather than "so I think".
fn remove_filler_matches(text: &str, pattern: &Regex, keep_uh: bool) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut resume = 0;
    let mut capital_owed = false;

    for filler in pattern.find_iter(text) {
        // A measured attenuation is not a hesitation. Keep its punctuation too.
        if filler.as_str().trim_end_matches([',', '.']) == "UH"
            && (keep_uh
                || text[..filler.start()]
                    .trim_end_matches([' ', '\t'])
                    .ends_with(|c: char| c.is_ascii_digit()))
        {
            continue;
        }
        push_restoring_capital(&mut kept, &text[resume..filler.start()], &mut capital_owed);
        let capitalized = filler.as_str().starts_with(char::is_uppercase);
        capital_owed |= capitalized && opens_sentence(&kept);
        resume = filler.end();
    }
    push_restoring_capital(&mut kept, &text[resume..], &mut capital_owed);

    kept
}

/// Removes filler words from transcription output when enabled.
///
/// Built-in removal is two-tiered: [`UNIVERSAL_FILLER_WORDS`] apply regardless
/// of language evidence, while [`gated_filler_words_for_language`] tokens are
/// only removed when the output language is known. A custom list is an
/// explicit user override and replaces both tiers without requiring language
/// evidence. `Some(empty vec)` disables removal, preserving the legacy
/// power-user setting. The master toggle takes precedence over both built-in
/// and custom lists.
///
/// # Arguments
/// * `text` - The raw transcription text to filter
/// * `language` - Evidence for the language of the transcription output
/// * `custom_filler_words` - Optional user-provided filler word list. `Some(vec)` overrides
///   language defaults; `Some(empty vec)` disables filtering; `None` uses language defaults.
/// * `enabled` - Whether filler-word removal is enabled
///
/// # Returns
/// The text with configured filler words removed
pub fn remove_filler_words(
    text: &str,
    language: &OutputLanguageEvidence,
    custom_filler_words: &Option<Vec<String>>,
    enabled: bool,
) -> String {
    if !enabled {
        return text.to_string();
    }

    // Build filler patterns from custom list or the built-in tiers
    let patterns: Vec<Regex> = match custom_filler_words {
        Some(words) => words
            .iter()
            .filter_map(|word| Regex::new(&format!(r"(?i)\b{}\b[,.]?", regex::escape(word))).ok())
            .collect(),
        None => UNIVERSAL_PATTERNS
            .iter()
            .cloned()
            .chain(
                language
                    .language()
                    .map(gated_filler_words_for_language)
                    .unwrap_or_default()
                    .iter()
                    .map(|word| {
                        Regex::new(&format!(r"(?i)\b{}\b[,.]?", regex::escape(word))).unwrap()
                    }),
            )
            .collect(),
    };

    // Remove filler words
    let mut filtered = text.to_string();
    let keep_uh =
        custom_filler_words.is_none() && language.language().is_some_and(|l| l.starts_with("es"));
    for pattern in &patterns {
        filtered = remove_filler_matches(&filtered, pattern, keep_uh);
    }

    filtered
}

/// Applies non-filler transcription cleanup. Works line by line so explicit
/// line breaks (dictated "nueva línea") survive.
///
/// Kept separate from [`remove_filler_words`] so disabling filler deletion
/// does not also disable the existing repeated-word and whitespace cleanup.
pub fn normalize_transcription_output(text: &str, collapse_repeats: bool) -> String {
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| {
            let collapsed = if collapse_repeats {
                collapse_stutters(line)
            } else {
                line.to_string()
            };
            MULTI_SPACE_PATTERN
                .replace_all(&collapsed, " ")
                .trim()
                .to_string()
        })
        .collect();
    lines.join("\n")
}

fn is_closer(c: char) -> bool {
    matches!(c, ',' | '.' | ';' | ':' | '?' | '!' | ')')
}

/// Removes spaces before closing signs and after opening ones.
fn fix_sign_spacing(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == ' ' {
            let mut j = i;
            while j < chars.len() && chars[j] == ' ' {
                j += 1;
            }
            let next = chars.get(j).copied();
            let prev = out.chars().next_back();
            let drop =
                next.is_some_and(is_closer) || prev.is_some_and(|p| matches!(p, '(' | '¿' | '¡'));
            if !drop {
                out.push(' ');
            }
            i = j;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// Uppercases only the beginning of the text, a line or a sentence after a period.
pub fn capitalize_sentences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut capitalize = true;
    let mut continuation = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_alphanumeric() {
            if capitalize {
                out.extend(c.to_uppercase());
            } else if continuation
                && c.is_uppercase()
                && (chars.peek().is_some_and(|n| n.is_lowercase())
                    || matches!(c, 'Y' | 'A' | 'O' | 'E')
                        && chars.peek().is_none_or(|n| !n.is_alphanumeric()))
            {
                out.extend(c.to_lowercase());
            } else {
                out.push(c);
            }
            capitalize = false;
            continuation = false;
        } else {
            if matches!(c, '.' | '\n') {
                capitalize = true;
                continuation = false;
            } else if matches!(c, ',' | ';' | ':' | '?' | '!') {
                capitalize = false;
                continuation = true;
            }
            out.push(c);
        }
    }
    out
}

/// Adjust only the first word of a new recording to the insertion point.
/// Unknown context retains the independent dictation's formatting.
pub(crate) fn at_cursor(text: &str, previous: Option<(char, bool)>) -> String {
    let Some((last, spaced)) = previous else {
        return text.to_owned();
    };
    if text.is_empty() || text.starts_with(char::is_whitespace) || text.starts_with(is_closer) {
        return text.to_owned();
    }
    let mut out = String::new();
    if !spaced && !matches!(last, '\n' | '\r' | '(' | '\u{bf}' | '\u{a1}') {
        out.push(' ');
    }
    if !matches!(last, '.' | '\n' | '\r') {
        if let Some(first) = text.chars().next().filter(|c| c.is_uppercase()) {
            let rest = &text[first.len_utf8()..];
            if rest.starts_with(char::is_lowercase)
                || matches!(first, 'Y' | 'A' | 'O' | 'E')
                    && !rest.starts_with(char::is_alphanumeric)
            {
                out.extend(first.to_lowercase());
                out.push_str(rest);
                return out;
            }
        }
    }
    out.push_str(text);
    out
}

/// Removes the profile's own fillers (words or short phrases) in one pass.
fn remove_own_fillers(text: &str, fillers: &[String]) -> String {
    let mut phrases: Vec<String> = fillers
        .iter()
        .map(|f| {
            let words: Vec<String> = f.split_whitespace().map(regex::escape).collect();
            words.join(r"\s+")
        })
        .filter(|f| !f.is_empty())
        .collect();
    if phrases.is_empty() {
        return text.to_string();
    }
    phrases.sort_by_key(|f| std::cmp::Reverse(f.len()));
    match Regex::new(&format!(r"(?i)\b(?:{})\b[,.]?", phrases.join("|"))) {
        Ok(pattern) => remove_filler_matches(text, &pattern, false),
        Err(_) => text.to_string(),
    }
}

/// Which of `words` (lower case) the filler stage drops.
pub(super) fn dropped(
    words: &[String],
    language: &OutputLanguageEvidence,
    profile: &Profile,
) -> Vec<bool> {
    let mut drop = vec![false; words.len()];
    if !profile.remove_fillers {
        return drop;
    }
    for (i, word) in words.iter().enumerate() {
        drop[i] |= is_filler_word(word, language);
        for filler in &profile.fillers {
            let filler = filler.to_lowercase();
            let parts: Vec<&str> = filler.split_whitespace().collect();
            let Some((last, rest)) = parts.split_last() else {
                continue;
            };
            let end = i + parts.len();
            if end <= words.len()
                && words[i..end - 1].iter().eq(rest.iter())
                && words[end - 1].trim_end_matches([',', '.']) == *last
            {
                drop[i..end].fill(true);
            }
        }
    }
    drop
}

/// `text` in upper case, except the unit symbols after a figure ("5 mg").
fn uppercase(text: &str, units: &[Unit]) -> String {
    let symbol = |word: &str| {
        let core = word.trim_start_matches(|c: char| c.is_ascii_digit());
        let core = core.trim_end_matches(['.', ',', ';', ':', ')', '?', '!']);
        !core.is_empty() && units.iter().any(|u| u.symbol == core)
    };
    let mut after_figure = false;
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive([' ', '\n']) {
        let word = piece.trim_end_matches([' ', '\n']);
        let figure = word.starts_with(|c: char| c.is_ascii_digit());
        if (after_figure || figure) && symbol(word) {
            out.push_str(piece);
        } else {
            out.push_str(&piece.to_uppercase());
        }
        after_figure = word.ends_with(|c: char| c.is_ascii_digit());
    }
    out
}

/// Full cleanup stage: fillers, stutters, spacing and capital letters, as
/// `profile` asks for them.
pub fn clean(
    text: &str,
    language: &OutputLanguageEvidence,
    profile: &Profile,
    units: &[Unit],
) -> String {
    let filtered = if profile.remove_fillers {
        remove_filler_words(
            &remove_own_fillers(text, &profile.fillers),
            language,
            &None,
            true,
        )
    } else {
        text.to_string()
    };
    let normalized = normalize_transcription_output(&filtered, profile.collapse_repeats);
    let spaced = fix_sign_spacing(&normalized);
    match profile.capitals {
        Capitals::Sentence => capitalize_sentences(&spaced),
        Capitals::Model => spaced,
        Capitals::Upper => uppercase(&spaced, units),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Exercise the complete cleanup sequence with an explicitly selected
    /// language. Individual tests below predate the split between filler
    /// removal and non-filler normalization.
    fn filter_transcription_output(
        text: &str,
        language: &str,
        custom_filler_words: &Option<Vec<String>>,
    ) -> String {
        let language = OutputLanguageEvidence::UserSelected(language.to_string());
        let filtered = remove_filler_words(text, &language, custom_filler_words, true);
        normalize_transcription_output(&filtered, true)
    }

    #[test]
    fn test_filter_filler_words() {
        let text = "So uhm I was thinking uh about this";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "So I was thinking about this");
    }

    #[test]
    fn test_filter_filler_words_case_insensitive() {
        let text = "UHM this is UH a test";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "This is a test");
    }

    #[test]
    fn test_filter_filler_words_with_punctuation() {
        let text = "Well, uhm, I think, uh. that's right";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "Well, I think, that's right");
    }

    #[test]
    fn test_filter_cleans_whitespace() {
        let text = "Hello    world   test";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "Hello world test");
    }

    #[test]
    fn test_filter_trims() {
        let text = "  Hello world  ";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "Hello world");
    }

    #[test]
    fn test_filter_combined() {
        let text = "  Uhm, so I was, uh, thinking about this  ";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "So I was, thinking about this");
    }

    #[test]
    fn test_filter_leading_filler_keeps_sentence_capital() {
        let result = filter_transcription_output("Um, so I think we should ship it.", "en", &None);
        assert_eq!(result, "So I think we should ship it.");

        let result = filter_transcription_output("That works. Um, let me check.", "en", &None);
        assert_eq!(result, "That works. Let me check.");

        // Mid-sentence there is no capital to hand over.
        let result = filter_transcription_output("He said, Um, not today.", "en", &None);
        assert_eq!(result, "He said, not today.");
    }

    #[test]
    fn test_filter_preserves_valid_text() {
        let text = "This is a completely normal sentence.";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "This is a completely normal sentence.");
    }

    #[test]
    fn test_filter_stutter_collapse() {
        let text = "w wh wh wh wh wh wh wh wh wh why";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "w wh why");
    }

    #[test]
    fn test_filter_stutter_short_words() {
        let text = "I I I I think so so so so";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "I think so");
    }

    #[test]
    fn test_filter_stutter_longer_words() {
        let text = "Check data doc doc doc doc documentation.";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "Check data doc documentation.");
    }

    #[test]
    fn test_filter_stutter_mixed_case() {
        let text = "No NO no NO no";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "No");
    }

    #[test]
    fn test_filter_stutter_preserves_two_repetitions() {
        let text = "no no is fine";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "no no is fine");
    }

    #[test]
    fn test_filter_english_removes_um() {
        let text = "um I think um this is good";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "I think this is good");
    }

    #[test]
    fn test_filter_portuguese_preserves_um() {
        // "um" means "a/an" in Portuguese
        let text = "um gato bonito";
        let result = filter_transcription_output(text, "pt", &None);
        assert_eq!(result, "um gato bonito");
    }

    #[test]
    fn test_filter_spanish_preserves_ha() {
        // "ha" means "has" in Spanish
        let text = "ha sido un buen día";
        let result = filter_transcription_output(text, "es", &None);
        assert_eq!(result, "ha sido un buen día");
    }

    #[test]
    fn test_filter_language_code_with_region() {
        // "pt-BR" should normalize to "pt"
        let text = "um gato bonito";
        let result = filter_transcription_output(text, "pt-BR", &None);
        assert_eq!(result, "um gato bonito");
    }

    #[test]
    fn test_filter_custom_filler_words_override() {
        let custom = Some(vec!["okay".to_string(), "right".to_string()]);
        let text = "okay so I think right this works";
        let result = filter_transcription_output(text, "en", &custom);
        assert_eq!(result, "so I think this works");
    }

    #[test]
    fn test_filter_custom_filler_words_empty_disables() {
        let custom = Some(vec![]);
        let text = "So uhm I was thinking uh about this";
        let result = filter_transcription_output(text, "en", &custom);
        // No filler words removed since custom list is empty
        assert_eq!(result, "So uhm I was thinking uh about this");
    }

    #[test]
    fn test_filter_unknown_language_still_removes_universal_fillers() {
        let text = "uh I think uhm this works";
        let result = filter_transcription_output(text, "xx", &None);
        assert_eq!(result, "I think this works");
    }

    #[test]
    fn test_filter_unknown_language_does_not_remove_um() {
        let text = "um I think this works";
        let result = filter_transcription_output(text, "xx", &None);
        assert_eq!(result, "um I think this works");
    }

    #[test]
    fn test_filter_unknown_evidence_removes_universal_keeps_gated() {
        let filtered = remove_filler_words(
            "uhh bueno hmm creo que um ha llegado",
            &OutputLanguageEvidence::Unknown,
            &None,
            true,
        );
        assert_eq!(
            normalize_transcription_output(&filtered, true),
            "bueno creo que um ha llegado"
        );

        let cyrillic = remove_filler_words(
            "хм я думаю ммм это работает",
            &OutputLanguageEvidence::Unknown,
            &None,
            true,
        );
        assert_eq!(
            normalize_transcription_output(&cyrillic, true),
            "я думаю это работает"
        );
    }

    #[test]
    fn test_filter_german_gated_fillers_require_evidence() {
        let text = "äh ich glaube ähm das passt";

        let unknown = remove_filler_words(text, &OutputLanguageEvidence::Unknown, &None, true);
        assert_eq!(normalize_transcription_output(&unknown, true), text);

        let result = filter_transcription_output(text, "de", &None);
        assert_eq!(result, "ich glaube das passt");
    }

    #[test]
    fn test_filter_preserves_millimetre_unit() {
        // "mm" was removed from the filler lists because it eats units.
        let text = "the screw is 5 mm long";
        let result = filter_transcription_output(text, "en", &None);
        assert_eq!(result, "the screw is 5 mm long");
    }

    #[test]
    fn test_filter_detected_evidence_unlocks_gated_fillers() {
        let model = remove_filler_words(
            "um I think this works",
            &OutputLanguageEvidence::ModelDetected("en".to_string()),
            &None,
            true,
        );
        assert_eq!(
            normalize_transcription_output(&model, true),
            "I think this works"
        );

        let text = remove_filler_words(
            "euh je pense que ça marche",
            &OutputLanguageEvidence::TextDetected("fr".to_string()),
            &None,
            true,
        );
        assert_eq!(
            normalize_transcription_output(&text, true),
            "je pense que ça marche"
        );
    }

    #[test]
    fn test_filter_master_toggle_disables_custom_and_builtin_removal() {
        let text = "um customword I think";
        let language = OutputLanguageEvidence::UserSelected("en".to_string());
        let custom = Some(vec!["customword".to_string()]);

        let result = remove_filler_words(text, &language, &custom, false);

        assert_eq!(result, text);
    }

    #[test]
    fn test_filter_custom_words_apply_without_language_evidence() {
        let custom = Some(vec!["customword".to_string()]);
        let text = "customword should be removed but um should remain";

        let filtered = remove_filler_words(text, &OutputLanguageEvidence::Unknown, &custom, true);
        let result = normalize_transcription_output(&filtered, true);

        assert_eq!(result, "should be removed but um should remain");
    }
}
