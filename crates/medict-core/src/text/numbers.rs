//! Inverse text normalization of numbers and clinical units.
//!
//! Only unambiguous cases are converted: sequences of two or more number
//! words, a number followed by a unit, decimals ("tres coma cinco") and
//! ratios ("ciento veinte sobre ochenta"). A lone number word such as
//! "cuarenta años" or "un paciente" is left as written.

use super::{LangRules, TextChunk};
use crate::profiles::{DigitKinds, Profile};

/// What to convert, and how decimals are written.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub kinds: DigitKinds,
    pub units: bool,
    /// `None`: the separator of the language.
    pub separator: Option<char>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            kinds: DigitKinds::default(),
            units: true,
            separator: None,
        }
    }
}

impl Options {
    pub fn of(profile: &Profile) -> Options {
        Options {
            kinds: profile.digit_kinds,
            units: profile.units,
            separator: profile.decimal_separator,
        }
    }

    pub(super) fn separator(&self, rules: &LangRules) -> char {
        self.separator.unwrap_or(rules.decimal_separator)
    }
}

struct Tok {
    start: usize,
    end: usize,
    word: bool,
    lower: String,
}

/// Splits into alternating runs of alphabetic (word) and other (gap) chars.
fn tokenize(s: &str) -> Vec<Tok> {
    let mut toks: Vec<Tok> = Vec::new();
    let mut cur: Option<(usize, bool)> = None;
    for (i, c) in s.char_indices() {
        let w = c.is_alphabetic();
        match cur {
            Some((_, kind)) if kind == w => {}
            Some((start, kind)) => {
                toks.push(mk(s, start, i, kind));
                cur = Some((i, w));
            }
            None => cur = Some((i, w)),
        }
    }
    if let Some((start, kind)) = cur {
        toks.push(mk(s, start, s.len(), kind));
    }
    toks
}

fn mk(s: &str, start: usize, end: usize, word: bool) -> Tok {
    Tok {
        start,
        end,
        word,
        lower: if word {
            s[start..end].to_lowercase()
        } else {
            String::new()
        },
    }
}

/// Gap made only of spaces/tabs (a line break ends a number sequence).
fn gap_ws(s: &str, t: &Tok) -> bool {
    let g = &s[t.start..t.end];
    !t.word && !g.is_empty() && g.chars().all(|c| c == ' ' || c == '\t')
}

fn gap_blank(s: &str, t: &Tok) -> bool {
    !t.word && s[t.start..t.end].chars().all(char::is_whitespace)
}

struct Ctx<'a> {
    s: &'a str,
    toks: Vec<Tok>,
    rules: &'a LangRules,
    options: &'a Options,
}

enum W {
    Val(u32),
    HundredMul,
}

struct Num {
    value: u64,
    /// Token index just past the last number word.
    end: usize,
    words: usize,
    lone_indef: bool,
    /// Sequence ends with a tens word plus a conjunction that is the last word.
    dangling_conj: bool,
}

impl<'a> Ctx<'a> {
    /// Next word after word `w`; the gap between must be spaces (or a hyphen
    /// when `hyphen` is set, for "twenty-one").
    fn next_word(&self, w: usize, hyphen: bool) -> Option<usize> {
        let gap = self.toks.get(w + 1)?;
        let ok = gap_ws(self.s, gap) || (hyphen && &self.s[gap.start..gap.end] == "-");
        if ok && self.toks.get(w + 2).is_some_and(|t| t.word) {
            Some(w + 2)
        } else {
            None
        }
    }

    /// Nothing but blank space follows word `w` in the chunk.
    fn blank_after(&self, w: usize) -> bool {
        match self.toks.get(w + 1) {
            None => true,
            Some(g) => gap_blank(self.s, g) && w + 2 >= self.toks.len(),
        }
    }

    fn lower(&self, w: usize) -> &str {
        &self.toks[w].lower
    }

    fn lookup(&self, w: usize) -> Option<W> {
        let nw = &self.rules.numbers;
        let l = self.lower(w);
        if nw.hundred_multiplier.as_deref() == Some(l) {
            return Some(W::HundredMul);
        }
        nw.words.get(l).map(|v| W::Val(*v))
    }

    /// Greedy number parse starting at word `start`.
    fn parse_number(&self, start: usize) -> Option<Num> {
        let nw = &self.rules.numbers;
        let (mut total, mut cur) = (0u64, 0u64);
        let mut pos = start;
        let mut words = 0usize;
        let mut dangling_conj = false;
        let mut last = start;
        while let Some(word) = self.lookup(pos) {
            let ok = match word {
                W::HundredMul => {
                    if (1..=9).contains(&cur) {
                        cur *= 100;
                        true
                    } else {
                        false
                    }
                }
                W::Val(0) => words == 0,
                W::Val(1000) => {
                    if total == 0 {
                        total = cur.max(1) * 1000;
                        cur = 0;
                        true
                    } else {
                        false
                    }
                }
                W::Val(v) if v >= 100 => {
                    if cur == 0 {
                        cur = u64::from(v);
                        true
                    } else {
                        false
                    }
                }
                W::Val(v) if v < 10 => {
                    let r = cur % 100;
                    if r == 0 || (r >= 20 && r % 10 == 0) {
                        cur += u64::from(v);
                        true
                    } else {
                        false
                    }
                }
                W::Val(v) => {
                    if cur % 100 == 0 {
                        cur += u64::from(v);
                        true
                    } else {
                        false
                    }
                }
            };
            if !ok {
                break;
            }
            words += 1;
            last = pos;
            if matches!(word, W::Val(0)) {
                break;
            }
            // Optional conjunction between tens and units ("treinta y siete").
            let mut next = self.next_word(pos, true);
            if let (Some(conj), Some(n)) = (nw.conjunction.as_deref(), next) {
                if self.lower(n) == conj && cur % 100 >= 30 && cur % 10 == 0 {
                    match self.next_word(n, false) {
                        Some(m) if matches!(self.lookup(m), Some(W::Val(1..=9))) => next = Some(m),
                        Some(_) => next = None,
                        None => {
                            dangling_conj = self.blank_after(n);
                            next = None;
                        }
                    }
                }
            }
            match next {
                Some(n) => pos = n,
                None => break,
            }
        }
        if words == 0 {
            return None;
        }
        Some(Num {
            value: total + cur,
            end: last + 1,
            words,
            lone_indef: words == 1 && nw.indefinite.iter().any(|i| *i == self.lower(start)),
            dangling_conj,
        })
    }

    /// Fractional digits after the decimal word at `d`: leading "cero"s keep
    /// their zeros ("tres coma cero cinco" -> 05).
    fn parse_fraction(&self, d: usize) -> Option<(String, usize)> {
        let mut p = self.next_word(d, false)?;
        let mut frac = String::new();
        let mut end = 0;
        while matches!(self.lookup(p), Some(W::Val(0))) {
            frac.push('0');
            end = p + 1;
            match self.next_word(p, false) {
                Some(q) => p = q,
                None => return Some((frac, end)),
            }
        }
        if let Some(n) = self.parse_number(p) {
            frac.push_str(&n.value.to_string());
            return Some((frac, n.end));
        }
        if frac.is_empty() {
            None
        } else {
            Some((frac, end))
        }
    }

    /// Longest unit phrase following word `last`: (symbol, token end).
    fn match_unit(&self, last: usize) -> Option<(&'a str, usize)> {
        self.unit_at(self.next_word(last, false)?)
    }

    /// Longest unit phrase that starts at word `first`.
    fn unit_at(&self, first: usize) -> Option<(&'a str, usize)> {
        if !self.options.units {
            return None;
        }
        let mut best: Option<(&str, usize, usize)> = None;
        for u in &self.rules.units {
            for ph in &u.phrases {
                let mut pos = first;
                let mut n = 0;
                let mut ok = true;
                for pw in ph.split_whitespace() {
                    let at = if n == 0 {
                        Some(first)
                    } else {
                        self.next_word(pos, false)
                    };
                    match at {
                        Some(p) if self.lower(p) == pw => {
                            pos = p;
                            n += 1;
                        }
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && n > 0 && best.is_none_or(|b| n > b.2) {
                    best = Some((u.symbol.as_str(), pos + 1, n));
                }
            }
        }
        best.map(|(s, e, _)| (s, e))
    }

    /// A figure the model wrote itself ("5", "37.2", "120/80") right before
    /// word `w`: its range in the text.
    fn figure_before(&self, w: usize) -> Option<(usize, usize)> {
        let gap = self.toks.get(w.checked_sub(1)?)?;
        let text = &self.s[gap.start..gap.end];
        let figure = text.trim_end_matches([' ', '\t']);
        if gap.word || figure.len() == text.len() {
            return None;
        }
        let from = figure
            .rfind(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | ',' | '/')))
            .map_or(0, |i| {
                i + figure[i..].chars().next().map_or(1, char::len_utf8)
            });
        let body = &figure[from..];
        let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
        // "L5" is not a quantity.
        let glued = from == 0 && w >= 2;
        (digit(body.chars().next()) && digit(body.chars().last()) && !glued)
            .then_some((gap.start + from, gap.start + figure.len()))
    }

    /// The words from `w` to the end of the chunk could still grow into a
    /// longer unit phrase.
    fn unit_could_grow(&self, w: usize) -> bool {
        let mut rest = vec![self.lower(w)];
        let mut p = w;
        while let Some(n) = self.next_word(p, false) {
            rest.push(self.lower(n));
            p = n;
        }
        self.blank_after(p)
            && self.rules.units.iter().flat_map(|u| &u.phrases).any(|ph| {
                let pw: Vec<&str> = ph.split_whitespace().collect();
                pw.len() > rest.len() && pw[..rest.len()] == rest[..]
            })
    }

    /// The words after `last` up to the end of the chunk are an unfinished
    /// unit phrase ("latidos por"): wait for the next chunk.
    fn partial_unit_at_end(&self, last: usize) -> bool {
        let mut rest: Vec<&str> = Vec::new();
        let mut p = last;
        while let Some(n) = self.next_word(p, false) {
            rest.push(self.lower(n));
            p = n;
        }
        if rest.is_empty() || !self.blank_after(p) {
            return false;
        }
        let mut proper = false;
        for u in &self.rules.units {
            for ph in &u.phrases {
                let pw: Vec<&str> = ph.split_whitespace().collect();
                if pw == rest {
                    return false; // a complete unit: convert now
                }
                if pw.len() > rest.len() && pw[..rest.len()] == rest[..] {
                    proper = true;
                }
            }
        }
        proper
    }
}

enum Step {
    Replace(String, usize),
    /// Copy the text as it is up to this token.
    Literal(usize),
    Carry,
    Keep,
}

fn convert_at(cx: &Ctx, i: usize, is_final: bool) -> Step {
    let Some(n) = cx.parse_number(i) else {
        return Step::Keep;
    };
    let rules = cx.rules;
    let mut end = n.end;
    let mut repr = n.value.to_string();
    let mut composite = false;
    if n.dangling_conj && !is_final {
        return Step::Carry;
    }
    if let Some(d) = cx.next_word(end - 1, false) {
        if cx.lower(d) == rules.numbers.decimal {
            match cx.parse_fraction(d) {
                Some((frac, fend)) => {
                    if !cx.options.kinds.decimals {
                        return Step::Literal(fend);
                    }
                    let separator = cx.options.separator(rules);
                    repr = format!("{repr}{separator}{frac}");
                    end = fend;
                    composite = true;
                }
                None if cx.blank_after(d) && !is_final => return Step::Carry,
                None => {}
            }
        } else if cx.lower(d) == rules.numbers.ratio && !n.lone_indef {
            match cx.next_word(d, false).and_then(|y| cx.parse_number(y)) {
                Some(m) if !m.lone_indef => {
                    if !cx.options.kinds.ratios {
                        return Step::Literal(m.end);
                    }
                    repr = format!("{repr}/{}", m.value);
                    end = m.end;
                    composite = true;
                }
                Some(_) => {}
                None if cx.blank_after(d) && !is_final => return Step::Carry,
                None => {}
            }
        }
    }
    // A number that ends the chunk might still grow in the next one.
    if !is_final && cx.blank_after(end - 1) {
        return Step::Carry;
    }
    if composite || !n.lone_indef {
        if !is_final && cx.partial_unit_at_end(end - 1) {
            return Step::Carry;
        }
        if let Some((sym, uend)) = cx.match_unit(end - 1) {
            let s = if sym == "%" {
                format!("{repr}%")
            } else {
                format!("{repr} {sym}")
            };
            return Step::Replace(s, uend);
        }
    }
    if composite || (n.words >= 2 && cx.options.kinds.counts) {
        Step::Replace(repr, end)
    } else if n.words >= 2 {
        Step::Literal(end)
    } else {
        Step::Keep
    }
}

/// `figure` with the separator of its decimals changed to `separator`. Three
/// decimals are left alone: "1.500" is a thousand and a half.
fn with_separator(figure: &str, separator: char) -> String {
    match figure.split_once(['.', ',']) {
        Some((whole, decimals))
            if matches!(decimals.len(), 1 | 2)
                && decimals.bytes().all(|b| b.is_ascii_digit())
                && whole.bytes().all(|b| b.is_ascii_digit()) =>
        {
            format!("{whole}{separator}{decimals}")
        }
        _ => figure.to_string(),
    }
}

/// Format two or three axes once the length unit disambiguates "por".
/// Multiword numbers and decimals have already become figures. A lone
/// number word before "por" is still literal at this point.
pub(super) fn dimensions(
    text: &str,
    rules: &LangRules,
    options: &Options,
    is_final: bool,
) -> String {
    use regex::{Captures, Regex};
    use std::sync::OnceLock;

    static PATTERNS: OnceLock<Option<(Regex, Regex)>> = OnceLock::new();
    let Some((complete, pending)) = PATTERNS.get_or_init(|| {
        let words = rules.numbers.words.keys().map(|w| regex::escape(w)).collect::<Vec<_>>().join("|");
        let axis = format!(r"(?:[0-9]+(?:[.,][0-9]+)?|{words})");
        let by = r"(?:[ \t]+por[ \t]+|[ \t]*[x×][ \t]*)";
        let complete = Regex::new(&format!(
            r"(?i)\b({axis}){by}({axis})(?:{by}({axis}))?[ \t]*(cm|mm|cent[ií]metros?|mil[ií]metros?)\b"
        )).ok()?;
        let pending = Regex::new(&format!(
            r"(?i)\b{axis}(?:{by}{axis}){{0,2}}(?:[ \t]+por|[ \t]*[x×])?[ \t]*\z"
        )).ok()?;
        Some((complete, pending))
    }) else { return text.to_owned() };

    // Never publish a partial axis whose spelling could still change.
    let stable = if is_final {
        text
    } else {
        pending.find(text).map_or(text, |m| &text[..m.start()])
    };
    complete
        .replace_all(stable, |caps: &Captures<'_>| {
            let axis = |s: &str| {
                rules.numbers.words.get(&s.to_lowercase()).map_or_else(
                    || with_separator(s, options.separator(rules)),
                    u32::to_string,
                )
            };
            let mut size = format!("{} x {}", axis(&caps[1]), axis(&caps[2]));
            if let Some(depth) = caps.get(3) {
                size.push_str(" x ");
                size.push_str(&axis(depth.as_str()));
            }
            size.push_str(if caps[4].to_lowercase().starts_with('c') {
                " cm"
            } else {
                " mm"
            });
            size
        })
        .into_owned()
}

/// "120 sobre 80" with the figures the model wrote, at the ratio word `i`.
/// `None` when there is no whole figure on each side.
fn ratio_of_figures(cx: &Ctx, i: usize, is_final: bool) -> Option<(usize, Step)> {
    if !cx.options.kinds.ratios || cx.lower(i) != cx.rules.numbers.ratio {
        return None;
    }
    let (start, end) = cx.figure_before(i)?;
    let first = &cx.s[start..end];
    if !first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !is_final && cx.blank_after(i) {
        return Some((start, Step::Carry));
    }
    let gap = cx.toks.get(i + 1)?;
    let gap = &cx.s[gap.start..gap.end];
    let second = gap.trim_start_matches([' ', '\t']);
    let digits = second.bytes().take_while(u8::is_ascii_digit).count();
    let mut after = second[digits..].chars();
    let longer = matches!(after.next(), Some('.' | ',' | '/'))
        && after.next().is_some_and(|c| c.is_ascii_digit());
    (digits > 0 && second.len() < gap.len() && !longer)
        .then(|| (start, Step::Replace(format!("{first}/{second}"), i + 2)))
}

/// The unit after a figure the model wrote ("5 miligramos" -> "5 mg").
/// `None` when the word at `i` does not follow a figure.
fn unit_after_figure(cx: &Ctx, i: usize, is_final: bool) -> Option<(usize, Step)> {
    if !cx.options.units {
        return None;
    }
    let (start, end) = cx.figure_before(i)?;
    if !is_final && cx.unit_could_grow(i) {
        return Some((start, Step::Carry));
    }
    let (symbol, unit_end) = cx.unit_at(i)?;
    let figure = &cx.s[start..end];
    // Degrees alone are a temperature only with decimals: "90 grados" is as
    // likely an angle.
    let bare = unit_end == i + 1;
    if symbol.starts_with('°') && bare && !figure.contains(['.', ',']) {
        return None;
    }
    let figure = with_separator(figure, cx.options.separator(cx.rules));
    let glue = if symbol == "%" { "" } else { " " };
    Some((
        start,
        Step::Replace(format!("{figure}{glue}{symbol}"), unit_end),
    ))
}

fn process(text: &str, rules: &LangRules, options: &Options, is_final: bool) -> (String, String) {
    let cx = Ctx {
        s: text,
        toks: tokenize(text),
        rules,
        options,
    };
    let mut out = String::with_capacity(text.len());
    let mut carry = String::new();
    let mut i = 0;
    while i < cx.toks.len() {
        let t = &cx.toks[i];
        if t.word {
            let figure = ratio_of_figures(&cx, i, is_final);
            if let Some((start, step)) = figure.or_else(|| unit_after_figure(&cx, i, is_final)) {
                // The figure is already in `out`, copied with its gap.
                out.truncate(out.len() - (t.start - start));
                match step {
                    Step::Replace(s, end) => {
                        out.push_str(&s);
                        i = end;
                        continue;
                    }
                    _ => {
                        carry = text[start..].to_string();
                        break;
                    }
                }
            }
            match convert_at(&cx, i, is_final) {
                Step::Replace(s, end) => {
                    out.push_str(&s);
                    i = end;
                    continue;
                }
                Step::Literal(end) => {
                    out.push_str(&text[t.start..cx.toks[end - 1].end]);
                    i = end;
                    continue;
                }
                Step::Carry => {
                    carry = text[t.start..].to_string();
                    break;
                }
                Step::Keep => {}
            }
        }
        out.push_str(&text[t.start..t.end]);
        i += 1;
    }
    // A decimal at the end changes its separator if a unit follows.
    if !is_final && carry.is_empty() && options.units {
        let kept = out.trim_end();
        let from = kept.rfind(char::is_whitespace).map_or(0, |p| p + 1);
        let last = &kept[from..];
        if with_separator(last, '.') != last || with_separator(last, ',') != last {
            carry = out.split_off(from);
        }
    }
    (out, carry)
}

fn join(carry: &str, text: &str) -> String {
    let glue = carry.chars().last().is_some_and(char::is_alphanumeric)
        && text.chars().next().is_some_and(char::is_alphanumeric);
    format!("{carry}{}{text}", if glue { " " } else { "" })
}

/// Normalizes numbers and units. A trailing numeric sequence (one that could
/// still grow, such as a chunk ending in a number word) is withheld in `carry`
/// until the next chunk arrives or [`flush`] is called; pass the carry back as
/// `input.carry` with the next fragment.
pub fn apply(input: &TextChunk, rules: &LangRules, options: &Options) -> TextChunk {
    let (text, carry) = process(&join(&input.carry, &input.text), rules, options, false);
    TextChunk { text, carry }
}

/// End of stream: resolves a pending carry without waiting for more input.
pub fn flush(carry: &str, rules: &LangRules, options: &Options) -> String {
    process(carry, rules, options, true).0
}
