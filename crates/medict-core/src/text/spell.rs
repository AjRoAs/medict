//! Numbers written as words ("120/80" -> "ciento veinte sobre ochenta"), the
//! opposite of [`super::numbers`].
//!
//! Only plain quantities: dates, times, codes ("L5", "12/05/2024", "007") and
//! anything else glued to a figure stay as they are. So does a number whose
//! gender depends on a noun this module does not know ("21 semanas").

use super::{LangRules, Unit};

#[derive(Clone, Copy, PartialEq)]
enum Form {
    /// On its own: "veintiuno".
    Alone,
    /// Before a masculine noun: "veintiún".
    Masculine,
    /// Before a feminine noun: "veintiuna".
    Feminine,
}

/// The largest number spelled out.
const MAX: u32 = 999_999;

fn es(n: u32, form: Form) -> String {
    const LOW: [&str; 30] = [
        "cero",
        "uno",
        "dos",
        "tres",
        "cuatro",
        "cinco",
        "seis",
        "siete",
        "ocho",
        "nueve",
        "diez",
        "once",
        "doce",
        "trece",
        "catorce",
        "quince",
        "dieciséis",
        "diecisiete",
        "dieciocho",
        "diecinueve",
        "veinte",
        "veintiuno",
        "veintidós",
        "veintitrés",
        "veinticuatro",
        "veinticinco",
        "veintiséis",
        "veintisiete",
        "veintiocho",
        "veintinueve",
    ];
    const TENS: [&str; 7] = [
        "treinta",
        "cuarenta",
        "cincuenta",
        "sesenta",
        "setenta",
        "ochenta",
        "noventa",
    ];
    const HUNDREDS: [&str; 9] = [
        "ciento",
        "doscientos",
        "trescientos",
        "cuatrocientos",
        "quinientos",
        "seiscientos",
        "setecientos",
        "ochocientos",
        "novecientos",
    ];
    match n {
        1 if form == Form::Masculine => "un".into(),
        1 if form == Form::Feminine => "una".into(),
        21 if form == Form::Masculine => "veintiún".into(),
        21 if form == Form::Feminine => "veintiuna".into(),
        0..=29 => LOW[n as usize].into(),
        30..=99 => {
            let tens = TENS[(n / 10 - 3) as usize];
            match n % 10 {
                0 => tens.into(),
                unit => format!("{tens} y {}", es(unit, form)),
            }
        }
        100 => "cien".into(),
        101..=999 => {
            let mut hundreds = HUNDREDS[(n / 100 - 1) as usize].to_string();
            if form == Form::Feminine && n >= 200 {
                hundreds = hundreds.replace("tos", "tas");
            }
            match n % 100 {
                0 => hundreds,
                rest => format!("{hundreds} {}", es(rest, form)),
            }
        }
        _ => {
            // "veintiún mil", but "doscientas mil unidades".
            let before = if form == Form::Feminine {
                form
            } else {
                Form::Masculine
            };
            let thousands = match n / 1000 {
                1 => "mil".to_string(),
                k => format!("{} mil", es(k, before)),
            };
            match n % 1000 {
                0 => thousands,
                rest => format!("{thousands} {}", es(rest, form)),
            }
        }
    }
}

fn en(n: u32) -> String {
    const LOW: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let join = |head: String, rest: u32| match rest {
        0 => head,
        rest => format!("{head} {}", en(rest)),
    };
    match n {
        0..=19 => LOW[n as usize].into(),
        20..=99 => {
            let tens = TENS[(n / 10 - 2) as usize];
            match n % 10 {
                0 => tens.into(),
                unit => format!("{tens}-{}", en(unit)),
            }
        }
        100..=999 => join(format!("{} hundred", en(n / 100)), n % 100),
        _ => join(format!("{} thousand", en(n / 1000)), n % 1000),
    }
}

fn spell(n: u32, form: Form, rules: &LangRules) -> String {
    if rules.lang == "es" {
        es(n, form)
    } else {
        en(n)
    }
}

/// What a figure says.
enum Figure {
    Whole(u32),
    /// The decimals as written: "05" is read "cero cinco".
    Decimal(u32, String),
    Ratio(u32, u32),
}

/// A number without leading zeros, up to [`MAX`].
fn whole(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse().ok().filter(|n| *n <= MAX)
}

/// `s` with its thousands grouped by `mark` ("12.500").
fn grouped(s: &str, mark: char) -> Option<u32> {
    let mut groups = s.split(mark);
    let first = groups.next()?;
    let rest: Vec<&str> = groups.collect();
    let ok = (1..=3).contains(&first.len())
        && !rest.is_empty()
        && rest
            .iter()
            .all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()));
    whole(first).filter(|n| ok && *n > 0)?;
    whole(&s.replace(mark, ""))
}

fn figure(s: &str, rules: &LangRules) -> Option<Figure> {
    if let Some(n) = whole(s) {
        return Some(Figure::Whole(n));
    }
    if let Some((a, b)) = s.split_once('/') {
        // A pressure; "10/05" is as likely a date.
        let (a, b) = (whole(a)?, whole(b)?);
        return ((50..=300).contains(&a) && (20..a).contains(&b)).then_some(Figure::Ratio(a, b));
    }
    let thousands = if rules.decimal_separator == ',' {
        '.'
    } else {
        ','
    };
    if let Some(n) = grouped(s, thousands) {
        return Some(Figure::Whole(n));
    }
    let (a, b) = s.split_once(['.', ','])?;
    let decimals = (1..=3).contains(&b.len()) && b.bytes().all(|c| c.is_ascii_digit());
    decimals.then_some(Figure::Decimal(whole(a)?, b.to_string()))
}

/// The unit whose symbol is `s`.
fn unit<'a>(s: &str, rules: &'a LangRules) -> Option<&'a Unit> {
    rules.units.iter().find(|u| u.symbol == s)
}

/// Whether `word` starts a spoken unit ("miligramos").
fn spoken_unit<'a>(word: &str, rules: &'a LangRules) -> Option<&'a Unit> {
    let word = word.to_lowercase();
    rules.units.iter().find(|u| {
        u.phrases
            .iter()
            .any(|p| p.split_whitespace().next() == Some(word.as_str()))
    })
}

/// Splits the signs around `word`: ("(", "5", "),").
fn peel(word: &str) -> (&str, &str, &str) {
    let core = word.trim_start_matches(['(', '¿', '¡', '"', '«']);
    let head = &word[..word.len() - core.len()];
    let body = core.trim_end_matches(['.', ',', ';', ':', '?', '!', ')', '"', '»']);
    (head, body, &core[body.len()..])
}

/// A whole number that reads differently before a masculine and a feminine
/// noun.
fn gendered(n: u32, rules: &LangRules) -> bool {
    rules.lang == "es" && es(n, Form::Masculine) != es(n, Form::Feminine)
}

fn spell_line(line: &str, rules: &LangRules) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let (head, body, mut tail) = peel(words[i]);
        // "98%" and "5mg" carry their unit.
        let digits = body
            .rfind(|c: char| c.is_ascii_digit())
            .map_or(0, |at| at + 1);
        let (number, glued) = body.split_at(digits);
        let mut symbol = unit(glued, rules);
        let Some(value) = figure(number, rules).filter(|_| glued.is_empty() || symbol.is_some())
        else {
            out.push(words[i].to_string());
            i += 1;
            continue;
        };
        let mut used = 1;
        let mut noun = None;
        if glued.is_empty() && tail.is_empty() {
            if let Some(next) = words.get(i + 1) {
                let (before, core, after) = peel(next);
                if before.is_empty() {
                    if let Some(u) = unit(core, rules) {
                        symbol = Some(u);
                        tail = after;
                        used = 2;
                    } else if core.starts_with(char::is_alphabetic) {
                        noun = Some(core);
                    }
                }
            }
        }
        let known = symbol.or_else(|| spoken_unit(noun?, rules));
        let form = match known {
            Some(u) if u.symbol == "%" => Form::Alone,
            Some(u) if u.feminine => Form::Feminine,
            Some(_) => Form::Masculine,
            None => Form::Alone,
        };
        let text = match &value {
            Figure::Whole(n) if known.is_none() && noun.is_some() && gendered(*n, rules) => {
                out.push(words[i].to_string());
                i += 1;
                continue;
            }
            Figure::Whole(n) => spell(*n, form, rules),
            Figure::Decimal(n, decimals) => {
                let value = decimals.trim_start_matches('0');
                let mut said = vec![spell(*n, Form::Alone, rules), rules.numbers.decimal.clone()];
                said.extend((value.len()..decimals.len()).map(|_| spell(0, form, rules)));
                if let Ok(n) = value.parse() {
                    said.push(spell(n, form, rules));
                }
                said.join(" ")
            }
            Figure::Ratio(a, b) => format!(
                "{} {} {}",
                spell(*a, Form::Alone, rules),
                rules.numbers.ratio,
                spell(*b, form, rules)
            ),
        };
        let phrase = symbol.map(|u| match value {
            Figure::Whole(1) => format!(" {}", u.singular),
            _ => format!(" {}", u.phrases[0]),
        });
        out.push(format!("{head}{text}{}{tail}", phrase.unwrap_or_default()));
        i += used;
    }
    out.join(" ")
}

/// Writes the figures of `text` as words.
pub fn apply(text: &str, rules: &LangRules) -> String {
    text.split('\n')
        .map(|line| spell_line(line, rules))
        .collect::<Vec<_>>()
        .join("\n")
}
