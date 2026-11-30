//! The Markdown Claude writes, read into styled text for the conversation
//! pane (#122). Fenced code is split off first by
//! [`crate::conversation_view::text_blocks`]; this reads what is left.
//!
//! Only the common forms are read, and anything that does not parse stays
//! as typed: a lone `*`, `2 * 3` or a `snake_case_name` reads as text.

use std::ops::Range;

/// How a run of text is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    pub link: bool,
}

/// Text with its markup taken out: `spans` are the styled runs, in order
/// and not overlapping; `links` are where each link's text is and its URL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rich {
    pub text: String,
    pub spans: Vec<(Range<usize>, Style)>,
    pub links: Vec<(Range<usize>, String)>,
}

/// One block of an entry's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Para(Rich),
    /// Level 1 to 6.
    Heading(u8, Rich),
    /// A list item: its nesting depth, the marker drawn (`•` or `3.`), and
    /// its text.
    Item {
        depth: usize,
        marker: String,
        body: Rich,
    },
    Quote(Rich),
    Rule,
    /// A table, its columns lined up for a fixed-width font.
    Table(String),
}

/// Reads the blocks of `text`, which holds no fenced code.
pub fn blocks(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    let mut quote: Vec<&str> = Vec::new();
    let flush = |para: &mut Vec<&str>, quote: &mut Vec<&str>, out: &mut Vec<Block>| {
        if !para.is_empty() {
            out.push(Block::Para(inline(&para.join("\n"))));
            para.clear();
        }
        if !quote.is_empty() {
            out.push(Block::Quote(inline(&quote.join("\n"))));
            quote.clear();
        }
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush(&mut para, &mut quote, &mut out);
            i += 1;
            continue;
        }
        if let Some(rest) = quoted(line) {
            if !para.is_empty() {
                flush(&mut para, &mut quote, &mut out);
            }
            quote.push(rest);
            i += 1;
            continue;
        }
        if !quote.is_empty() {
            flush(&mut para, &mut quote, &mut out);
        }
        if is_rule(trimmed) {
            flush(&mut para, &mut quote, &mut out);
            out.push(Block::Rule);
        } else if let Some((level, rest)) = heading(line) {
            flush(&mut para, &mut quote, &mut out);
            out.push(Block::Heading(level, inline(rest)));
        } else if let Some((depth, marker, rest)) = item(line) {
            flush(&mut para, &mut quote, &mut out);
            // Indented lines after an item, not items themselves, go on it.
            let mut body = rest.to_string();
            while let Some(next) = lines
                .get(i + 1)
                .filter(|l| l.starts_with("  ") && !l.trim().is_empty() && item(l).is_none())
            {
                body.push('\n');
                body.push_str(next.trim());
                i += 1;
            }
            out.push(Block::Item {
                depth,
                marker,
                body: inline(&body),
            });
        } else if is_table_row(line) && lines.get(i + 1).is_some_and(|l| is_table_rule(l)) {
            flush(&mut para, &mut quote, &mut out);
            let mut rows = vec![line];
            i += 2;
            while i < lines.len() && is_table_row(lines[i]) {
                rows.push(lines[i]);
                i += 1;
            }
            out.push(Block::Table(table(&rows)));
            continue;
        } else {
            para.push(line);
        }
        i += 1;
    }
    flush(&mut para, &mut quote, &mut out);
    out
}

fn quoted(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

fn is_rule(t: &str) -> bool {
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && ['-', '*', '_']
            .iter()
            .any(|&m| compact.chars().all(|c| c == m))
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &t[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    Some((hashes as u8, rest.trim().trim_end_matches('#').trim_end()))
}

fn item(line: &str) -> Option<(usize, String, &str)> {
    let indent = line.len() - line.trim_start().len();
    let t = &line[indent..];
    let depth = indent / 2;
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(bullet) {
            // A task list's box reads as a ballot box.
            let (marker, rest) = if let Some(r) = rest.strip_prefix("[ ] ") {
                ("☐", r)
            } else if let Some(r) = rest
                .strip_prefix("[x] ")
                .or_else(|| rest.strip_prefix("[X] "))
            {
                ("☑", r)
            } else {
                ("•", rest)
            };
            return Some((depth, marker.into(), rest));
        }
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if (1..=3).contains(&digits) {
        let after = &t[digits..];
        for sep in [". ", ") "] {
            if let Some(rest) = after.strip_prefix(sep) {
                return Some((depth, format!("{}.", &t[..digits]), rest));
            }
        }
    }
    None
}

fn is_table_row(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.len() > 1
}

fn is_table_rule(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.contains('-') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn cells(row: &str) -> Vec<String> {
    let t = row.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| inline(c.trim()).text).collect()
}

/// The rows' cells, their markup taken out, lined up in columns with the
/// header ruled off.
fn table(rows: &[&str]) -> String {
    let rows: Vec<Vec<String>> = rows.iter().map(|r| cells(r)).collect();
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let width = |c: usize| {
        rows.iter()
            .filter_map(|r| r.get(c))
            .map(|s| s.chars().count())
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..cols).map(width).collect();
    let line = |r: &Vec<String>| {
        let mut s = String::new();
        for (c, w) in widths.iter().enumerate() {
            let cell = r.get(c).map(String::as_str).unwrap_or("");
            if c > 0 {
                s.push_str("  ");
            }
            s.push_str(cell);
            if c + 1 < cols {
                s.push_str(&" ".repeat(w - cell.chars().count()));
            }
        }
        s.trim_end().to_string()
    };
    let mut out = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        out.push(line(r));
        if i == 0 {
            let total = widths.iter().sum::<usize>() + 2 * cols.saturating_sub(1);
            out.push("─".repeat(total));
        }
    }
    out.join("\n")
}

/// Reads inline markup: emphasis, strikethrough, code spans, links and
/// backslash escapes.
pub fn inline(src: &str) -> Rich {
    let mut r = Rich::default();
    parse(src, Style::default(), &mut r);
    r
}

fn push(r: &mut Rich, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    let start = r.text.len();
    r.text.push_str(text);
    let end = r.text.len();
    match r.spans.last_mut() {
        Some((range, s)) if *s == style && range.end == start => range.end = end,
        _ => r.spans.push((start..end, style)),
    }
}

/// Whether the delimiter at `at` (of `len` bytes) can open: followed by
/// something other than a space, and for `_` not inside a word.
fn can_open(src: &str, at: usize, len: usize, under: bool) -> bool {
    let next = src[at + len..].chars().next();
    let prev = src[..at].chars().next_back();
    next.is_some_and(|c| !c.is_whitespace()) && !(under && prev.is_some_and(char::is_alphanumeric))
}

fn can_close(src: &str, at: usize, len: usize, under: bool) -> bool {
    let prev = src[..at].chars().next_back();
    let next = src[at + len..].chars().next();
    prev.is_some_and(|c| !c.is_whitespace()) && !(under && next.is_some_and(char::is_alphanumeric))
}

/// Where the closing `delim` for one opened at `from` is, skipping code
/// spans and escapes, if there is one.
fn closer(src: &str, from: usize, delim: &str) -> Option<usize> {
    let under = delim.starts_with('_');
    let bytes = src.as_bytes();
    let mut i = from;
    while i < src.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            if let Some(end) = code_end(src, i) {
                i = end;
                continue;
            }
        }
        if src[i..].starts_with(delim) && i > from && can_close(src, i, delim.len(), under) {
            // `***` closing `**`: the bold takes the last two.
            if delim.len() == 2 {
                let mark = delim.as_bytes()[0];
                let run = bytes[i..].iter().take_while(|&&b| b == mark).count();
                return Some(i + run - 2);
            }
            // `**` inside a `*` run belongs to the bold, not the italic.
            let single = delim.len() == 1;
            let doubled = single && src[i + 1..].starts_with(delim);
            let after_double = single && i > 0 && src[..i].ends_with(delim) && i - 1 > from;
            if !doubled && !after_double {
                return Some(i);
            }
            if doubled {
                i += 2;
                continue;
            }
        }
        i += src[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// The end of the code span opening at `at`: just past a closing run of
/// backticks as long as the opening one.
fn code_end(src: &str, at: usize) -> Option<usize> {
    let n = src[at..].chars().take_while(|&c| c == '`').count();
    let ticks = &src[at..at + n];
    let body = at + n;
    let mut i = body;
    while let Some(off) = src[i..].find(ticks) {
        let s = i + off;
        let run = src[s..].chars().take_while(|&c| c == '`').count();
        if run == n {
            return Some(s + n);
        }
        i = s + run;
    }
    None
}

/// `[text](url)` at `at`: the text, the URL and the end.
fn link_at(src: &str, at: usize) -> Option<(&str, &str, usize)> {
    let mut depth = 0;
    let mut close = None;
    for (i, c) in src[at..].char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(at + i);
                    break;
                }
            }
            '\n' => return None,
            _ => {}
        }
    }
    let close = close?;
    let rest = src[close + 1..].strip_prefix('(')?;
    let end = rest.find(')')?;
    let url = rest[..end].trim();
    if url.is_empty() || url.contains(char::is_whitespace) {
        return None;
    }
    Some((&src[at + 1..close], url, close + 2 + end + 1))
}

fn parse(src: &str, style: Style, r: &mut Rich) {
    let mut plain = String::new();
    let mut i = 0;
    let flush = |plain: &mut String, r: &mut Rich| {
        push(r, plain, style);
        plain.clear();
    };
    while i < src.len() {
        let rest = &src[i..];
        let c = rest.chars().next().unwrap();
        if c == '\\' {
            if let Some(n) = rest[1..]
                .chars()
                .next()
                .filter(|n| n.is_ascii_punctuation())
            {
                plain.push(n);
                i += 1 + n.len_utf8();
                continue;
            }
        }
        if c == '`' {
            if let Some(end) = code_end(src, i) {
                flush(&mut plain, r);
                let n = rest.chars().take_while(|&c| c == '`').count();
                let body = &src[i + n..end - n];
                // One space each side is padding, as in CommonMark.
                let body = match body.strip_prefix(' ').and_then(|b| b.strip_suffix(' ')) {
                    Some(b) if !b.trim().is_empty() => b,
                    _ => body,
                };
                push(
                    r,
                    body,
                    Style {
                        code: true,
                        ..style
                    },
                );
                i = end;
                continue;
            }
            // An unmatched run of backticks is text.
            let n = rest.chars().take_while(|&c| c == '`').count();
            plain.push_str(&rest[..n]);
            i += n;
            continue;
        }
        if c == '[' && !style.link {
            if let Some((text, url, end)) = link_at(src, i) {
                flush(&mut plain, r);
                let start = r.text.len();
                parse(
                    text,
                    Style {
                        link: true,
                        ..style
                    },
                    r,
                );
                let stop = r.text.len();
                if stop > start {
                    r.links.push((start..stop, url.to_string()));
                }
                i = end;
                continue;
            }
        }
        if !style.link && (rest.starts_with("https://") || rest.starts_with("http://")) {
            let prev = src[..i].chars().next_back();
            if !prev.is_some_and(char::is_alphanumeric) {
                let len = rest
                    .find(|c: char| c.is_whitespace() || matches!(c, ')' | '>' | '"'))
                    .unwrap_or(rest.len());
                // Sentence punctuation after a URL is not part of it.
                let url = rest[..len].trim_end_matches(['.', ',', ';', ':', '!', '?']);
                flush(&mut plain, r);
                let start = r.text.len();
                push(
                    r,
                    url,
                    Style {
                        link: true,
                        ..style
                    },
                );
                r.links.push((start..r.text.len(), url.to_string()));
                i += url.len();
                continue;
            }
        }
        let delim = ["**", "__", "~~", "*", "_"]
            .into_iter()
            .find(|d| rest.starts_with(d));
        if let Some(d) = delim {
            let under = d.starts_with('_');
            if can_open(src, i, d.len(), under) {
                if let Some(close) = closer(src, i + d.len(), d) {
                    flush(&mut plain, r);
                    let inner = &src[i + d.len()..close];
                    let mut st = style;
                    match d {
                        "**" | "__" => st.bold = true,
                        "~~" => st.strike = true,
                        _ => st.italic = true,
                    }
                    parse(inner, st, r);
                    i = close + d.len();
                    continue;
                }
            }
            plain.push_str(d);
            i += d.len();
            continue;
        }
        plain.push(c);
        i += c.len_utf8();
    }
    flush(&mut plain, r);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of each styled run, with a code for its style.
    fn runs(r: &Rich) -> Vec<(String, &'static str)> {
        r.spans
            .iter()
            .map(|(range, s)| {
                let tag = match (s.bold, s.italic, s.strike, s.code, s.link) {
                    (false, false, false, false, false) => "",
                    (true, false, false, false, false) => "b",
                    (false, true, false, false, false) => "i",
                    (true, true, false, false, false) => "bi",
                    (false, false, true, false, false) => "s",
                    (false, false, false, true, false) => "c",
                    (false, false, false, false, true) => "l",
                    (true, false, false, false, true) => "bl",
                    (true, false, false, true, false) => "bc",
                    _ => "?",
                };
                (r.text[range.clone()].to_string(), tag)
            })
            .collect()
    }

    fn r(src: &str) -> Vec<(String, &'static str)> {
        runs(&inline(src))
    }

    fn s(t: &str, tag: &'static str) -> (String, &'static str) {
        (t.to_string(), tag)
    }

    #[test]
    fn emphasis_loses_its_markers() {
        assert_eq!(
            r("a **bold** b"),
            [s("a ", ""), s("bold", "b"), s(" b", "")]
        );
        assert_eq!(r("__bold__"), [s("bold", "b")]);
        assert_eq!(
            r("an *italic* word"),
            [s("an ", ""), s("italic", "i"), s(" word", "")]
        );
        assert_eq!(r("_italic_"), [s("italic", "i")]);
        assert_eq!(r("~~gone~~"), [s("gone", "s")]);
        assert_eq!(r("***both***"), [s("both", "bi")]);
        assert_eq!(
            r("**bold with *italic* inside**"),
            [s("bold with ", "b"), s("italic", "bi"), s(" inside", "b")]
        );
    }

    #[test]
    fn code_spans_keep_what_is_inside() {
        assert_eq!(r("run `cargo test`"), [s("run ", ""), s("cargo test", "c")]);
        assert_eq!(r("`**not bold**`"), [s("**not bold**", "c")]);
        assert_eq!(r("`` a ` b ``"), [s("a ` b", "c")]);
        assert_eq!(
            r("**the `x` flag**"),
            [s("the ", "b"), s("x", "bc"), s(" flag", "b")]
        );
    }

    #[test]
    fn text_that_is_not_markup_reads_as_typed() {
        for plain in [
            "2 * 3 = 6",
            "a * b * c",
            "snake_case_name and other_name",
            "a lone * star",
            "an unclosed **bold",
            "a ~ tilde",
            "an unmatched ` tick",
            "[not a link]",
            "array[0] (first)",
        ] {
            assert_eq!(r(plain), [s(plain, "")], "{plain}");
        }
        assert_eq!(r(r"\*not italic\*"), [s("*not italic*", "")]);
    }

    #[test]
    fn links_show_their_text_and_keep_the_url() {
        let rich = inline("see [the docs](https://example.test/docs) now");
        assert_eq!(rich.text, "see the docs now");
        assert_eq!(
            rich.links,
            [(4..12, "https://example.test/docs".to_string())]
        );
        assert_eq!(runs(&rich)[1], s("the docs", "l"));
        let bold = inline("[**DEMO-1**](https://example.test/DEMO-1)");
        assert_eq!(runs(&bold), [s("DEMO-1", "bl")]);
        let bare = inline("at https://example.test/pr/4.");
        assert_eq!(bare.text, "at https://example.test/pr/4.");
        assert_eq!(
            bare.links,
            [(3..28, "https://example.test/pr/4".to_string())]
        );
    }

    #[test]
    fn blocks_are_read_line_by_line() {
        let text = "# Title\nSome **text**\nmore\n\n- one\n- two\n  - nested\n1. first\n2) second\n> quoted\n> on\n\n---\nend";
        let got = blocks(text);
        assert_eq!(got.len(), 10, "{got:#?}");
        assert_eq!(got[0], Block::Heading(1, inline("Title")));
        assert_eq!(got[1], Block::Para(inline("Some **text**\nmore")));
        assert_eq!(
            got[2],
            Block::Item {
                depth: 0,
                marker: "•".into(),
                body: inline("one")
            }
        );
        assert!(matches!(&got[4], Block::Item { depth: 1, .. }));
        assert!(matches!(&got[5], Block::Item { marker, .. } if marker == "1."));
        assert!(matches!(&got[6], Block::Item { marker, .. } if marker == "2."));
        assert_eq!(got[7], Block::Quote(inline("quoted\non")));
        assert_eq!(got[8], Block::Rule);
        assert_eq!(got[9], Block::Para(inline("end")));
    }

    #[test]
    fn plain_prose_is_one_paragraph() {
        assert_eq!(blocks("a\nb"), [Block::Para(inline("a\nb"))]);
        // Not a heading, a list or a rule.
        assert_eq!(blocks("#hashtag"), [Block::Para(inline("#hashtag"))]);
        assert_eq!(blocks("-5 degrees"), [Block::Para(inline("-5 degrees"))]);
        assert_eq!(
            blocks("2024. A year"),
            [Block::Para(inline("2024. A year"))]
        );
    }

    #[test]
    fn task_boxes_and_continuations() {
        let got = blocks("- [ ] todo\n- [x] done\n  and more");
        assert!(
            matches!(&got[0], Block::Item { marker, body, .. } if marker == "☐" && body.text == "todo")
        );
        assert!(
            matches!(&got[1], Block::Item { marker, body, .. } if marker == "☑" && body.text == "done\nand more")
        );
    }

    #[test]
    fn tables_line_up_without_their_markup() {
        let got =
            blocks("| Key | State |\n|-----|:-----:|\n| **DEMO-1** | done |\n| DEMO-22 | `open` |");
        assert_eq!(
            got,
            [Block::Table(
                "Key      State\n──────────────\nDEMO-1   done\nDEMO-22  open".into()
            )]
        );
        // A lone pipe line is text.
        assert_eq!(blocks("| just this"), [Block::Para(inline("| just this"))]);
    }
}
