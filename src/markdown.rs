//! Minimal markdown parsing for chat bubbles (regression).
//! Agent replies are markdown; bubbles used to show raw `**`,
//! `#`, `- ` and table pipes. This parses the subset agents
//! actually emit into blocks/spans the GUI renders. Anything
//! unrecognized stays literal text, never dropped.

#[derive(Clone, Debug, PartialEq)]
pub enum Span {
    Text(String),
    Bold(String),
    Italic(String),
    BoldItalic(String),
    Strike(String),
    Code(String),
    Link { text: String, url: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Para(String),
    Heading(u8, String),
    Code { lang: String, code: String },
    ListItem { indent: usize, marker: String, checked: Option<bool>, text: String },
    Quote(String),
    Rule,
    Table { head: Vec<String>, rows: Vec<Vec<String>> },
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3
        && (t.chars().all(|c| c == '-')
            || t.chars().all(|c| c == '*')
            || t.chars().all(|c| c == '_'))
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let t = line.trim_start();
    let n = t.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&n) && t[n..].starts_with(' ') {
        Some((n as u8, t[n + 1..].trim().trim_end_matches('#').trim()))
    } else {
        None
    }
}

/// `- item`, `* item`, `1. item`, `1) item`, `- [x] done`.
fn list_item(line: &str) -> Option<Block> {
    let indent = line.len() - line.trim_start().len();
    let t = line.trim_start();
    let (marker, rest) = if let Some(r) = t.strip_prefix("- ")
        .or_else(|| t.strip_prefix("* "))
        .or_else(|| t.strip_prefix("+ "))
    {
        ("\u{2022}".to_string(), r)
    } else {
        let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() || digits.len() > 3 {
            return None;
        }
        let after = &t[digits.len()..];
        let r = after.strip_prefix(". ").or_else(|| after.strip_prefix(") "))?;
        (format!("{digits}."), r)
    };
    let (checked, text) = if let Some(r) = rest.strip_prefix("[ ] ") {
        (Some(false), r)
    } else if let Some(r) = rest.strip_prefix("[x] ")
        .or_else(|| rest.strip_prefix("[X] "))
    {
        (Some(true), r)
    } else {
        (None, rest)
    };
    Some(Block::ListItem {
        indent: indent / 2,
        marker,
        checked,
        text: text.trim().to_string(),
    })
}

fn table_cells(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if !t.contains('|') || t.len() < 3 {
        return None;
    }
    let inner = t.strip_prefix('|').unwrap_or(t);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let inner = inner.replace("\\|", "\u{1}");
    Some(inner.split('|')
        .map(|c| c.trim().replace('\u{1}', "|"))
        .collect())
}

fn is_table_sep(line: &str) -> bool {
    table_cells(line).map(|cells| {
        !cells.is_empty() && cells.iter().all(|c| {
            let c = c.trim_matches(':');
            c.len() >= 2 && c.chars().all(|ch| ch == '-')
        })
    }).unwrap_or(false)
}

pub fn parse(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<Block> = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    let mut i = 0;
    macro_rules! flush {
        () => {
            if !para.is_empty() {
                out.push(Block::Para(para.join("\n")));
                para.clear();
            }
        };
    }
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        // Fenced code; an unclosed fence (live streaming) still
        // renders as code instead of raw backticks.
        let fence = if trimmed.starts_with("```") { Some('`') }
            else if trimmed.starts_with("~~~") { Some('~') } else { None };
        if let Some(fc) = fence {
            flush!();
            let fence_len = trimmed.chars().take_while(|c| *c == fc).count();
            let lang = trimmed[fence_len..].trim()
                .split_whitespace().next().unwrap_or("").to_string();
            let mut code: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() {
                let t = lines[i].trim();
                let close_len = t.chars().take_while(|c| *c == fc).count();
                if close_len >= fence_len
                    && t[close_len..].trim().is_empty() { break; }
                code.push(lines[i]);
                i += 1;
            }
            i += 1; // closing fence or past end
            out.push(Block::Code { lang, code: code.join("\n") });
            continue;
        }
        if trimmed.is_empty() {
            flush!();
            i += 1;
            continue;
        }
        if is_rule(line) {
            flush!();
            out.push(Block::Rule);
            i += 1;
            continue;
        }
        if let Some((level, head)) = heading(line) {
            flush!();
            out.push(Block::Heading(level, head.to_string()));
            i += 1;
            continue;
        }
        // Table: header row + separator row + body rows.
        if let Some(head) = table_cells(line) {
            if i + 1 < lines.len() && is_table_sep(lines[i + 1]) {
                flush!();
                let mut rows = Vec::new();
                i += 2;
                while i < lines.len() {
                    match table_cells(lines[i]) {
                        Some(mut cells) => {
                            // Pad short rows; never drop extra cells.
                            if cells.len() < head.len() {
                                cells.resize(head.len(), String::new());
                            }
                            rows.push(cells);
                            i += 1;
                        }
                        None => break,
                    }
                }
                out.push(Block::Table { head, rows });
                continue;
            }
        }
        if let Some(item) = list_item(line) {
            flush!();
            out.push(item);
            i += 1;
            continue;
        }
        if let Some(q) = trimmed.strip_prefix("> ") {
            flush!();
            // Merge consecutive quote lines.
            let mut quote = vec![q];
            i += 1;
            while i < lines.len() {
                match lines[i].trim().strip_prefix("> ") {
                    Some(more) => { quote.push(more); i += 1; }
                    None => break,
                }
            }
            out.push(Block::Quote(quote.join("\n")));
            continue;
        }
        para.push(line);
        i += 1;
    }
    flush!();
    out
}

/// Only http/https links become clickable; anything else
/// (javascript:, file:, data:) renders as plain text.
pub fn safe_link(url: &str) -> bool {
    let u = url.trim();
    let lower = u.to_lowercase();
    let host = lower.strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"));
    host.map(|h| !h.is_empty()
        && !h.starts_with(['/', '?', '#', '@']))
        .unwrap_or(false)
        && !u.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn push_text(out: &mut Vec<Span>, text: &str) {
    if text.is_empty() {
        return;
    }
    match out.last_mut() {
        Some(Span::Text(prev)) => prev.push_str(text),
        _ => out.push(Span::Text(text.to_string())),
    }
}

/// Inline spans: `code`, **bold**, *italic*, ***both***,
/// ~~strike~~, [text](url), bare https:// urls. Underscore
/// emphasis only at word boundaries so snake_case stays literal.
pub fn parse_inline(text: &str) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut plain_start = 0;
    while i < bytes.len() {
        let rest = &text[i..];
        let mut consumed: Option<(usize, Span)> = None;
        if rest.starts_with("\\") && rest.len() > 1
            && matches!(rest.as_bytes()[1], b'*' | b'_' | b'`' | b'[' | b'~') {
            // Escaped mark stays literal.
            push_text(&mut out, &text[plain_start..i]);
            push_text(&mut out, &rest[1..2]);
            i += 2;
            plain_start = i;
            continue;
        } else if rest.starts_with("``") && !rest.starts_with("```") {
            if let Some(end) = rest[2..].find("``") {
                if end > 0 {
                    consumed = Some((end + 4,
                        Span::Code(rest[2..2 + end].trim().to_string())));
                }
            }
        } else if rest.starts_with('<')
            && (rest[1..].get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
                || rest[1..].get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))) {
            if let Some(end) = rest.find('>') {
                let url = &rest[1..end];
                if safe_link(url) {
                    consumed = Some((end + 1, Span::Link {
                        text: url.to_string(), url: url.to_string() }));
                }
            }
        } else if rest.starts_with('`') && !rest.starts_with("```") {
            if let Some(end) = rest[1..].find('`') {
                if end > 0 {
                    consumed = Some((end + 2, Span::Code(rest[1..1 + end].to_string())));
                }
            }
        } else if rest.starts_with("***") || rest.starts_with("___") {
            let mark = &rest[..3];
            if let Some(end) = rest[3..].find(mark) {
                if end > 0 {
                    consumed = Some((end + 6, Span::BoldItalic(rest[3..3 + end].to_string())));
                }
            }
        } else if (rest.starts_with("**")
                && !(i > 0 && text[..i].chars().last().unwrap().is_alphanumeric()))
            || (rest.starts_with("__")
                && (i == 0 || !text[..i].chars().last().unwrap().is_alphanumeric())) {
            let mark = &rest[..2];
            if let Some(end) = rest[2..].find(mark) {
                if end > 0 {
                    consumed = Some((end + 4, Span::Bold(rest[2..2 + end].to_string())));
                }
            }
        } else if rest.starts_with("~~") {
            if let Some(end) = rest[2..].find("~~") {
                if end > 0 {
                    consumed = Some((end + 4, Span::Strike(rest[2..2 + end].to_string())));
                }
            }
        } else if (rest.starts_with('*')
                && !(i > 0 && text[..i].chars().last().unwrap().is_alphanumeric()))
            || (rest.starts_with('_')
                && (i == 0 || !text[..i].chars().last().unwrap().is_alphanumeric()))
        {
            let mark = &rest[..1];
            if let Some(end) = rest[1..].find(mark) {
                let inner = &rest[1..1 + end];
                if end > 0 && !inner.contains('\n')
                    && !inner.starts_with(' ') && !inner.ends_with(' ')
                {
                    consumed = Some((end + 2, Span::Italic(inner.to_string())));
                }
            }
        } else if rest.starts_with('[')
            && !(i > 0 && text[..i].ends_with('!')) {
            if let Some(close) = rest.find("](") {
                // Balanced parens: Wikipedia-style urls survive.
                let mut depth = 0usize;
                let mut end = None;
                for (off, c) in rest[close + 2..].char_indices() {
                    match c {
                        '(' => depth += 1,
                        ')' if depth == 0 => { end = Some(off); break; }
                        ')' => depth -= 1,
                        _ => {}
                    }
                }
                if let Some(end) = end {
                    let label = &rest[1..close];
                    let raw = &rest[close + 2..close + 2 + end];
                    let url = raw.split_whitespace().next().unwrap_or("");
                    if !label.is_empty() && safe_link(url) {
                        consumed = Some((close + 2 + end + 1, Span::Link {
                            text: label.to_string(),
                            url: url.to_string(),
                        }));
                    }
                }
            }
        } else if rest.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
            || rest.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) {
            // Prefix check on 8 bytes, never to_lowercase() of
            // the whole rest: that made inline parsing O(n^2)
            // with an allocation per character (regression audit),
            // re-run every frame for every bubble.
            let url: &str = rest.split(|c: char| c.is_whitespace() || c == '<')
                .next().unwrap_or("");
            // Trailing sentence punctuation is not part of the url.
            let url = url.trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '>', '"', '\'', ']', '`']);
            let url = if url.ends_with(')') && !url.contains('(') {
                &url[..url.len() - 1]
            } else {
                url
            };
            if safe_link(url) && url.len() > 10 {
                consumed = Some((url.len(), Span::Link {
                    text: url.to_string(),
                    url: url.to_string(),
                }));
            }
        }
        match consumed {
            Some((len, span)) => {
                push_text(&mut out, &text[plain_start..i]);
                out.push(span);
                i += len;
                plain_start = i;
            }
            None => {
                i += text[i..].chars().next().unwrap().len_utf8();
            }
        }
    }
    push_text(&mut out, &text[plain_start..]);
    out
}

/// Plain-text form for previews/search snippets: markdown marks
/// removed, code kept, links keep their label.
pub fn to_plain(text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in parse(text) {
        match block {
            Block::Para(t) | Block::Heading(_, t) | Block::Quote(t) => {
                parts.push(spans_plain(&parse_inline(&t)));
            }
            Block::Code { code, .. } => parts.push(code),
            Block::ListItem { text, .. } => {
                parts.push(spans_plain(&parse_inline(&text)));
            }
            Block::Rule => {}
            Block::Table { head, rows } => {
                parts.push(head.join(" "));
                for row in rows {
                    parts.push(row.join(" "));
                }
            }
        }
    }
    parts.join(" ")
}

fn spans_plain(spans: &[Span]) -> String {
    spans.iter().map(|s| match s {
        Span::Text(t) | Span::Bold(t) | Span::Italic(t)
        | Span::BoldItalic(t) | Span::Strike(t) | Span::Code(t) => t.clone(),
        Span::Link { text, .. } => text.clone(),
    }).collect::<Vec<_>>().join("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_parse_agent_markdown() {
        let md = "# Hasil\n\nAda **2 finding**:\n\n- [x] IDOR di /api\n- SSRF `url` param\n1. Bukti\n\n> catatan\n\n| Sev | Count |\n|---|---|\n| High | 1 |\n\n```bash\ncurl x\n```\n\n---\nSelesai";
        let blocks = parse(md);
        assert_eq!(blocks[0], Block::Heading(1, "Hasil".into()));
        assert!(matches!(&blocks[2],
            Block::ListItem { checked: Some(true), text, .. } if text == "IDOR di /api"));
        assert!(matches!(&blocks[4],
            Block::ListItem { marker, .. } if marker == "1."));
        assert!(matches!(&blocks[5], Block::Quote(q) if q == "catatan"));
        assert!(matches!(&blocks[6],
            Block::Table { head, rows } if head[0] == "Sev" && rows[0][1] == "1"));
        assert!(matches!(&blocks[7],
            Block::Code { lang, code } if lang == "bash" && code == "curl x"));
        assert_eq!(blocks[8], Block::Rule);
    }

    #[test]
    fn unclosed_fence_and_plain_text_survive() {
        // Live streaming mid-fence, and a non-markdown message.
        let blocks = parse("jalan:\n```rust\nlet x = 1;");
        assert!(matches!(&blocks[1],
            Block::Code { lang, code } if lang == "rust" && code == "let x = 1;"));
        assert_eq!(parse("halo dunia"), vec![Block::Para("halo dunia".into())]);
        // A lone dash line in prose is a rule only at 3+; "- x" list.
        assert!(matches!(&parse("- x")[0], Block::ListItem { .. }));
        // Table without separator stays paragraph text.
        assert!(matches!(&parse("| a | b |")[0], Block::Para(_)));
    }

    #[test]
    fn inline_spans_and_link_safety() {
        let spans = parse_inline(
            "ada **bold** dan *ital* `code` ~~lama~~ [doc](https://x.dev/a) https://y.dev/b.");
        assert!(spans.contains(&Span::Bold("bold".into())));
        assert!(spans.contains(&Span::Italic("ital".into())));
        assert!(spans.contains(&Span::Code("code".into())));
        assert!(spans.contains(&Span::Strike("lama".into())));
        assert!(spans.contains(&Span::Link {
            text: "doc".into(), url: "https://x.dev/a".into() }));
        assert!(spans.contains(&Span::Link {
            text: "https://y.dev/b".into(), url: "https://y.dev/b".into() }));
        // Dangerous schemes never become links; snake_case literal.
        let bad = parse_inline("[x](javascript:alert) file_name_here");
        assert!(!bad.iter().any(|s| matches!(s, Span::Link { .. })));
        assert_eq!(spans_plain(&bad), "[x](javascript:alert) file_name_here");
        // Unclosed marks stay literal.
        assert_eq!(spans_plain(&parse_inline("**belum tutup")), "**belum tutup");
    }

    #[test]
    fn plain_strips_marks_keeps_words() {
        assert_eq!(to_plain("# Judul\n\n- **satu** `dua`"),
                   "Judul satu dua");
    }
}
