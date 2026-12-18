//! Per-language rule files (`rules/<lang>.toml`), embedded at build time.

use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

/// A spoken punctuation/layout command ("coma", "nueva línea", ...).
#[derive(Debug, Clone, Deserialize)]
pub struct Command {
    pub phrase: String,
    pub output: String,
    /// Also honored in the hybrid punctuation mode (not only in manual mode).
    pub hybrid: bool,
    pub space_before: bool,
    pub space_after: bool,
    pub capitalize_next: bool,
    /// Instead of writing `output`, changes the next word.
    #[serde(default)]
    pub action: Option<WordAction>,
}

/// What an action command ("mayúscula", "romano") does to the next word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WordAction {
    /// First letter upper case.
    Capitalize,
    /// Every letter upper case.
    Uppercase,
    /// Every letter lower case.
    Lowercase,
    /// A number (digits or a number word) as a Roman numeral.
    Roman,
}

/// A measurement unit: spoken phrases (lowercase) and the written symbol.
#[derive(Debug, Clone, Deserialize)]
pub struct Unit {
    /// The first one is the plural the number is read with.
    pub phrases: Vec<String>,
    pub symbol: String,
    /// The phrase after the number one ("miligramo").
    pub singular: String,
    /// The phrase is feminine ("doscientas unidades internacionales").
    #[serde(default)]
    pub feminine: bool,
}

/// Number vocabulary of a language. Word values: 0-9, 10-99 (including
/// compounds such as "veintiuno"), 100-900 for additive hundreds ("ciento",
/// "doscientos"), and 1000 for "mil"/"thousand".
#[derive(Debug, Clone, Deserialize)]
pub struct NumberWords {
    pub words: HashMap<String, u32>,
    /// Multiplicative hundred word ("hundred"), if the language has one.
    #[serde(default)]
    pub hundred_multiplier: Option<String>,
    /// Word between tens and units ("y" in "treinta y siete").
    #[serde(default)]
    pub conjunction: Option<String>,
    /// Decimal word ("coma", "point").
    pub decimal: String,
    /// Ratio word for blood pressure style values ("sobre", "over").
    pub ratio: String,
    /// Words that mean 1 but double as articles: never converted on their own.
    pub indefinite: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LangRules {
    pub lang: String,
    pub decimal_separator: char,
    pub commands: Vec<Command>,
    pub numbers: NumberWords,
    pub units: Vec<Unit>,
}

static ES: OnceLock<LangRules> = OnceLock::new();
static EN: OnceLock<LangRules> = OnceLock::new();

fn load(cell: &'static OnceLock<LangRules>, src: &str) -> &'static LangRules {
    cell.get_or_init(|| toml::from_str(src).expect("built-in rules file must be valid"))
}

impl LangRules {
    /// Built-in rules for a language code (`"es"`, `"en"`, also `"es-MX"`).
    pub fn builtin(lang: &str) -> Option<&'static LangRules> {
        let code = lang.split(['-', '_']).next().unwrap_or("").to_lowercase();
        match code.as_str() {
            "es" => Some(load(&ES, include_str!("../../rules/es.toml"))),
            "en" => Some(load(&EN, include_str!("../../rules/en.toml"))),
            _ => None,
        }
    }
}
