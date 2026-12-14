//! First-run wizard logic without any Slint types: the step state machine
//! and the choice of the recommended model.

use medict_core::models::model::ModelInfo;

/// The wizard's four steps, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Permissions,
    Model,
    Test,
}

/// What the wizard knows that decides whether "Next" is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Facts {
    /// A model is selected in the settings.
    pub model_selected: bool,
}

impl Step {
    pub const COUNT: usize = 4;

    pub fn index(self) -> i32 {
        match self {
            Step::Welcome => 0,
            Step::Permissions => 1,
            Step::Model => 2,
            Step::Test => 3,
        }
    }

    pub fn from_index(i: i32) -> Step {
        match i {
            1 => Step::Permissions,
            2 => Step::Model,
            3 => Step::Test,
            _ => Step::Welcome,
        }
    }

    /// The step after this one; `None` after the last (the wizard finishes).
    pub fn next(self) -> Option<Step> {
        match self {
            Step::Welcome => Some(Step::Permissions),
            Step::Permissions => Some(Step::Model),
            Step::Model => Some(Step::Test),
            Step::Test => None,
        }
    }

    /// The step before this one; the first has none.
    pub fn back(self) -> Option<Step> {
        match self {
            Step::Welcome => None,
            Step::Permissions => Some(Step::Welcome),
            Step::Model => Some(Step::Permissions),
            Step::Test => Some(Step::Model),
        }
    }

    pub fn is_last(self) -> bool {
        self.next().is_none()
    }

    /// Whether "Next" (or "Finish" on the last step) is enabled. Permissions
    /// never block: the user may decline them, and dictation then reports the
    /// problem itself. The model step needs a selected model, since without
    /// one the app would start the wizard again and could not dictate.
    pub fn can_next(self, facts: Facts) -> bool {
        match self {
            Step::Model => facts.model_selected,
            Step::Welcome | Step::Permissions | Step::Test => true,
        }
    }
}

/// How many alternatives the model step lists besides the recommendation.
const MAX_ALTERNATIVES: usize = 4;

/// The wizard's model suggestion for a language.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Recommendation {
    pub primary: Option<String>,
    pub alternatives: Vec<String>,
}

/// `es-MX` -> `es`.
fn base(language: &str) -> &str {
    language.split(['-', '_']).next().unwrap_or(language).trim()
}

fn supports(model: &ModelInfo, language: &str) -> bool {
    let want = base(language);
    want.is_empty()
        || want.eq_ignore_ascii_case("auto")
        || model
            .supported_languages
            .iter()
            .any(|l| base(l).eq_ignore_ascii_case(want))
}

/// Recommends a model for the profile language, from the catalog's own
/// curation (`ModelInfo::is_recommended`, the small onboarding set):
///
/// 1. the recommended models that transcribe `language` (for Spanish that is
///    only the multilingual ones: the English-only ones don't list `es`);
///    if none does, every other catalog model that transcribes it; and if
///    still none, every catalog model;
/// 2. the first-run pick is the smallest of them (fastest to download and to
///    run), ties going to the more accurate one and then to the catalog's
///    order;
/// 3. the alternatives are the rest of that list in the catalog's order.
///
/// Custom (user-provided) models are never suggested.
pub fn recommend(models: &[ModelInfo], language: &str) -> Recommendation {
    let usable: Vec<&ModelInfo> = models.iter().filter(|m| !m.is_custom).collect();
    let tiers = [
        usable
            .iter()
            .copied()
            .filter(|m| m.is_recommended && supports(m, language))
            .collect::<Vec<_>>(),
        usable
            .iter()
            .copied()
            .filter(|m| supports(m, language))
            .collect(),
        usable.clone(),
    ];
    let Some(tier) = tiers.into_iter().find(|t| !t.is_empty()) else {
        return Recommendation::default();
    };
    let mut best = tier[0];
    for m in &tier[1..] {
        let better = m.size_mb < best.size_mb
            || (m.size_mb == best.size_mb && m.accuracy_score > best.accuracy_score);
        if better {
            best = m;
        }
    }
    Recommendation {
        primary: Some(best.id.clone()),
        alternatives: tier
            .iter()
            .filter(|m| m.id != best.id)
            .take(MAX_ALTERNATIVES)
            .map(|m| m.id.clone())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medict_core::models::model::ModelSource;

    fn model(id: &str, size_mb: u64, recommended: bool, languages: &[&str]) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            filename: String::new(),
            source: ModelSource::Local,
            size_mb,
            is_downloaded: false,
            is_downloading: false,
            partial_size: 0,
            accuracy_score: 0.5,
            speed_score: 0.5,
            supports_translation: false,
            is_recommended: recommended,
            supported_languages: languages.iter().map(|l| l.to_string()).collect(),
            supports_language_selection: true,
            is_custom: false,
            supports_streaming: false,
            supports_language_detection: false,
            family: String::new(),
        }
    }

    #[test]
    fn steps_run_in_order_and_stop_at_the_ends() {
        let mut step = Step::Welcome;
        let mut seen = vec![step];
        while let Some(next) = step.next() {
            assert_eq!(next.back(), Some(step));
            step = next;
            seen.push(step);
        }
        assert_eq!(
            seen,
            [Step::Welcome, Step::Permissions, Step::Model, Step::Test]
        );
        assert_eq!(seen.len(), Step::COUNT);
        assert!(step.is_last());
        assert_eq!(Step::Welcome.back(), None);
        for s in seen {
            assert_eq!(Step::from_index(s.index()), s);
        }
        assert_eq!(Step::from_index(99), Step::Welcome);
    }

    #[test]
    fn next_is_enabled_by_the_step_and_what_is_known() {
        let none = Facts::default();
        let some = Facts {
            model_selected: true,
        };
        assert!(Step::Welcome.can_next(none));
        assert!(Step::Permissions.can_next(none));
        assert!(!Step::Model.can_next(none));
        assert!(Step::Model.can_next(some));
        assert!(Step::Test.can_next(none));
    }

    #[test]
    fn spanish_gets_the_smallest_recommended_multilingual_model() {
        let models = vec![
            model("en-only", 700, true, &["en"]),
            model("big-multi", 2400, true, &["es", "en"]),
            model("small-multi", 218, true, &["es", "en", "fr"]),
            model("tiny-not-recommended", 30, false, &["es"]),
        ];
        let r = recommend(&models, "es");
        assert_eq!(r.primary.as_deref(), Some("small-multi"));
        assert_eq!(r.alternatives, ["big-multi"]);
    }

    #[test]
    fn english_accepts_english_only_models_and_regional_codes() {
        let models = vec![
            model("en-only", 700, true, &["en-US"]),
            model("multi", 800, true, &["es", "en"]),
        ];
        let r = recommend(&models, "en");
        assert_eq!(r.primary.as_deref(), Some("en-only"));
        assert_eq!(r.alternatives, ["multi"]);
        assert_eq!(
            recommend(&models, "es-MX").primary.as_deref(),
            Some("multi")
        );
    }

    #[test]
    fn equal_sizes_go_to_the_more_accurate_model() {
        let mut a = model("a", 300, true, &["es"]);
        let mut b = model("b", 300, true, &["es"]);
        a.accuracy_score = 0.4;
        b.accuracy_score = 0.9;
        assert_eq!(
            recommend(&[a, b], "es").primary.as_deref(),
            Some("b"),
            "ties go to accuracy"
        );
    }

    #[test]
    fn falls_back_when_no_recommended_model_fits() {
        let models = vec![
            model("rec-en", 100, true, &["en"]),
            model("plain-es-big", 900, false, &["es"]),
            model("plain-es-small", 90, false, &["es"]),
        ];
        let r = recommend(&models, "es");
        assert_eq!(r.primary.as_deref(), Some("plain-es-small"));
        assert_eq!(r.alternatives, ["plain-es-big"]);
        // Nothing supports Klingon: the whole catalog is offered.
        assert_eq!(
            recommend(&models, "tlh").primary.as_deref(),
            Some("plain-es-small")
        );
    }

    #[test]
    fn custom_models_and_empty_catalogs_are_never_recommended() {
        let mut custom = model("mine", 1, true, &["es"]);
        custom.is_custom = true;
        assert_eq!(recommend(&[custom], "es"), Recommendation::default());
        assert_eq!(recommend(&[], "es"), Recommendation::default());
    }

    #[test]
    fn alternatives_are_capped_in_catalog_order() {
        let models: Vec<ModelInfo> = (0..8)
            .map(|i| model(&format!("m{i}"), 100 + i, true, &["es"]))
            .collect();
        let r = recommend(&models, "es");
        assert_eq!(r.primary.as_deref(), Some("m0"));
        assert_eq!(r.alternatives, ["m1", "m2", "m3", "m4"]);
    }
}
