//! Spell checking for the dictation notepad, with the Hunspell dictionaries
//! bundled in `assets/dictionaries` (LibreOffice: es_CL under MPL 1.1,
//! en_US under the SCOWL license; their license files sit next to them).
//!
//! The dictionaries are parsed once, off the UI thread ([`warm_up`]); until
//! they are ready the checker reports nothing rather than blocking typing.

use log::{info, warn};
use spellbook::Dictionary;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::OnceLock;

static ES: OnceLock<Option<Dictionary>> = OnceLock::new();
static EN: OnceLock<Option<Dictionary>> = OnceLock::new();

/// Most suggestions offered for one word (they share one row with two buttons).
const SUGGESTIONS: usize = 3;

fn parse(name: &str, aff: &str, dic: &str) -> Option<Dictionary> {
    match Dictionary::new(aff, dic) {
        Ok(d) => {
            info!("Spelling dictionary {name} loaded");
            Some(d)
        }
        Err(e) => {
            warn!("Spelling dictionary {name} unusable: {e}");
            None
        }
    }
}

fn es() -> Option<&'static Dictionary> {
    ES.get_or_init(|| {
        parse(
            "es_CL",
            include_str!("../assets/dictionaries/es/es_CL.aff"),
            include_str!("../assets/dictionaries/es/es_CL.dic"),
        )
    })
    .as_ref()
}

fn en() -> Option<&'static Dictionary> {
    EN.get_or_init(|| {
        parse(
            "en_US",
            include_str!("../assets/dictionaries/en/en_US.aff"),
            include_str!("../assets/dictionaries/en/en_US.dic"),
        )
    })
    .as_ref()
}

/// Parses both dictionaries on a background thread.
pub fn warm_up() {
    if let Err(e) = std::thread::Builder::new()
        .name("spelling-load".into())
        .spawn(|| {
            es();
            en();
        })
    {
        warn!("Could not start loading the spelling dictionaries: {e}");
    }
}

/// The loaded dictionaries for a profile language: its own, or both for
/// "auto" (a word is right when either accepts it). Never waits for a load.
fn ready(language: &str) -> Vec<&'static Dictionary> {
    let cells: &[&OnceLock<Option<Dictionary>>] =
        match language.split(['-', '_']).next().unwrap_or(language) {
            "es" => &[&ES],
            "en" => &[&EN],
            _ => &[&ES, &EN],
        };
    cells
        .iter()
        .filter_map(|c| c.get().and_then(Option::as_ref))
        .collect()
}

/// Byte ranges of the words in `text`: runs of letters, with an apostrophe
/// inside a word kept ("don't").
fn words(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let inner_apostrophe = (c == '\'' || c == '’')
            && start.is_some()
            && chars.peek().is_some_and(|(_, n)| n.is_alphabetic());
        if c.is_alphabetic() || inner_apostrophe {
            start.get_or_insert(i);
        } else if let Some(s) = start.take() {
            out.push(s..i);
        }
    }
    if let Some(s) = start {
        out.push(s..text.len());
    }
    out
}

/// Words left alone: single letters and all-capital words (acronyms such as
/// "TAC", Roman numerals such as "IV").
fn skipped(word: &str) -> bool {
    word.chars().count() < 2 || !word.chars().any(char::is_lowercase)
}

/// A spell checker for one profile: its language's dictionaries plus words
/// known to be right (personal dictionary, profile vocabulary, packs).
pub struct Speller {
    dicts: Vec<&'static Dictionary>,
    /// Lowercase, for checking.
    known: HashSet<String>,
    /// As written, for suggesting.
    words: Vec<String>,
}

impl Speller {
    /// `known` may hold phrases ("tomografía computada"): each word counts.
    pub fn new<'a>(language: &str, known: impl IntoIterator<Item = &'a str>) -> Speller {
        Speller::with(ready(language), known)
    }

    fn with<'a>(
        dicts: Vec<&'static Dictionary>,
        known: impl IntoIterator<Item = &'a str>,
    ) -> Speller {
        let mut seen = HashSet::new();
        let words: Vec<String> = known
            .into_iter()
            .flat_map(|phrase| words(phrase).into_iter().map(move |r| &phrase[r]))
            .filter(|w| seen.insert(w.to_lowercase()))
            .map(str::to_string)
            .collect();
        Speller {
            dicts,
            known: seen,
            words,
        }
    }

    /// Whether a dictionary is loaded (otherwise nothing is reported).
    pub fn is_ready(&self) -> bool {
        !self.dicts.is_empty()
    }

    fn accepts(&self, word: &str) -> bool {
        skipped(word)
            || self.known.contains(&word.to_lowercase())
            || self.dicts.iter().any(|d| d.check(word))
    }

    /// Byte ranges of the misspelled words of `text`, at most `limit`.
    pub fn misspelled(&self, text: &str, limit: usize) -> Vec<Range<usize>> {
        if !self.is_ready() {
            return Vec::new();
        }
        words(text)
            .into_iter()
            .filter(|r| !self.accepts(&text[r.clone()]))
            .take(limit)
            .collect()
    }

    /// Known terms close to `word` (a missing accent, a typo), closest
    /// first, with `word`'s leading capital. Fast enough for the UI thread.
    pub fn suggest_known(&self, word: &str) -> Vec<String> {
        let target = fold(word);
        let limit = (target.chars().count() / 5).max(1);
        let mut near: Vec<(usize, &String)> = self
            .words
            .iter()
            .filter(|w| w.chars().count().abs_diff(target.chars().count()) <= limit)
            .map(|w| (strsim::levenshtein(&target, &fold(w)), w))
            .filter(|(d, _)| *d <= limit)
            .collect();
        near.sort_by_key(|(d, _)| *d);
        let capital = word.chars().next().is_some_and(char::is_uppercase);
        near.into_iter()
            .take(SUGGESTIONS)
            .map(|(_, w)| if capital { capitalized(w) } else { w.clone() })
            .collect()
    }

    /// The dictionaries, for [`suggest_in`] on another thread.
    pub fn dictionaries(&self) -> Vec<&'static Dictionary> {
        self.dicts.clone()
    }
}

/// Dictionary replacements for `word`, best first. Slow (up to seconds for
/// long words in a debug build): keep it off the UI thread.
pub fn suggest_in(dicts: &[&Dictionary], word: &str) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for d in dicts {
        // `suggest` clears its output.
        let mut found = Vec::new();
        d.suggest(word, &mut found);
        all.extend(found);
    }
    // A missing accent is the likeliest slip: put those fixes first.
    let target = fold(word);
    all.sort_by_key(|s| fold(s) != target);
    let mut out = Vec::new();
    merge(&mut out, all);
    out
}

/// Appends the suggestions of `more` that `out` lacks, up to the limit.
pub fn merge(out: &mut Vec<String>, more: Vec<String>) {
    for s in more {
        if out.len() >= SUGGESTIONS {
            break;
        }
        if !out.contains(&s) {
            out.push(s);
        }
    }
}

/// Lowercase without accents, so "colecistectomia" meets "colecistectomía".
fn fold(word: &str) -> String {
    word.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            c => c,
        })
        .collect()
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Words of a personal dictionary file: one per line, blanks skipped.
pub fn parse_personal(contents: &str) -> Vec<String> {
    contents
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_split_on_non_letters_and_keep_inner_apostrophes() {
        let text = "Ecografía: BI-RADS 4, don't  ñandú";
        let got: Vec<&str> = words(text).into_iter().map(|r| &text[r]).collect();
        assert_eq!(got, ["Ecografía", "BI", "RADS", "don't", "ñandú"]);
    }

    #[test]
    fn spanish_dictionary_flags_typos_but_not_known_terms() {
        let dict = es().expect("bundled es_CL parses");
        let s = Speller::with(vec![dict], ["colangiorresonancia", "Medict"]);
        let text = "Paciente con dolor abdominal, se solicita colangiorresonancia y \
                    ecotomografia en Medict. Hígado de tamaño normall. TAC sin hallazgos.";
        let bad: Vec<&str> = s
            .misspelled(text, 10)
            .into_iter()
            .map(|r| &text[r])
            .collect();
        assert_eq!(bad, ["ecotomografia", "normall"]);
        assert!(suggest_in(&s.dictionaries(), "normall")
            .iter()
            .any(|w| w == "normal"));
        assert_eq!(suggest_in(&s.dictionaries(), "Higado")[0], "Hígado");
        // Known terms catch what the general dictionary cannot.
        let pack = medict_core::text::packs::terms(medict_core::text::packs::MEDICAL, "es");
        let s = Speller::with(vec![dict], pack);
        assert_eq!(s.suggest_known("colecistectomia")[0], "colecistectomía");
        assert_eq!(s.suggest_known("Colecistectomia")[0], "Colecistectomía");
        let mut merged = s.suggest_known("colecistectomia");
        merge(&mut merged, vec!["colecistectomía".into(), "otra".into()]);
        assert_eq!(merged, ["colecistectomía", "otra"]);
    }

    #[test]
    fn english_dictionary_and_auto_language() {
        let dict = en().expect("bundled en_US parses");
        let text = "The patient has hepatomegaly and a smal cyst.";
        let bad = |s: &Speller| -> Vec<String> {
            s.misspelled(text, 10)
                .into_iter()
                .map(|r| text[r].to_string())
                .collect()
        };
        // The general dictionary lacks medical terms; the packs supply them.
        assert_eq!(
            bad(&Speller::with(vec![dict], [])),
            ["hepatomegaly", "smal"]
        );
        let pack = medict_core::text::packs::terms(medict_core::text::packs::RADIOLOGY, "en");
        assert_eq!(bad(&Speller::with(vec![dict], pack)), ["smal"]);
        // Nothing is reported while no dictionary is loaded.
        assert!(Speller::with(Vec::new(), [])
            .misspelled("zzzq", 10)
            .is_empty());
    }

    #[test]
    fn personal_dictionary_lines() {
        assert_eq!(parse_personal("uno\n\n  dos \r\n"), ["uno", "dos"]);
    }
}
