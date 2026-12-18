//! Spanish radiology notation: adjacent spinal levels and RADS categories,
//! spelled out ("ele cinco ese uno") or as the model writes them ("L5S1",
//! "birads 4A"). Never infer a category or a non-adjacent level.

use std::borrow::Cow;
use std::ops::RangeInclusive;

const NUMBERS: [&str; 13] = [
    "cero", "uno", "dos", "tres", "cuatro", "cinco", "seis", "siete", "ocho", "nueve", "diez",
    "once", "doce",
];

/// Spine segments in order: letter, spoken name, number of levels.
const SPINE: [(char, &str, usize); 4] = [
    ('C', "ce", 7),
    ('T', "te", 12),
    ('L', "ele", 5),
    ('S', "ese", 1),
];

/// Spoken key, notation and valid categories.
const SYSTEMS: [(&str, &str, RangeInclusive<usize>); 4] = [
    ("birads", "BI-RADS", 0..=6),
    ("tirads", "TI-RADS", 1..=5),
    ("pirads", "PI-RADS", 1..=5),
    ("lirads", "LI-RADS", 1..=5),
];

struct Word<'a> {
    /// The word without trailing punctuation.
    bare: &'a str,
    start: usize,
    /// End of `bare` in the text.
    end: usize,
    punct: bool,
}

enum Step<'a> {
    Word(&'a Word<'a>),
    /// The text ends here; a later fragment may continue the form.
    End,
    /// Punctuation or a line break ends the form.
    Blocked,
}

enum Match {
    No,
    Pending,
    /// Words consumed and the notation that replaces them.
    Found(usize, String),
}

struct Scan<'a> {
    text: &'a str,
    words: Vec<Word<'a>>,
    /// Nothing follows this text, so nothing past its end is pending.
    last: bool,
}

fn step<'a>(scan: &'a Scan<'a>, i: usize) -> Step<'a> {
    let (text, words) = (scan.text, &scan.words);
    let Some(word) = words.get(i) else {
        return if scan.last { Step::Blocked } else { Step::End };
    };
    let prev = &words[i - 1];
    if prev.punct || text[prev.end..word.start].contains(['\n', '\r']) {
        Step::Blocked
    } else {
        Step::Word(word)
    }
}

fn number(word: &str) -> Option<usize> {
    if !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) {
        return word.parse().ok();
    }
    NUMBERS.iter().position(|n| word.eq_ignore_ascii_case(n))
}

/// A level as (segment, number), from its spoken name or its letter.
fn level(segment: &str, n: usize) -> Option<(usize, usize)> {
    let at = SPINE.iter().position(|&(letter, name, _)| {
        segment.eq_ignore_ascii_case(name)
            || (segment.len() == 1 && segment.eq_ignore_ascii_case(letter.encode_utf8(&mut [0; 4])))
    })?;
    (1..=SPINE[at].2).contains(&n).then_some((at, n))
}

fn pair(a: (usize, usize), b: (usize, usize)) -> Option<String> {
    let adjacent =
        (a.0 == b.0 && b.1 == a.1 + 1) || (b.0 == a.0 + 1 && b.1 == 1 && a.1 == SPINE[a.0].2);
    adjacent.then(|| format!("{}{}-{}{}", SPINE[a.0].0, a.1, SPINE[b.0].0, b.1))
}

/// A leading "L5" or "CE5" and what follows it.
fn attached(s: &str) -> Option<((usize, usize), &str)> {
    let digits = s.find(|c: char| c.is_ascii_digit())?;
    let rest = &s[digits..];
    let len = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let found = level(&s[..digits], rest[..len].parse().ok()?)?;
    Some((found, &rest[len..]))
}

/// Both levels in one word: "L5S1", "L5-S1", "CE5CE6".
fn compact(word: &str) -> Option<String> {
    let (a, rest) = attached(word)?;
    let (b, rest) = attached(rest.strip_prefix('-').unwrap_or(rest))?;
    if rest.is_empty() {
        pair(a, b)
    } else {
        None
    }
}

/// "ele cinco" at `i`: the level and the words it took.
fn spoken(scan: &Scan, i: usize) -> Result<Option<(usize, usize)>, ()> {
    match step(scan, i + 1) {
        Step::End => Err(()),
        Step::Blocked => Ok(None),
        Step::Word(n) => Ok(number(n.bare).and_then(|n| level(scan.words[i].bare, n))),
    }
}

fn levels(scan: &Scan, i: usize) -> Match {
    let first = scan.words[i].bare;
    if let Some(notation) = compact(first) {
        return Match::Found(1, notation);
    }
    // "ese" is the last segment and a common word: it never starts a pair.
    if first.len() < 2 || first.eq_ignore_ascii_case("ese") || level(first, 1).is_none() {
        return Match::No;
    }
    let a = match spoken(scan, i) {
        Err(()) => return Match::Pending,
        Ok(None) => return Match::No,
        Ok(Some(a)) => a,
    };
    let second = match step(scan, i + 2) {
        Step::End => return Match::Pending,
        Step::Blocked => return Match::No,
        Step::Word(second) => second,
    };
    if second.bare.len() < 2 || level(second.bare, 1).is_none() {
        return Match::No;
    }
    match spoken(scan, i + 2) {
        Err(()) => Match::Pending,
        Ok(b) => match b.and_then(|b| pair(a, b)) {
            Some(notation) => Match::Found(4, notation),
            None => Match::No,
        },
    }
}

fn rads(scan: &Scan, i: usize) -> Match {
    let key = scan.words[i].bare.replace('-', "").to_ascii_lowercase();
    let Some((_, name, range)) = SYSTEMS.iter().find(|(k, ..)| *k == key) else {
        return Match::No;
    };
    let category = match step(scan, i + 1) {
        Step::End => return Match::Pending,
        Step::Blocked => return Match::No,
        Step::Word(w) => w,
    };
    let bare = category.bare;
    if *name == "LI-RADS" && (bare.eq_ignore_ascii_case("eme") || bare.eq_ignore_ascii_case("m")) {
        return Match::Found(2, format!("{name} M"));
    }
    // "4a" as one word.
    let (figure, suffix) = match bare.char_indices().next_back() {
        Some((at, c))
            if at > 0
                && c.is_ascii_alphabetic()
                && number(&bare[..at]).is_some()
                && bare.as_bytes()[0].is_ascii_digit() =>
        {
            (&bare[..at], Some(c.to_ascii_uppercase()))
        }
        _ => (bare, None),
    };
    let Some(n) = number(figure).filter(|n| range.contains(n)) else {
        return Match::No;
    };
    let subdivided = *name == "BI-RADS" && n == 4;
    if let Some(letter) = suffix {
        return if subdivided && matches!(letter, 'A' | 'B' | 'C') {
            Match::Found(2, format!("{name} 4{letter}"))
        } else {
            Match::No
        };
    }
    let plain = Match::Found(2, format!("{name} {n}"));
    if !subdivided {
        return plain;
    }
    let letter = match step(scan, i + 2) {
        Step::End => return Match::Pending,
        Step::Blocked => return plain,
        Step::Word(w) => w,
    };
    match letter.bare.to_ascii_lowercase().as_str() {
        "be" | "b" => Match::Found(3, format!("{name} 4B")),
        "ce" | "c" => Match::Found(3, format!("{name} 4C")),
        // A standalone "a" may introduce the next phrase ("a los ...").
        "a" => match step(scan, i + 3) {
            Step::End if !letter.punct => Match::Pending,
            Step::Word(w)
                if !w.bare.eq_ignore_ascii_case("punto")
                    && !w.bare.eq_ignore_ascii_case("coma") =>
            {
                plain
            }
            _ => Match::Found(3, format!("{name} 4A")),
        },
        _ => plain,
    }
}

pub(super) fn normalize(text: &str, final_chunk: bool) -> Cow<'_, str> {
    let words = text
        .split_whitespace()
        .map(|word| {
            let bare = word.trim_end_matches(['.', ',', ';', ':']);
            let start = word.as_ptr() as usize - text.as_ptr() as usize;
            Word {
                bare,
                start,
                end: start + bare.len(),
                punct: bare.len() != word.len(),
            }
        })
        .collect();
    let scan = Scan {
        text,
        words,
        last: final_chunk,
    };
    let mut out = String::new();
    let mut copied = 0;
    let mut i = 0;
    while let Some(word) = scan.words.get(i) {
        let found = match levels(&scan, i) {
            Match::No => rads(&scan, i),
            found => found,
        };
        match found {
            Match::No => i += 1,
            Match::Pending => {
                out.push_str(&text[copied..word.start]);
                return Cow::Owned(out);
            }
            Match::Found(used, notation) => {
                out.push_str(&text[copied..word.start]);
                out.push_str(&notation);
                copied = scan.words[i + used - 1].end;
                i += used;
            }
        }
    }
    if copied == 0 {
        Cow::Borrowed(text)
    } else {
        out.push_str(&text[copied..]);
        Cow::Owned(out)
    }
}
