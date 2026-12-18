//! Built-in vocabulary packs a profile can turn on (medicine, radiology).
//!
//! The terms are hand-curated: words speech models tend to misspell
//! (eponyms, drugs, anatomy, imaging findings), most valuable first, because
//! a model's prompt budget keeps only the head of the list. Packs bias the
//! engine. Spanish radiology also enables exact notation rules. Pack
//! terms never feed the fuzzy word correction, whose phonetic
//! matching would turn everyday words into look-alike medical terms.

/// General medicine.
pub const MEDICAL: &str = "medical";
/// Radiology and imaging reports.
pub const RADIOLOGY: &str = "radiology";
/// Every pack id, in display order.
pub const PACK_IDS: &[&str] = &[MEDICAL, RADIOLOGY];

fn source(id: &str, language: &str) -> &'static str {
    match (id, language) {
        (MEDICAL, "es") => include_str!("packs/medical.es.txt"),
        (MEDICAL, "en") => include_str!("packs/medical.en.txt"),
        (RADIOLOGY, "es") => include_str!("packs/radiology.es.txt"),
        (RADIOLOGY, "en") => include_str!("packs/radiology.en.txt"),
        _ => "",
    }
}

/// The languages a profile language reads packs in: its own when a pack
/// exists for it, both otherwise ("auto").
fn pack_languages(language: &str) -> &'static [&'static str] {
    match language.split(['-', '_']).next().unwrap_or(language) {
        "es" => &["es"],
        "en" => &["en"],
        _ => &["es", "en"],
    }
}

/// The terms of pack `id` for a profile in `language`, in priority order.
/// Blank lines and `#` comments in the lists are skipped; unknown ids give
/// nothing.
pub fn terms(id: &str, language: &str) -> Vec<&'static str> {
    pack_languages(language)
        .iter()
        .flat_map(|lang| source(id, lang).lines())
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_pack_has_unique_terms_in_both_languages() {
        for id in PACK_IDS {
            for lang in ["es", "en"] {
                let list = terms(id, lang);
                assert!(list.len() >= 100, "{id}.{lang} has {} terms", list.len());
                let mut seen = HashSet::new();
                for t in &list {
                    assert!(seen.insert(t.to_lowercase()), "{id}.{lang}: '{t}' twice");
                }
            }
        }
    }

    #[test]
    fn auto_reads_both_languages_and_unknown_ids_are_empty() {
        let es = terms(MEDICAL, "es").len();
        let en = terms(MEDICAL, "en").len();
        assert_eq!(terms(MEDICAL, "auto").len(), es + en);
        assert_eq!(terms(MEDICAL, "es-CL").len(), es);
        assert_eq!(terms("nope", "es").len(), 0);
    }
}
