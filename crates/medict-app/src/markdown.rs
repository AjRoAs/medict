//! The notepad's Markdown subset: what its toolbar writes and what the
//! preview and the copy formats understand. Headings (`# `), bullets
//! (`- `), numbered items (`1. `), bold (`**`) and italic (`*`, `_`); the
//! rest is literal, so dictated text that only looks like other Markdown
//! (`> 5 mm`, `---`, `<b>`) stays as it was said.

use std::ops::Range;

/// How a run of text is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
}

/// Text with one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub style: Style,
}

/// One line of the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading(u8, Vec<Run>),
    Bullet(Vec<Run>),
    Numbered(u32, Vec<Run>),
    Line(Vec<Run>),
    Blank,
}

/// A line's list or heading prefix, as the toolbar toggles it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prefix {
    Heading,
    Bullet,
    Numbered,
}

/// Splits `text` into blocks, one per line.
pub fn parse(text: &str) -> Vec<Block> {
    text.split('\n').map(block).collect()
}

fn block(line: &str) -> Block {
    let t = line.trim();
    if t.is_empty() {
        return Block::Blank;
    }
    match prefix_of(t) {
        Some((Prefix::Heading, len)) => {
            let level = t.bytes().take_while(|&b| b == b'#').count();
            Block::Heading(level as u8, inline(t[len..].trim()))
        }
        Some((Prefix::Bullet, len)) => Block::Bullet(inline(t[len..].trim())),
        Some((Prefix::Numbered, len)) => {
            let digits = t.bytes().take_while(u8::is_ascii_digit).count();
            let n = t[..digits].parse().unwrap_or(1);
            Block::Numbered(n, inline(t[len..].trim()))
        }
        None => Block::Line(inline(t)),
    }
}

/// The prefix `line` (without its indentation) starts with, and its length.
fn prefix_of(line: &str) -> Option<(Prefix, usize)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
        return Some((Prefix::Heading, hashes + 1));
    }
    if ["- ", "* ", "+ "].iter().any(|m| line.starts_with(m)) {
        return Some((Prefix::Bullet, 2));
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && (line[digits..].starts_with(". ") || line[digits..].starts_with(") "))
    {
        return Some((Prefix::Numbered, digits + 2));
    }
    None
}

/// Splits a line into styled runs.
pub fn inline(s: &str) -> Vec<Run> {
    let mut out = Vec::new();
    push_inline(s, Style::default(), &mut out);
    out
}

fn push_inline(s: &str, style: Style, out: &mut Vec<Run>) {
    let mut plain = 0;
    let mut i = 0;
    while i < s.len() {
        if let Some(marker) = opener(s, i) {
            if let Some(close) = closer(s, i + marker.len(), marker) {
                push_text(&s[plain..i], style, out);
                let mut inner = style;
                if marker == "**" {
                    inner.bold = true;
                } else {
                    inner.italic = true;
                }
                push_inline(&s[i + marker.len()..close], inner, out);
                i = close + marker.len();
                plain = i;
                continue;
            }
        }
        // Markers are ASCII, so stepping bytes never splits one.
        i += 1;
    }
    push_text(&s[plain..], style, out);
}

/// The marker that may open emphasis at byte `i`.
fn opener(s: &str, i: usize) -> Option<&'static str> {
    // Only an ASCII marker byte is a char boundary worth slicing at.
    if !matches!(s.as_bytes().get(i), Some(b'*' | b'_')) {
        return None;
    }
    let rest = &s[i..];
    let marker = if rest.starts_with("**") {
        "**"
    } else if rest.starts_with('*') {
        "*"
    } else if rest.starts_with('_') {
        "_"
    } else {
        return None;
    };
    let after = rest[marker.len()..].chars().next()?;
    if after.is_whitespace() {
        return None;
    }
    // `snake_case` is not emphasis.
    if marker == "_"
        && s[..i]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
    {
        return None;
    }
    Some(marker)
}

/// Where `marker` closes emphasis opened before `from`.
fn closer(s: &str, from: usize, marker: &str) -> Option<usize> {
    s[from..]
        .match_indices(marker)
        .map(|(p, _)| from + p)
        .find(|&p| {
            p > from
                && !s[..p].chars().next_back().is_some_and(char::is_whitespace)
                && !(marker == "*" && (s[p..].starts_with("**") || s[..p].ends_with('*')))
                && !(marker == "_" && s[p + 1..].chars().next().is_some_and(char::is_alphanumeric))
        })
}

fn push_text(text: &str, style: Style, out: &mut Vec<Run>) {
    if text.is_empty() {
        return;
    }
    match out.last_mut() {
        Some(last) if last.style == style => last.text.push_str(text),
        _ => out.push(Run {
            text: text.to_owned(),
            style,
        }),
    }
}

fn runs_text(runs: &[Run]) -> String {
    runs.iter().map(|r| r.text.as_str()).collect()
}

/// The text without markers; list items keep `- ` and `1. `.
pub fn to_plain(text: &str) -> String {
    parse(text)
        .iter()
        .map(|b| match b {
            Block::Heading(_, r) | Block::Line(r) => runs_text(r),
            Block::Bullet(r) => format!("- {}", runs_text(r)),
            Block::Numbered(n, r) => format!("{n}. {}", runs_text(r)),
            Block::Blank => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn escape_html(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
}

fn runs_html(runs: &[Run], out: &mut String) {
    for r in runs {
        let (open, close) = match (r.style.bold, r.style.italic) {
            (true, true) => ("<strong><em>", "</em></strong>"),
            (true, false) => ("<strong>", "</strong>"),
            (false, true) => ("<em>", "</em>"),
            (false, false) => ("", ""),
        };
        out.push_str(open);
        escape_html(&r.text, out);
        out.push_str(close);
    }
}

/// The text as an HTML fragment: lines of a paragraph joined by `<br>`.
pub fn to_html(text: &str) -> String {
    #[derive(PartialEq)]
    enum Open {
        None,
        Para,
        Ul,
        Ol,
    }
    fn close(open: &mut Open, out: &mut String) {
        out.push_str(match open {
            Open::None => "",
            Open::Para => "</p>\n",
            Open::Ul => "</ul>\n",
            Open::Ol => "</ol>\n",
        });
        *open = Open::None;
    }
    let mut out = String::new();
    let mut open = Open::None;
    for b in parse(text) {
        match b {
            Block::Heading(level, r) => {
                close(&mut open, &mut out);
                out.push_str(&format!("<h{level}>"));
                runs_html(&r, &mut out);
                out.push_str(&format!("</h{level}>\n"));
            }
            Block::Bullet(r) => {
                if open != Open::Ul {
                    close(&mut open, &mut out);
                    out.push_str("<ul>\n");
                    open = Open::Ul;
                }
                out.push_str("<li>");
                runs_html(&r, &mut out);
                out.push_str("</li>\n");
            }
            Block::Numbered(n, r) => {
                if open != Open::Ol {
                    close(&mut open, &mut out);
                    if n == 1 {
                        out.push_str("<ol>\n");
                    } else {
                        out.push_str(&format!("<ol start=\"{n}\">\n"));
                    }
                    open = Open::Ol;
                }
                out.push_str("<li>");
                runs_html(&r, &mut out);
                out.push_str("</li>\n");
            }
            Block::Line(r) => {
                if open == Open::Para {
                    out.push_str("<br>");
                } else {
                    close(&mut open, &mut out);
                    out.push_str("<p>");
                    open = Open::Para;
                }
                runs_html(&r, &mut out);
            }
            Block::Blank => close(&mut open, &mut out),
        }
    }
    close(&mut open, &mut out);
    out
}

/// Escapes every ASCII punctuation mark, so nothing in it is markup.
pub fn escape_md(s: &str, out: &mut String) {
    for c in s.chars() {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
}

fn runs_md(runs: &[Run], out: &mut String) {
    for r in runs {
        let marker = match (r.style.bold, r.style.italic) {
            (true, true) => "***",
            (true, false) => "**",
            (false, true) => "*",
            (false, false) => "",
        };
        // Spaces stay outside the markers, or they would not close.
        let core = r.text.trim();
        if marker.is_empty() || core.is_empty() {
            escape_md(&r.text, out);
            continue;
        }
        let lead = &r.text[..r.text.len() - r.text.trim_start().len()];
        let trail = &r.text[r.text.trim_end().len()..];
        out.push_str(lead);
        out.push_str(marker);
        escape_md(core, out);
        out.push_str(marker);
        out.push_str(trail);
    }
}

/// The text as the Markdown Slint's `StyledText` accepts: one paragraph per
/// line, headings bold in `heading_color` (Slint has no heading sizes), and
/// everything else escaped.
pub fn to_styled_markdown(text: &str, heading_color: &str) -> String {
    let mut out = String::new();
    let mut last_list: Option<Prefix> = None;
    for b in parse(text) {
        let list = match &b {
            Block::Bullet(_) => Some(Prefix::Bullet),
            Block::Numbered(..) => Some(Prefix::Numbered),
            _ => None,
        };
        if matches!(b, Block::Blank) {
            last_list = None;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if list.is_some() && list == last_list {
                "\n"
            } else {
                "\n\n"
            });
        }
        last_list = list;
        match b {
            Block::Heading(_, r) => {
                out.push_str(&format!("<font color=\"{heading_color}\">**"));
                escape_md(runs_text(&r).trim(), &mut out);
                out.push_str("**</font>");
            }
            Block::Bullet(r) => {
                out.push_str("- ");
                runs_md(&r, &mut out);
            }
            Block::Numbered(n, r) => {
                out.push_str(&format!("{n}. "));
                runs_md(&r, &mut out);
            }
            Block::Line(r) => runs_md(&r, &mut out),
            Block::Blank => {}
        }
    }
    out
}

/// A text edit: bytes `range` become `with`.
pub type Edit = (Range<usize>, String);

/// Where byte `pos` lands after `edits` (each in the original text).
pub fn shift(pos: usize, edits: &[Edit]) -> usize {
    let mut out = pos;
    for (r, with) in edits {
        if r.end <= pos && !(r.is_empty() && r.start == pos) {
            out = out + with.len() - r.len();
        } else if r.start < pos {
            out = out + r.start + with.len() - pos.min(r.end);
        }
    }
    out
}

/// Edits (last first) that put `marker` around `sel`, or take it away when
/// it is already there, and the selection afterwards.
pub fn toggle_wrap(text: &str, sel: Range<usize>, marker: &str) -> (Vec<Edit>, Range<usize>) {
    let m = marker.len();
    let inside = &text[sel.clone()];
    let edits: Vec<Edit> = if !sel.is_empty()
        && text[..sel.start].ends_with(marker)
        && text[sel.end..].starts_with(marker)
    {
        vec![
            (sel.end..sel.end + m, String::new()),
            (sel.start - m..sel.start, String::new()),
        ]
    } else if inside.len() >= 2 * m && inside.starts_with(marker) && inside.ends_with(marker) {
        vec![
            (sel.end - m..sel.end, String::new()),
            (sel.start..sel.start + m, String::new()),
        ]
    } else {
        // A double-clicked word often brings its space along.
        let start = sel.start + (inside.len() - inside.trim_start().len());
        let end = (sel.end - (inside.len() - inside.trim_end().len())).max(start);
        if start == end {
            let edits = vec![(start..start, format!("{marker}{marker}"))];
            return (edits, start + m..start + m);
        }
        let edits = vec![
            (end..end, marker.to_owned()),
            (start..start, marker.to_owned()),
        ];
        return (edits, start + m..end + m);
    };
    let new_sel = if edits[1].0.start < sel.start {
        sel.start - m..sel.end - m
    } else {
        sel.start..sel.end - 2 * m
    };
    (edits, new_sel)
}

/// Edits (last first) that give every line `sel` touches the `kind` prefix,
/// or take it away when they all have it already.
pub fn toggle_prefix(text: &str, sel: Range<usize>, kind: Prefix) -> Vec<Edit> {
    let first = text[..sel.start].rfind('\n').map_or(0, |p| p + 1);
    // A selection that ends at the start of a line does not take that line.
    let last_end = if sel.end > sel.start && text[..sel.end].ends_with('\n') {
        sel.end - 1
    } else {
        sel.end
    };
    let end = text[last_end..]
        .find('\n')
        .map_or(text.len(), |p| last_end + p);
    let end = end.max(first);
    let mut lines = Vec::new();
    let mut at = first;
    for line in text[first..end].split('\n') {
        let indent = line.len() - line.trim_start().len();
        if !line.trim().is_empty() {
            let current = prefix_of(&line[indent..]);
            lines.push((at + indent, current));
        }
        at += line.len() + 1;
    }
    let all_have = !lines.is_empty() && lines.iter().all(|(_, p)| p.map(|(k, _)| k) == Some(kind));
    let mut edits: Vec<Edit> = lines
        .iter()
        .enumerate()
        .map(|(i, &(start, current))| {
            let old = current.map_or(0, |(_, len)| len);
            let new = if all_have {
                String::new()
            } else {
                match kind {
                    Prefix::Heading => "# ".to_owned(),
                    Prefix::Bullet => "- ".to_owned(),
                    Prefix::Numbered => format!("{}. ", i + 1),
                }
            };
            (start..start + old, new)
        })
        .collect();
    if lines.is_empty() && !all_have {
        // An empty line: start it with the prefix.
        let new = match kind {
            Prefix::Heading => "# ",
            Prefix::Bullet => "- ",
            Prefix::Numbered => "1. ",
        };
        edits.push((first..first, new.to_owned()));
    }
    edits.reverse();
    edits
}

/// Applies `edits` (last first) to `text`.
#[cfg(test)]
fn apply(text: &str, edits: &[Edit]) -> String {
    let mut s = text.to_owned();
    for (r, with) in edits {
        s.replace_range(r.clone(), with);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bold(t: &str) -> Run {
        Run {
            text: t.into(),
            style: Style {
                bold: true,
                italic: false,
            },
        }
    }

    fn plain(t: &str) -> Run {
        Run {
            text: t.into(),
            style: Style::default(),
        }
    }

    #[test]
    fn parses_the_subset_and_leaves_the_rest_literal() {
        assert_eq!(
            parse("# Informe\n- uno\n2) dos\n> 5 mm\n\n**Hígado:** normal"),
            vec![
                Block::Heading(1, vec![plain("Informe")]),
                Block::Bullet(vec![plain("uno")]),
                Block::Numbered(2, vec![plain("dos")]),
                Block::Line(vec![plain("> 5 mm")]),
                Block::Blank,
                Block::Line(vec![bold("Hígado:"), plain(" normal")]),
            ]
        );
        assert_eq!(inline("a * b * c"), vec![plain("a * b * c")]);
        assert_eq!(inline("snake_case_name"), vec![plain("snake_case_name")]);
        assert_eq!(inline("**sin cerrar"), vec![plain("**sin cerrar")]);
        let nested = inline("*a **b** c*");
        assert_eq!(nested.len(), 3);
        assert!(nested[1].style.bold && nested[1].style.italic);
    }

    #[test]
    fn plain_and_html() {
        let text = "## Título\n**Hígado:** _normal_ <b>\n- uno\n- dos\n\n1. a";
        assert_eq!(
            to_plain(text),
            "Título\nHígado: normal <b>\n- uno\n- dos\n\n1. a"
        );
        assert_eq!(
            to_html(text),
            "<h2>Título</h2>\n<p><strong>Hígado:</strong> <em>normal</em> &lt;b&gt;</p>\n\
             <ul>\n<li>uno</li>\n<li>dos</li>\n</ul>\n<ol>\n<li>a</li>\n</ol>\n"
        );
    }

    #[test]
    fn styled_markdown_is_accepted_by_slint() {
        let text = "# Informe\n**Hígado:** _normal_, `x` [link](y) <u>\n> 5 mm\n---\n\
                    - uno\n- **dos** y _tres_\n3. cuatro\n    código\n=== \n| a | b |";
        let md = to_styled_markdown(text, "#0B6E78");
        let styled = slint::StyledText::from_markdown(&md);
        assert!(styled.is_ok(), "{md}");
    }

    #[test]
    fn wrap_toggles_and_keeps_offsets_in_bytes() {
        let text = "el bazo de tamaño normal";
        let start = text.find("tamaño").unwrap_or(0);
        let sel = start..start + "tamaño ".len();
        let (edits, new_sel) = toggle_wrap(text, sel, "**");
        let bolded = apply(text, &edits);
        assert_eq!(bolded, "el bazo de **tamaño** normal");
        assert_eq!(&bolded[new_sel.clone()], "tamaño");
        let (edits, back) = toggle_wrap(&bolded, new_sel, "**");
        let restored = apply(&bolded, &edits);
        assert_eq!(restored, text);
        assert_eq!(&restored[back], "tamaño");
        // Selected with its markers.
        let (edits, _) = toggle_wrap("a _b_ c", 2..5, "_");
        assert_eq!(apply("a _b_ c", &edits), "a b c");
        // A bare caret gets an empty pair and sits inside it.
        let (edits, caret) = toggle_wrap("ab", 1..1, "**");
        assert_eq!(apply("ab", &edits), "a****b");
        assert_eq!(caret, 3..3);
    }

    #[test]
    fn prefixes_toggle_per_line() {
        let text = "uno\ndos\n\ntres";
        let all = 0..text.len();
        let numbered = apply(text, &toggle_prefix(text, all.clone(), Prefix::Numbered));
        assert_eq!(numbered, "1. uno\n2. dos\n\n3. tres");
        let bullets = apply(
            &numbered,
            &toggle_prefix(&numbered, 0..numbered.len(), Prefix::Bullet),
        );
        assert_eq!(bullets, "- uno\n- dos\n\n- tres");
        let back = apply(
            &bullets,
            &toggle_prefix(&bullets, 0..bullets.len(), Prefix::Bullet),
        );
        assert_eq!(back, text);
        // Only the caret's line; a heading over an accented line.
        let t = "año\nmes";
        assert_eq!(
            apply(t, &toggle_prefix(t, 1..1, Prefix::Heading)),
            "# año\nmes"
        );
        assert_eq!(apply("", &toggle_prefix("", 0..0, Prefix::Bullet)), "- ");
    }

    #[test]
    fn shift_follows_edits() {
        let edits: Vec<Edit> = vec![(5..5, "**".into()), (2..2, "**".into())];
        assert_eq!(shift(1, &edits), 1);
        assert_eq!(shift(3, &edits), 5);
        assert_eq!(shift(6, &edits), 10);
    }
}
