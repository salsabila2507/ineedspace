//! Desktop shell. Clean white / soft gray, subtle red and blue accents.
//! Left: pixel agents. Center: chat. Right: Todo above Browser.
//! Opens maximized (1280x700 fallback), minimum 760x520, fits 1366x728.

use eframe::egui;
use ineedspace::acp::{AgentEvent, PermissionOption, PermissionRequest};
use ineedspace::extras;
use ineedspace::browser::{profile_dir, BrowserKey, BrowserState, CdpBrowser};
use ineedspace::harness;
use ineedspace::mailbox;
use ineedspace::skills;
use ineedspace::team;
use ineedspace::store::{Agent, Store};
use ineedspace::turn::{run_turn, run_turn_background, turn_running_elsewhere, PermissionSurface, TurnControl, TurnState};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

const RED: egui::Color32 = egui::Color32::from_rgb(214, 48, 49);
const BLUE: egui::Color32 = egui::Color32::from_rgb(38, 92, 196);
const BG: egui::Color32 = egui::Color32::from_rgb(247, 248, 250);
const PANEL: egui::Color32 = egui::Color32::from_rgb(255, 255, 255);
const MUTED: egui::Color32 = egui::Color32::from_rgb(104, 112, 128);

/// Seven pixel avatars supplied by the owner, bundled into the binary.
const AVATAR_BYTES: [&[u8]; 7] = [
    include_bytes!("../assets/avatar0.jpg"),
    include_bytes!("../assets/avatar1.jpg"),
    include_bytes!("../assets/avatar2.jpg"),
    include_bytes!("../assets/avatar3.jpg"),
    include_bytes!("../assets/avatar4.jpg"),
    include_bytes!("../assets/avatar5.jpg"),
    include_bytes!("../assets/avatar6.jpg"),
];

/// Display name for a stored attachment: strip the storage
/// prefix (`{ms}-{pid}-{seq}-`, older files `{ms}-{seq}-`) so
/// chips/history show the user's filename, not a timestamp
/// (regression audit: the 24-char chip was all prefix). Only
/// all-digit leading segments are stripped, and never the
/// last segment, so a real file named `2026-report.pdf`
/// keeps its name unless it matches the full prefix shape.
fn attach_display_name(name: &str) -> &str {
    // First segment must look like the ms timestamp (12+ digits)
    // so a user's own 2026-01-report.pdf is never mangled.
    let Some((first, _)) = name.split_once('-') else { return name };
    if first.len() < 12 || !first.bytes().all(|b| b.is_ascii_digit()) {
        return name;
    }
    let mut rest = name;
    for _ in 0..3 {
        let Some((head, tail)) = rest.split_once('-') else { break };
        if head.is_empty() || tail.is_empty()
            || !head.bytes().all(|b| b.is_ascii_digit()) {
            break;
        }
        rest = tail;
    }
    // Count stripped segments; fewer than two means it was
    // probably the user's own name (e.g. 2026-report.pdf).
    let stripped = name.len() - rest.len();
    let segments = name[..stripped].matches('-').count();
    if segments >= 2 && !rest.is_empty() { rest } else { name }
}

/// The exact prompt a send/steer delivers, attachments included.
/// The composer counter uses this too, so the counter can never
/// promise room the send then rejects for attachment overhead.
fn prompt_for(input: &str, attachments: &[String]) -> String {
    let prompt = input.trim().to_string();
    if attachments.is_empty() {
        return prompt;
    }
    format!(
        "{}\n[attached files]\n{}",
        if prompt.is_empty() {
            "Look at the attached file(s).".to_string()
        } else {
            prompt
        },
        attachments.join("\n")
    )
}

/// One-line roster preview: message newlines/tabs collapsed so a
/// multi-line reply cannot blow up the row height, then truncated.
fn preview_text(text: &str) -> String {
    let head: String = text.chars().take(240).collect();
    let cleaned = ineedspace::markdown::to_plain(&head);
    let flat = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let head: String = flat.chars().take(34).collect();
    if flat.chars().count() > 34 {
        format!("{head}...")
    } else {
        head
    }
}

/// Append a voice transcript without gluing it to the draft
/// (regression; suggestion chips got this in regression).
fn append_voice(draft: &mut String, text: &str) {
    if !draft.is_empty() && !draft.ends_with(char::is_whitespace)
        && !text.starts_with(char::is_whitespace) {
        draft.push(' ');
    }
    draft.push_str(text);
}

/// Split text into (segment, is_match) for search highlighting.
fn highlight_segments(text: &str, query_lower: &str) -> Vec<(String, bool)> {
    let query = query_lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.is_empty() {
        return vec![(text.to_string(), false)];
    }
    // Char mapping survives lowercase expansions (U+0130).
    let chars: Vec<char> = text.chars().collect();
    let mut lowered: Vec<(usize, char)> = Vec::new();
    for (idx, c) in chars.iter().enumerate() {
        for lc in c.to_lowercase() { lowered.push((idx, lc)); }
    }
    let qchars: Vec<char> = query.chars().collect();
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut char_at = 0usize;
    let mut from = 0usize;
    while from + qchars.len() <= lowered.len() {
        match lowered[from..].windows(qchars.len()).position(|w| {
            w.iter().map(|(_, c)| *c).eq(qchars.iter().copied())
        }) {
            Some(rel) => {
                let hit = from + rel;
                let start = lowered[hit].0;
                let end = lowered[hit + qchars.len() - 1].0 + 1;
                if start > char_at {
                    out.push((chars[char_at..start].iter().collect(), false));
                }
                out.push((chars[start..end].iter().collect(), true));
                char_at = end;
                from = hit + qchars.len();
            }
            None => break,
        }
    }
    if char_at < chars.len() {
        out.push((chars[char_at..].iter().collect(), false));
    }
    if out.is_empty() { out.push((text.to_string(), false)); }
    out
}

#[derive(Clone, Copy)]
struct MdStyle {
    size: f32,
    bold: bool,
    italic: bool,
    code: bool,
    strike: bool,
    color: egui::Color32,
}

fn md_label(ui: &mut egui::Ui, text: &str, style: MdStyle, query: &str) {
    for (seg, hit) in highlight_segments(text, query) {
        // Edge spaces collapse between span labels; explicit
        // spacers keep "finding IDOR" from rendering glued.
        if seg.starts_with(' ') { ui.add_space(4.0); }
        let trail_space = seg.ends_with(' ');
        let seg = seg.trim_matches(' ').to_string();
        if seg.is_empty() {
            if trail_space { ui.add_space(4.0); }
            continue;
        }
        let mut rt = egui::RichText::new(seg).size(style.size).color(style.color);
        if style.bold { rt = rt.strong(); }
        if style.italic { rt = rt.italics(); }
        if style.code {
            rt = rt.monospace()
                .background_color(egui::Color32::from_rgb(241, 245, 249));
        }
        if style.strike { rt = rt.strikethrough(); }
        if hit {
            rt = rt.background_color(egui::Color32::from_rgb(254, 240, 138));
        }
        ui.add(egui::Label::new(rt).wrap().selectable(true));
        if trail_space { ui.add_space(4.0); }
    }
}

/// Inline span cache (regression): block parse was cached but
/// every paragraph/list/table cell re-parsed inline marks
/// every frame, recursively for nested bold/italic. Same
/// thread-local pattern as MD_CACHE; key carries length so
/// a hash collision across different texts is rarer still.
fn parse_inline_cached(text: &str)
    -> std::rc::Rc<Vec<ineedspace::markdown::Span>> {
    thread_local! {
        static INLINE_CACHE: std::cell::RefCell<
            std::collections::HashMap<(u64, usize),
                std::rc::Rc<Vec<ineedspace::markdown::Span>>>>
            = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    let key = (h.finish(), text.len());
    INLINE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(hit) = c.get(&key) { return hit.clone(); }
        if c.len() > 512 { c.clear(); }
        let parsed = std::rc::Rc::new(
            ineedspace::markdown::parse_inline(text));
        c.insert(key, parsed.clone());
        parsed
    })
}

fn render_inline(ui: &mut egui::Ui, text: &str, style: MdStyle,
                 query: &str, depth: usize) {
    use ineedspace::markdown::Span;
    if depth > 4 {
        md_label(ui, text, style, query);
        return;
    }
    for span in parse_inline_cached(text).iter() {
        match span {
            Span::Text(t) => md_label(ui, t, style, query),
            Span::Bold(t) => render_inline(ui, t,
                MdStyle { bold: true, ..style }, query, depth + 1),
            Span::Italic(t) => render_inline(ui, t,
                MdStyle { italic: true, ..style }, query, depth + 1),
            Span::BoldItalic(t) => render_inline(ui, t,
                MdStyle { bold: true, italic: true, ..style }, query, depth + 1),
            Span::Strike(t) => render_inline(ui, t,
                MdStyle { strike: true, ..style }, query, depth + 1),
            Span::Code(t) => md_label(ui, t,
                MdStyle { code: true, ..style }, query),
            Span::Link { text, url } => {
                for (seg, hit) in highlight_segments(text, query) {
                    let mut rt = egui::RichText::new(seg).size(style.size)
                        .color(BLUE).underline();
                    if style.bold { rt = rt.strong(); }
                    if hit {
                        rt = rt.background_color(
                            egui::Color32::from_rgb(254, 240, 138));
                    }
                    ui.hyperlink_to(rt, url);
                }
            }
        }
    }
}

fn render_inline_wrapped(ui: &mut egui::Ui, text: &str, style: MdStyle,
                         query: &str) {
    // Preserve hard line breaks inside a paragraph.
    for (n, line) in text.split('\n').enumerate() {
        if n > 0 { ui.add_space(2.0); }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            render_inline(ui, line, style, query, 0);
        });
    }
}

/// Notice inside a modal (regression audit): one truncated line
/// + hover for the full text. A long path/error notice used
/// to wrap outside the modal ScrollArea and push the modal
/// past the screen at zoom 1.5, cutting off its buttons.
fn notice_label(ui: &mut egui::Ui, notice: &str) {
    if notice.is_empty() { return; }
    ui.add(egui::Label::new(egui::RichText::new(notice).color(MUTED))
        .truncate()).on_hover_text(notice);
}

/// Syntax segments for fenced code (regression): a small
/// dependency-free tokenizer — comments, strings, numbers,
/// keywords, types, calls. Segments concatenate back to the
/// exact code; unknown languages still get strings/numbers/
/// comments, never a mangled copy.
fn syntax_segments(code: &str, lang: &str) -> Vec<(String, egui::Color32, bool)> {
    const KW: egui::Color32 = egui::Color32::from_rgb(124, 58, 237);
    const STR: egui::Color32 = egui::Color32::from_rgb(22, 163, 74);
    const NUM: egui::Color32 = egui::Color32::from_rgb(234, 88, 12);
    const COM: egui::Color32 = egui::Color32::from_rgb(100, 116, 139);
    const CALL: egui::Color32 = egui::Color32::from_rgb(37, 99, 235);
    const TYPE: egui::Color32 = egui::Color32::from_rgb(13, 148, 136);
    const PLAIN: egui::Color32 = egui::Color32::from_rgb(30, 41, 59);
    let lang = lang.trim().to_lowercase();
    let hash_comment = matches!(lang.as_str(),
        "py" | "python" | "sh" | "bash" | "zsh" | "yaml" | "yml"
        | "toml" | "rb" | "ruby" | "pl" | "perl" | "r" | "ps1"
        | "powershell" | "dockerfile" | "make" | "makefile" | "ini");
    let dash_comment = matches!(lang.as_str(),
        "sql" | "lua" | "hs" | "haskell" | "elm");
    // Slash comments only where the language has them: a bash
    // fence's https:// URL must not gray out the line (audit).
    let slash_comment = matches!(lang.as_str(),
        "rs" | "rust" | "js" | "javascript" | "ts" | "typescript"
        | "jsx" | "tsx" | "java" | "c" | "h" | "cpp" | "c++" | "cc"
        | "go" | "php" | "swift" | "kt" | "kotlin" | "scala"
        | "css" | "scss" | "less" | "");
    let single_quote_string = matches!(lang.as_str(),
        "py" | "python" | "js" | "javascript" | "ts" | "typescript"
        | "jsx" | "tsx" | "sh" | "bash" | "zsh" | "rb" | "ruby"
        | "sql" | "php");
    const KEYWORDS: &[&str] = &[
        "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait",
        "match", "if", "else", "for", "while", "loop", "return",
        "break", "continue", "in", "of", "const", "static", "ref",
        "move", "async", "await", "use", "mod", "crate", "self",
        "Self", "super", "where", "type", "unsafe", "dyn", "as",
        "function", "var", "class", "extends", "new", "this",
        "typeof", "instanceof", "switch", "case", "default", "try",
        "catch", "finally", "throw", "throws", "import", "from",
        "export", "def", "lambda", "pass", "with", "yield", "raise",
        "global", "nonlocal", "assert", "del", "is", "not", "and",
        "or", "None", "True", "False", "null", "true", "false",
        "nil", "void", "int", "float", "double", "char", "bool",
        "boolean", "string", "long", "short", "unsigned", "signed",
        "public", "private", "protected", "final", "abstract",
        "interface", "package", "go", "defer", "chan", "map",
        "select", "func", "echo", "then", "fi", "do", "done",
        "esac", "local", "export", "source", "set", "unset",
        "SELECT", "FROM", "WHERE", "INSERT", "UPDATE", "DELETE",
        "JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "GROUP", "BY",
        "ORDER", "LIMIT", "CREATE", "TABLE", "INTO", "VALUES",
        "AND", "OR", "NOT", "NULL", "AS", "ON", "COUNT",
    ];
    let b = code.as_bytes();
    let mut out: Vec<(String, egui::Color32, bool)> = Vec::new();
    let push = |out: &mut Vec<(String, egui::Color32, bool)>,
                    seg: &str, color: egui::Color32, italic: bool| {
        if seg.is_empty() { return; }
        if let Some(last) = out.last_mut() {
            if last.1 == color && last.2 == italic {
                last.0.push_str(seg);
                return;
            }
        }
        out.push((seg.to_string(), color, italic));
    };
    let mut i = 0usize;
    while i < b.len() {
        let rest = &code[i..];
        // Comments first: a quote inside a comment stays comment.
        let line_comment = (slash_comment && rest.starts_with("//")
                && !code[..i].ends_with(':'))
            || (hash_comment && rest.starts_with('#')
                && !rest.starts_with("#["))
            || (dash_comment && rest.starts_with("--"));
        if line_comment {
            let end = rest.find('\n').unwrap_or(rest.len());
            push(&mut out, &rest[..end], COM, true);
            i += end;
            continue;
        }
        if slash_comment && rest.starts_with("/*") {
            let end = rest[2..].find("*/").map(|e| e + 4).unwrap_or(rest.len());
            push(&mut out, &rest[..end], COM, true);
            i += end;
            continue;
        }
        if rest.starts_with("<!--") {
            let end = rest[4..].find("-->").map(|e| e + 7).unwrap_or(rest.len());
            push(&mut out, &rest[..end], COM, true);
            i += end;
            continue;
        }
        let c = rest.chars().next().unwrap();
        // Rust char literal only ('x', '\\n'); lifetimes
        // ('static, 'a) are not strings (audit).
        let rust_char = lang == "rs" || lang == "rust";
        let is_string_start = c == '"'
            || (c == '`' && !hash_comment)
            || (c == '\'' && (single_quote_string
                || (rust_char && {
                    let inner: String = rest[1..].chars().take(3).collect();
                    inner.starts_with('\\')
                        || (inner.chars().count() >= 2
                            && inner.chars().nth(1) == Some('\''))
                })));
        if is_string_start {
            let needle = c.to_string().repeat(3);
            let triple = (lang == "py" || lang == "python")
                && rest.starts_with(&needle);
            let mut j = if triple { 3 } else { 1 };
            let rb = rest.as_bytes();
            while j < rb.len() {
                if rb[j] == b'\\' && !triple { j += 2; continue; }
                if triple {
                    // ASCII quote byte is always a char boundary;
                    // slicing at arbitrary j panicked on café.
                    if rb[j] == c as u8 && rest[j..].starts_with(&needle) {
                        j += 3;
                        break;
                    }
                } else if rb[j] == c as u8 {
                    j += 1;
                    break;
                } else if rb[j] == b'\n' && c != '`' {
                    break;
                }
                j += 1;
            }
            let mut j = j.min(rest.len());
            while j > 0 && !rest.is_char_boundary(j) { j -= 1; }
            push(&mut out, &rest[..j], STR, false);
            i += j.max(1);
            continue;
        }
        if c.is_ascii_digit() {
            let rb = rest.as_bytes();
            let mut j = 0;
            while j < rb.len() {
                let ch = rb[j];
                if ch.is_ascii_digit() || ch == b'_' { j += 1; }
                else if ch == b'.' && rb.get(j + 1)
                    .map(|n| n.is_ascii_digit()).unwrap_or(false) { j += 1; }
                else if matches!(ch, b'x' | b'X' | b'b' | b'o')
                    && j == 1 && rb[0] == b'0' { j += 1; }
                else if ch.is_ascii_alphabetic() && j > 1
                    && (rest[..j].contains("0x") || rest[..j].contains("0X"))
                    && ch.is_ascii_hexdigit() { j += 1; }
                else { break; }
            }
            push(&mut out, &rest[..j], NUM, false);
            i += j;
            continue;
        }
        if c.is_alphabetic() || c == '_' || c == '$' {
            let mut j = 0;
            for ch in rest.chars() {
                if ch.is_alphanumeric() || ch == '_' || ch == '$' {
                    j += ch.len_utf8();
                } else { break; }
            }
            let word = &rest[..j];
            let after = rest[j..].trim_start_matches([' ', '\t']);
            let color = if KEYWORDS.contains(&word) {
                KW
            } else if after.starts_with('(') || after.starts_with("!(") {
                CALL
            } else if word.chars().next().map(|c| c.is_uppercase())
                .unwrap_or(false) {
                TYPE
            } else {
                PLAIN
            };
            push(&mut out, word, color, false);
            i += j;
            continue;
        }
        let j = c.len_utf8();
        push(&mut out, &rest[..j], PLAIN, false);
        i += j;
    }
    if out.is_empty() { out.push((String::new(), PLAIN, false)); }
    out
}

/// Fenced code as a LayoutJob: syntax colors (regression) with
/// search hits as background on top (regression), so find still
/// shows its match inside colored code. Segments concatenate
/// back to the exact code, whitespace and indent included.
fn code_job(code: &str, lang: &str, query: &str) -> egui::text::LayoutJob {
    // Cache (audit): tokenizing a long fence every repaint is
    // pure waste; same thread-local pattern as MD_CACHE.
    thread_local! {
        static CODE_CACHE: std::cell::RefCell<
            std::collections::HashMap<u64, egui::text::LayoutJob>>
            = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        code.hash(&mut h); lang.hash(&mut h); query.hash(&mut h);
        h.finish()
    };
    if let Some(hit) = CODE_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    // Hit ranges on the WHOLE code first (audit): a phrase
    // query crossing syntax segments ("let IDOR") must still
    // highlight; per-segment search lost it.
    let mut hit_ranges: Vec<(usize, usize)> = Vec::new();
    {
        let mut at = 0usize;
        for (seg, hit) in highlight_segments(code, query) {
            if hit { hit_ranges.push((at, at + seg.len())); }
            at += seg.len();
        }
    }
    let mut job = egui::text::LayoutJob::default();
    let mut at = 0usize;
    for (seg, color, italic) in syntax_segments(code, lang) {
        let seg_start = at;
        let seg_end = at + seg.len();
        at = seg_end;
        // Split this segment at hit boundaries inside it.
        let mut cuts: Vec<usize> = vec![seg_start, seg_end];
        for (hs, he) in &hit_ranges {
            if *hs > seg_start && *hs < seg_end { cuts.push(*hs); }
            if *he > seg_start && *he < seg_end { cuts.push(*he); }
        }
        cuts.sort_unstable();
        cuts.dedup();
        for w in cuts.windows(2) {
            let (a, b) = (w[0], w[1]);
            if a == b { continue; }
            let hit = hit_ranges.iter().any(|(hs, he)| a >= *hs && b <= *he);
            job.append(&code[a..b], 0.0, egui::text::TextFormat {
                font_id: egui::FontId::monospace(15.0),
                color,
                italics: italic,
                background: if hit {
                    egui::Color32::from_rgb(254, 240, 138)
                } else {
                    egui::Color32::TRANSPARENT
                },
                ..Default::default()
            });
        }
    }
    CODE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 128 { c.clear(); }
        c.insert(key, job.clone());
    });
    job
}

/// Markdown bubble body (regression): headings, lists, quote,
/// table, code fence with header/Copy, inline marks, links,
/// search highlight. Width is the bubble's inner width.
/// Stable widget seed for one bubble (regression): table scroll
/// and reasoning/tool open state keyed on position shifted
/// when older history loaded or a live bubble finalized, so
/// state jumped to a different table/block.
fn md_seed(parts: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for part in parts { part.hash(&mut h); }
    h.finish()
}

/// Copy button label (regression): "Copied" for 1.6 s after a
/// click, then back. Pure for unit tests.
fn copy_label(now: f64, clicked_at: Option<f64>) -> &'static str {
    match clicked_at {
        Some(t) if now - t < 1.6 => "Copied",
        _ => "Copy",
    }
}

/// Thread title for the Chats list (regression): truncated
/// with an ellipsis instead of a hard cut mid-word; the
/// full title rides the hover text.
fn short_title(title: &str) -> String {
    if title.chars().count() > 24 {
        format!("{}…", title.chars().take(23).collect::<String>())
    } else {
        title.to_string()
    }
}

fn render_markdown(ui: &mut egui::Ui, text: &str, width: f32, query: &str,
                   seed: u64) {
    use ineedspace::markdown::Block;
    let base = MdStyle {
        size: 16.0, bold: false, italic: false, code: false,
        strike: false, color: egui::Color32::from_rgb(30, 41, 59),
    };
    // Parse cache: bubbles re-render every frame; parsing the
    // same message 60x/s is pure waste. Keyed by content hash,
    // cleared when full (live streaming churns entries).
    thread_local! {
        static MD_CACHE: std::cell::RefCell<
            std::collections::HashMap<u64,
                std::rc::Rc<Vec<ineedspace::markdown::Block>>>>
            = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let blocks = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        let key = h.finish();
        MD_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if let Some(hit) = c.get(&key) { return hit.clone(); }
            if c.len() > 256 { c.clear(); }
            let parsed = std::rc::Rc::new(ineedspace::markdown::parse(text));
            c.insert(key, parsed.clone());
            parsed
        })
    };
    for (block_idx, block) in blocks.iter().enumerate() {
        match block {
            Block::Para(t) => render_inline_wrapped(ui, t, base, query),
            Block::Heading(level, t) => {
                ui.add_space(4.0);
                let size = match *level { 1 => 20.0, 2 => 18.0, _ => 16.0 };
                render_inline_wrapped(ui, t,
                    MdStyle { size, bold: true, ..base }, query);
                ui.add_space(2.0);
            }
            Block::ListItem { indent, marker, checked, text } => {
                ui.horizontal_top(|ui| {
                    ui.add_space(((*indent).min(4) as f32) * 16.0);
                    let glyph = match *checked {
                        Some(true) => "\u{2611}".to_string(),
                        Some(false) => "\u{2610}".to_string(),
                        None => marker.clone(),
                    };
                    ui.colored_label(MUTED, glyph);
                    ui.vertical(|ui| {
                        render_inline_wrapped(ui, text, base, query);
                    });
                });
            }
            Block::Quote(t) => {
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(248, 250, 252))
                    .stroke(egui::Stroke::new(1.0,
                        egui::Color32::from_rgb(203, 213, 225)))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        render_inline_wrapped(ui, t,
                            MdStyle { color: MUTED, italic: true, ..base },
                            query);
                    });
            }
            Block::Rule => { ui.separator(); }
            Block::Table { head, rows } => {
                egui::ScrollArea::horizontal()
                    .id_salt(("md-table", seed, block_idx))
                    .show(ui, |ui| {
                        egui::Grid::new(("md-grid", seed, block_idx))
                            .striped(true)
                            .spacing([10.0, 4.0])
                            .show(ui, |ui| {
                                for cell in head {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(240.0, 0.0),
                                        egui::Layout::left_to_right(egui::Align::Min)
                                            .with_main_wrap(true), |ui| {
                                        ui.set_max_width(240.0);
                                        ui.spacing_mut().item_spacing.x = 0.0;
                                        render_inline(ui, cell,
                                            MdStyle { bold: true, size: 15.0, ..base },
                                            query, 0);
                                    });
                                }
                                ui.end_row();
                                for row in rows {
                                    for cell in row {
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(240.0, 0.0),
                                            egui::Layout::left_to_right(egui::Align::Min)
                                                .with_main_wrap(true), |ui| {
                                            ui.set_max_width(240.0);
                                            ui.spacing_mut().item_spacing.x = 0.0;
                                            render_inline(ui, cell,
                                                MdStyle { size: 15.0, ..base },
                                                query, 0);
                                        });
                                    }
                                    ui.end_row();
                                }
                            });
                    });
            }
            Block::Code { lang, code } => {
                // Code header (approved design): traffic dots,
                // language/file, Copy. A first code line that is
                // not a language token stays code (parser only
                // takes the fence info string as lang).
                let head = if lang.is_empty() { "code".to_string() } else { lang.clone() };
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(241, 245, 249))
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_min_width((width - 36.0).max(120.0));
                        ui.horizontal(|ui| {
                            for c in [RED, egui::Color32::from_rgb(245, 158, 11),
                                      egui::Color32::from_rgb(34, 197, 94)] {
                                ui.colored_label(c, "\u{25cf}");
                            }
                            ui.add(egui::Label::new(
                                egui::RichText::new(head).color(MUTED))
                                .truncate());
                            ui.with_layout(egui::Layout::right_to_left(
                                egui::Align::Center), |ui| {
                                // Copy feedback (regression): label
                                // flips to Copied for 1.6 s, keyed
                                // by code hash so live finalize
                                // does not drop the state.
                                let key = egui::Id::new(
                                    ("copied", md_seed(&[code])));
                                let now = ui.ctx().input(|i| i.time);
                                let clicked_at: Option<f64> =
                                    ui.ctx().data(|d| d.get_temp(key));
                                let label = copy_label(now, clicked_at);
                                if ui.small_button(label).clicked() {
                                    ui.ctx().copy_text(code.clone());
                                    ui.ctx().data_mut(|d|
                                        d.insert_temp(key, now));
                                }
                                if label == "Copied" {
                                    ui.ctx().request_repaint_after(
                                        std::time::Duration::from_millis(200));
                                }
                            });
                        });
                        ui.separator();
                        // Horizontal scroll (regression): long
                        // lines keep alignment instead of
                        // wrapping into unreadable code.
                        let mut job = code_job(code, lang, query);
                        job.wrap = egui::text::TextWrapping::no_max_width();
                        egui::ScrollArea::horizontal()
                            .id_salt(("md-code", seed, block_idx))
                            .show(ui, |ui| {
                                ui.add(egui::Label::new(job)
                                    .wrap_mode(egui::TextWrapMode::Extend)
                                    .selectable(true));
                            });
                        let nlines = code.lines().count();
                        ui.colored_label(MUTED,
                            format!("{nlines} line{}", if nlines == 1 { "" } else { "s" }));
                    });
            }
        }
        ui.add_space(3.0);
    }
}

/// Honest status label. "ready" only while a turn channel is live
/// (starting/running); a kept partial reply after an error is idle,
/// not ready forever. A held tab on an idle agent is "tab held",
/// not a paused turn that does not exist.
fn status_label(
    is_live: bool,
    paused: bool,
    waiting: bool,
    running: bool,
    turn_channel_live: bool,
    external_running: bool,
) -> (&'static str, egui::Color32) {
    if external_running && !is_live {
        ("running (other window)", BLUE)
    } else if paused && is_live && running {
        ("paused, waiting for you", RED)
    } else if paused {
        ("tab held by you", RED)
    } else if !is_live {
        ("idle", MUTED)
    } else if waiting {
        ("waiting for you", RED)
    } else if running {
        ("running", BLUE)
    } else if turn_channel_live {
        ("ready", BLUE)
    } else {
        ("idle", MUTED)
    }
}

type BgRegistry = std::sync::Arc<std::sync::Mutex<
    std::collections::HashMap<String, std::sync::Arc<TurnControl>>>>;

/// Register a background turn so the GUI can see and Stop it
/// (regression). Fresh control per turn; origin stays background,
/// so permission still declines with no modal.
fn bg_register(registry: &BgRegistry, agent_id: &str)
    -> std::sync::Arc<TurnControl> {
    let control = std::sync::Arc::new(TurnControl::new());
    if let Ok(mut m) = registry.lock() {
        m.insert(agent_id.to_string(), control.clone());
    }
    control
}
fn bg_unregister(registry: &BgRegistry, agent_id: &str,
                 control: &std::sync::Arc<TurnControl>) {
    if let Ok(mut m) = registry.lock() {
        if m.get(agent_id).map(|c| std::sync::Arc::ptr_eq(c, control))
            .unwrap_or(false) {
            m.remove(agent_id);
        }
    }
}

/// Logical width where left min 210 + right min 230 + center
/// 420 + separators fit. At 1366 physical / 150% DPI = 911
/// logical the panel must still show (regression); 980 hid it.
const RIGHT_PANEL_MIN_W: f32 = 872.0;
fn panel_toggle(show_side: bool, width: f32) -> (bool, Option<&'static str>) {
    if width < RIGHT_PANEL_MIN_W {
        if show_side {
            (true, Some("Panel needs a wider window (872px or more). It will return when there is room."))
        } else {
            (true, Some("Panel will show when the window is 872px or wider."))
        }
    } else {
        (!show_side, None)
    }
}

/// Right panel split (regression): Todo and Browser each own a
/// fixed slice with its own scroll, so a long todo list can
/// never push the browser (or its takeover Done button) off
/// screen, and a tall browser frame never buries the tasks.
/// Todo height adapts to task count (regression), capped at
/// ~42% so a long list scrolls; Browser takes the rest.
fn todo_desired_height(count: usize) -> f32 {
    // Agent-owned Todo (owner correction 2027-01-02): no
    // manual Add row, user only watches progress/status.
    // Title + empty line, or title + progress + rows.
    if count == 0 { 96.0 } else { 92.0 + count as f32 * 24.0 }
}
fn right_split_heights(total: f32, desired_todo: f32) -> (f32, f32) {
    let total = total.max(0.0);
    let avail = (total - 14.0).max(0.0);
    // Adaptive (regression): few tasks no longer leave a void
    // above the pinned Add row; the old 42% cap still bounds
    // long lists so Browser/Done never get pushed out.
    let cap = (avail * 0.42).clamp(150.0_f32.min(avail), 340.0_f32.max(avail * 0.42));
    // No threshold branch: a 1px resize must not snap Todo
    // by ~48px (regression audit). Cap + Browser floor only.
    let todo = desired_todo.min(cap).min((avail - 120.0).max(0.0)).min(avail);
    (todo, avail - todo)
}

/// Takeover banner wording: accurate whether or not a turn is
/// running right now (the pause lands at the next generation
/// boundary, or before the next prompt is sent).
fn takeover_banner(reason: &str, left_secs: u64) -> String {
    format!(
        "You hold the tab: {reason}. This agent pauses at its next step; Done resumes it. Expires in {left_secs}s."
    )
}

fn avatar_texture(ctx: &egui::Context, index: u8) -> Option<egui::TextureHandle> {
    let bytes = AVATAR_BYTES[(index.min(6)) as usize];
    let img = image::load_from_memory(bytes).ok()?;
    let thumb = img.thumbnail(128, 128).to_rgba8();
    let (w, h) = thumb.dimensions();
    let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &thumb.into_raw());
    Some(ctx.load_texture(format!("avatar-{index}"), color, Default::default()))
}

/// Thumbnail texture with a dimension cap checked BEFORE decode
/// (audit regression): a small PNG can declare hundreds of megapixels
/// and freeze/OOM the GUI on image::open. None = not a usable image.
/// Decode half of load_thumb (regression): runs on a worker
/// for Files preview, where a 32 MB / 40 MP photo froze
/// the click frame. Texture upload stays on the UI thread.
fn decode_thumb(path: &std::path::Path, max: u32)
    -> Option<egui::ColorImage> {
    // Guarded capped read, decode from memory (regression): the
    // old image_dimensions + image::open re-opened the path
    // twice; a FIFO swap blocked a GUI frame, a symlink swap
    // thumbnailed a file outside the attachments folder.
    let bytes = ineedspace::store::read_file_guarded(path, 32 * 1024 * 1024).ok()?;
    let (w, h) = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format().ok()?.into_dimensions().ok()?;
    if w > 8192 || h > 8192 || (w as u64) * (h as u64) > 40_000_000 {
        return None;
    }
    let img = image::load_from_memory(&bytes).ok()?;
    let thumb = img.thumbnail(max, max).to_rgba8();
    let (w, h) = thumb.dimensions();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize], &thumb.into_raw()))
}

/// Reserve a preview worker slot (regression): at most 3 live
/// preview threads (current + superseded). Caller decrements
/// when the worker finishes; a superseded worker's result is
/// dropped with its receiver, but it still holds a slot until
/// its read/decode actually ends.
fn preview_worker_slot(
    active: &std::sync::atomic::AtomicUsize,
) -> bool {
    use std::sync::atomic::Ordering;
    let mut cur = active.load(Ordering::SeqCst);
    loop {
        if cur >= 3 {
            return false;
        }
        match active.compare_exchange(
            cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(seen) => cur = seen,
        }
    }
}

/// Throttle gate (regression): true at most once per interval.
fn poll_due(last: &mut Option<std::time::Instant>, ms: u64) -> bool {
    let now = std::time::Instant::now();
    match last {
        Some(t) if now.duration_since(*t)
            < Duration::from_millis(ms) => false,
        _ => { *last = Some(now); true }
    }
}

fn load_thumb(ctx: &egui::Context, path: &std::path::Path, max: u32)
    -> Option<egui::TextureHandle> {
    let color = decode_thumb(path, max)?;
    Some(ctx.load_texture(
        format!("thumb-{max}-{}", path.display()), color, Default::default()))
}

/// Chat render blocks: streaming reasoning arrives as many tiny
/// history rows and tool updates repeat, so consecutive reasoning
/// chunks merge into one collapsible block and identical
/// consecutive tool rows collapse with a count. Without this a
/// live turn renders as dozens of one-word "Reasoning" headers.
enum ChatBlock<'a> {
    Reasoning { text: String, ts_ms: u128 },
    Tool { text: &'a str, ts_ms: u128, count: usize },
    Msg(&'a ineedspace::store::Message),
}

fn group_history<'a>(history: &'a [ineedspace::store::Message]) -> Vec<ChatBlock<'a>> {
    let mut out: Vec<ChatBlock<'a>> = Vec::new();
    for msg in history {
        match msg.kind.as_str() {
            "reasoning" => match out.last_mut() {
                Some(ChatBlock::Reasoning { text, .. }) => text.push_str(&msg.text),
                _ => out.push(ChatBlock::Reasoning {
                    text: msg.text.clone(), ts_ms: msg.ts_ms,
                }),
            },
            "tool" => match out.last_mut() {
                Some(ChatBlock::Tool { text, count, .. }) if *text == msg.text => {
                    *count += 1;
                }
                _ => out.push(ChatBlock::Tool {
                    text: &msg.text, ts_ms: msg.ts_ms, count: 1,
                }),
            },
            _ => out.push(ChatBlock::Msg(msg)),
        }
    }
    out
}

/// One-line header preview for a reasoning block.
fn reasoning_preview(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let head: String = flat.chars().take(48).collect();
    if flat.chars().count() > 48 { format!("{head}...") } else { head }
}

/// Browser viewport sizes (regression): the right-panel slice is a
/// portrait 480x720 page; Expand switches the emulated page to a
/// landscape 1280x800 overlay (real reflow, not an upscale).
const PANE_VIEWPORT: (u32, u32) = (480, 720);
const EXPANDED_VIEWPORT: (u32, u32) = (1280, 800);

/// File stamp for the per-frame IO caches: (len, mtime). A cache
/// entry is re-stat'ed at most once per interval, and the file is
/// only re-read/re-parsed when the stamp actually changed.
type FileStamp = (u64, Option<std::time::SystemTime>);
fn file_stamp(path: &std::path::Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok();
    (meta.as_ref().map(|m| m.len()).unwrap_or(0),
     meta.and_then(|m| m.modified().ok()))
}
fn should_recheck(elapsed: Duration, interval: Duration) -> bool {
    elapsed >= interval
}

/// Stamp caches re-parse at least this often even when the
/// stamp looks unchanged (regression audit): a same-length
/// rewrite with a preserved/coarse mtime (compaction, copy,
/// FAT) must not make the display stale forever. Display
/// only; enforcement paths always read fresh.
const CACHE_MAX_AGE: Duration = Duration::from_secs(30);

/// Which dialog layer is drawn (regression): wizard, team and
/// settings are all real modals now, so exactly one is drawn at
/// a time instead of stacking backdrops. Team wins over
/// settings because Settings opens Team (closing Team returns
/// to the settings underneath, state kept); wizard wins over
/// both because New agent is an explicit fresh start. Decision
/// modals (permission/remote) still own the screen above all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModalLayer { None, Wizard, Team, Settings }
fn modal_layer(wizard: bool, team: bool, settings: bool) -> ModalLayer {
    if wizard { ModalLayer::Wizard }
    else if team { ModalLayer::Team }
    else if settings { ModalLayer::Settings }
    else { ModalLayer::None }
}

/// Modal width that always fits the screen (regression): the old
/// `(width - 64).clamp(320, cap)` forced 320 pt even when zoom
/// 1.5 on a small window left less than that, pushing Close /
/// decision buttons off-screen. Cap is the design width; the
/// floor shrinks with the screen instead of overflowing it.
fn modal_width(screen_w: f32, cap: f32) -> f32 {
    let avail = (screen_w - 32.0).max(120.0);
    avail.min(cap).max(200.0_f32.min(avail))
}

/// Scroll-body height inside a modal (regression): screen height
/// minus the header/footer chrome, capped at the design
/// height, floored low enough that zoom 1.5 (485 pt tall on a
/// 728 px screen) still leaves the buttons below reachable.
fn modal_body_height(screen_h: f32, chrome: f32, cap: f32) -> f32 {
    let avail = (screen_h - chrome).max(80.0);
    avail.min(cap).max(120.0_f32.min(avail))
}

/// egui key + modifiers -> CDP key for the held pane (regression).
/// None = let the following Text event type it (plain printable
/// keys, so layout/shift produce the right character). With
/// Ctrl/Alt/Meta held there is no text: Ctrl+A must select, not
/// type. Special keys always dispatch, with Shift kept, so
/// Shift+Tab / Ctrl+Arrow / Alt+Arrow reach the page.
fn cdp_key_for(key: egui::Key, m: egui::Modifiers) -> Option<BrowserKey> {
    use egui::Key as K;
    let modifiers = (if m.alt { 1 } else { 0 })
        | (if m.ctrl { 2 } else { 0 })
        | (if m.mac_cmd { 4 } else { 0 })
        | (if m.shift { 8 } else { 0 });
    let chord = m.ctrl || m.alt || m.mac_cmd;
    let (name, code, vk, text): (&str, &str, Option<u32>, Option<&str>) =
        match key {
            K::ArrowUp => ("ArrowUp", "ArrowUp", Some(38), None),
            K::ArrowDown => ("ArrowDown", "ArrowDown", Some(40), None),
            K::ArrowLeft => ("ArrowLeft", "ArrowLeft", Some(37), None),
            K::ArrowRight => ("ArrowRight", "ArrowRight", Some(39), None),
            K::Escape => ("Escape", "Escape", Some(27), None),
            K::Tab => ("Tab", "Tab", Some(9), None),
            K::Backspace => ("Backspace", "Backspace", Some(8), None),
            K::Delete => ("Delete", "Delete", Some(46), None),
            K::Insert => ("Insert", "Insert", Some(45), None),
            K::Home => ("Home", "Home", Some(36), None),
            K::End => ("End", "End", Some(35), None),
            K::PageUp => ("PageUp", "PageUp", Some(33), None),
            K::PageDown => ("PageDown", "PageDown", Some(34), None),
            K::Enter => ("Enter", "Enter", Some(13), Some("\r")),
            K::Space => (" ", "Space", Some(32), Some(" ")),
            K::F1 => ("F1", "F1", Some(112), None),
            K::F2 => ("F2", "F2", Some(113), None),
            K::F3 => ("F3", "F3", Some(114), None),
            K::F4 => ("F4", "F4", Some(115), None),
            K::F5 => ("F5", "F5", Some(116), None),
            K::F6 => ("F6", "F6", Some(117), None),
            K::F7 => ("F7", "F7", Some(118), None),
            K::F8 => ("F8", "F8", Some(119), None),
            K::F9 => ("F9", "F9", Some(120), None),
            K::F10 => ("F10", "F10", Some(121), None),
            K::F11 => ("F11", "F11", Some(122), None),
            K::F12 => ("F12", "F12", Some(123), None),
            K::F13 => ("F13", "F13", Some(124), None),
            K::F14 => ("F14", "F14", Some(125), None),
            K::F15 => ("F15", "F15", Some(126), None),
            K::F16 => ("F16", "F16", Some(127), None),
            K::F17 => ("F17", "F17", Some(128), None),
            K::F18 => ("F18", "F18", Some(129), None),
            K::F19 => ("F19", "F19", Some(130), None),
            K::F20 => ("F20", "F20", Some(131), None),
            K::F21 => ("F21", "F21", Some(132), None),
            K::F22 => ("F22", "F22", Some(133), None),
            K::F23 => ("F23", "F23", Some(134), None),
            K::F24 => ("F24", "F24", Some(135), None),
            K::Minus => ("-", "Minus", Some(189), None),
            K::Equals | K::Plus => ("=", "Equal", Some(187), None),
            K::Comma => (",", "Comma", Some(188), None),
            K::Period => (".", "Period", Some(190), None),
            K::Slash => ("/", "Slash", Some(191), None),
            K::Backslash | K::Pipe => ("\\", "Backslash", Some(220), None),
            K::Semicolon | K::Colon => (";", "Semicolon", Some(186), None),
            K::Quote => ("'", "Quote", Some(222), None),
            K::OpenBracket | K::OpenCurlyBracket =>
                ("[", "BracketLeft", Some(219), None),
            K::CloseBracket | K::CloseCurlyBracket =>
                ("]", "BracketRight", Some(221), None),
            K::Backtick => ("`", "Backquote", Some(192), None),
            K::Questionmark => ("/", "Slash", Some(191), None),
            K::Exclamationmark => ("1", "Digit1", Some(49), None),
            K::Copy => ("c", "KeyC", Some(67), None),
            K::Cut => ("x", "KeyX", Some(88), None),
            K::Paste => ("v", "KeyV", Some(86), None),
            K::BrowserBack => ("BrowserBack", "BrowserBack", Some(166), None),
            _ => {
                // Letters/digits only matter as chords here; a
                // plain press arrives as a Text event instead.
                if !chord { return None; }
                let name = format!("{key:?}");
                let mut chars = name.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if c.is_ascii_alphabetic() => {
                        return Some(BrowserKey {
                            key: c.to_ascii_lowercase().to_string(),
                            code: format!("Key{c}"), modifiers,
                            text: None, vk: Some(c as u32),
                        });
                    }
                    _ => {
                        if let Some(d) = name.strip_prefix("Num")
                            .filter(|d| d.len() == 1) {
                            return Some(BrowserKey {
                                key: d.to_string(),
                                code: format!("Digit{d}"), modifiers,
                                text: None,
                                vk: d.chars().next().map(|c| c as u32),
                            });
                        }
                        return None;
                    }
                }
            }
        };
    // Plain printable punctuation/space: Text event types it.
    let printable = matches!(key, K::Space | K::Minus | K::Equals
        | K::Plus | K::Comma | K::Period | K::Slash | K::Backslash
        | K::Pipe | K::Semicolon | K::Colon | K::Quote
        | K::OpenBracket | K::CloseBracket | K::OpenCurlyBracket
        | K::CloseCurlyBracket | K::Backtick | K::Questionmark
        | K::Exclamationmark);
    if printable && !chord { return None; }
    Some(BrowserKey {
        key: name.into(), code: code.into(), modifiers,
        text: if chord { None } else { text.map(str::to_string) },
        vk,
    })
}

/// One browser pane per agent: own profile, CDP session, URL,
/// takeover state, frame. Switching agents switches panes; another
/// agent's logged-in tab is never shown or driven.
struct Pane {
    state: BrowserState,
    /// URL bar edit buffer.
    url: String,
    /// Last known page URL (regression), synced from the active
    /// CDP target in poll; `url` follows it only while the
    /// person has not typed over it (`url_dirty`).
    current_url: String,
    url_dirty: bool,
    input: String,
    cdp: Option<CdpBrowser>,
    texture: Option<egui::TextureHandle>,
    frames: u64,
    /// A worker thread is launching/connecting this pane's
    /// browser; Open is inert until its result lands in poll().
    connecting: bool,
    /// Expanded overlay (regression): full-window pane at
    /// EXPANDED_VIEWPORT instead of the right-panel slice.
    expanded: bool,
    /// Keyboard goes to the page (regression): set by clicking the
    /// held frame / Take over / Expand while held, released by
    /// clicking outside the frame, Done, or Release keys.
    kbd_focus: bool,
    /// Last rendered frame rect, so a click outside it can
    /// release the keyboard back to the app.
    frame_rect: Option<egui::Rect>,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            state: BrowserState::default(),
            url: "https://duckduckgo.com".into(),
            current_url: String::new(),
            url_dirty: false,
            input: String::new(),
            cdp: None,
            texture: None,
            frames: 0,
            connecting: false,
            expanded: false,
            kbd_focus: false,
            frame_rect: None,
        }
    }
}

enum UiEvent {
    Agent(AgentEvent),
    Done(Result<String, String>),
}

pub struct App {
    store: Store,
    agents: Vec<Agent>,
    selected: usize,
    input: String,
    /// Per-agent turn state (regression): agents run in parallel,
    /// each with its own control (steer/stop/permission/pause),
    /// event channel and live bubble. One global slot serialized
    /// every agent behind the slowest hunt.
    controls: std::collections::HashMap<String, std::sync::Arc<TurnControl>>,
    rxs: std::collections::HashMap<String, Receiver<UiEvent>>,
    live_texts: std::collections::HashMap<String, String>,
    panes: std::collections::HashMap<String, Pane>,
    zoom: f32,
    show_settings: bool,
    show_wizard: bool,
    wiz_name: String,
    wiz_avatar: u8,
    wiz_harness: String,
    wiz_workspace: String,
    confirm_delete: bool,
    delete_purge: bool,
    close_ask: bool,
    attachments: Vec<String>,
    /// Source path per attachment, parallel to `attachments`:
    /// dedupe by source before copying (the old dst check
    /// could never fire, dst names are always unique).
    attachment_sources: Vec<String>,
    thumbs: Vec<(String, egui::TextureHandle)>,
    notice: String,
    install_rx: Option<Receiver<String>>,
    /// Voice result carries the agent it was recorded for: a
    /// transcript must never land in another agent's composer.
    voice_rx: Option<Receiver<(String, String, Result<String, String>)>>,
    voice_stash: std::collections::HashMap<String, String>,
    show_team: bool,
    /// Agent the team panel was opened for (regression addendum):
    /// a takeover auto-switch must not retarget the inbox /
    /// routine / deliver sender mid-typing, same class as the
    /// settings binding in regression.
    team_agent_id: Option<String>,
    team_tab: usize,
    mail_to: String,
    mail_text: String,
    channel_name: String,
    channel_text: String,
    routine_text: String,
    routine_minutes: String,
    /// Team drafts per agent (regression): mail/routine/channel/
    /// workflow buffers used to be global, so typing as Scout,
    /// closing, switching to Hunter and reopening retargeted
    /// the same text (routine/deliver bind to the open agent).
    /// Buffers above belong to `team_draft_agent_id`; opening
    /// for another agent stashes and restores.
    team_drafts: std::collections::HashMap<String, TeamDraft>,
    team_draft_agent_id: Option<String>,
    last_routine_check: std::time::Instant,
    /// Files waiting to attach, each with its target agent id
    /// (None = whoever is selected, demo env only). A picker result
    /// for agent A must not attach to B after a switch.
    /// Third field: scan root for Files-listing attaches
    /// (regression audit). A listed file swapped for a symlink
    /// out of the workspace between scan and click must not
    /// be copied in; picker/drop attaches keep follow
    /// behaviour (the person picked that exact file).
    pending_attach: Vec<(Option<String>, String, Option<String>)>,
    takeover_demo: bool,
    avatar_tex: Vec<Option<egui::TextureHandle>>,
    show_side: bool,
    wiz_step: usize,
    search: String,
    top_tab: usize,
    pinned_only: bool,
    wf_name: String,
    wf_steps: String,
    custom_label: String,
    custom_cmd: String,
    catalog_search: String,
    settings_tab: usize,
    bg_rx: Option<Receiver<String>>,
    picker_rx: Option<Receiver<(String, String, Result<Option<String>, String>)>>,
    /// Remote inputs waiting for the owner decision here.
    remote_pending: Vec<extras::RemotePending>,
    remote_check: std::time::Instant,
    remote_rx: Option<Receiver<String>>,
    /// Browser connect results: (agent id, agent name, session).
    /// Connect can take ~20 s (launch + debug port + handshake);
    /// it runs on a worker so the GUI never freezes on Open.
    browser_tx: Sender<(String, String, Result<CdpBrowser, String>)>,
    browser_rx: Receiver<(String, String, Result<CdpBrowser, String>)>,
    /// Settings name draft (agent id, text): the stored name is
    /// re-cloned every frame, so without a draft clearing the field
    /// to retype snapped back to the old name.
    settings_name_draft: Option<(String, String)>,
    /// Agent the settings modal was opened for (regression audit):
    /// a takeover auto-switch or external delete must not
    /// retarget an open Danger/Plugins tab at another agent.
    settings_agent_id: Option<String>,
    notice_seen: String,
    notice_since: std::time::Instant,
    /// History cache (regression): agent id -> (stamp, checked at,
    /// messages). Re-stat'ed at most every 250 ms per agent and
    /// re-parsed only when chat.jsonl changed; the Rc makes the
    /// per-frame roster/chat read a pointer clone, not a copy of
    /// up to 200 messages per agent per frame.
    history_cache: std::collections::HashMap<
        String,
        (FileStamp, std::time::Instant, std::time::Instant, usize,
         std::rc::Rc<Vec<ineedspace::store::Message>>),
    >,
    /// Todo cache: same shape; todo.json was read+parsed every
    /// frame. Own saves invalidate the entry for instant update.
    todo_cache: std::collections::HashMap<
        String,
        (FileStamp, std::time::Instant, std::time::Instant,
         std::rc::Rc<Result<Vec<ineedspace::store::TodoItem>, String>>),
    >,
    /// Roster stamp + last check: agents.json is stat'ed once a
    /// second in poll() and re-read only when it changed (CLI /
    /// another window creating an agent shows up without a
    /// restart; the roster itself was never re-read per frame).
    roster_stamp: FileStamp,
    roster_checked: std::time::Instant,
    /// Last actual roster parse, for the CACHE_MAX_AGE cap.
    roster_parsed: std::time::Instant,
    /// "running (other window)" per agent, probed once a second
    /// in poll() instead of opening every agent's turn.lock on
    /// every roster row every frame.
    external_running: std::collections::HashMap<String, bool>,
    external_stopping: std::collections::HashSet<String>,
    /// Files view listing cache: recursive walk + stat per file
    /// was per frame; now at most every 2 s per agent. Rows
    /// carry precomputed rel/lowercase/size (regression) and a
    /// generation so the filter cache can key on the listing.
    /// Per (agent, area+dir), capped at 8 entries (regression
    /// audit): one slot meant A->B->A discarded a listing
    /// scanned a second earlier and blanked the view.
    files_cache: std::collections::HashMap<(String, String),
        (std::time::Instant, u64, std::rc::Rc<Vec<FileRow>>, bool, usize)>,
    files_gen: u64,
    /// Last scan failure for (agent, dir_key) + retry time:
    /// a dead worker must say so, never fabricate an empty
    /// listing, and must not respawn every frame.
    files_error: Option<(String, String, String)>,
    files_retry_after: Option<(String, String, std::time::Instant)>,
    /// Files walk worker (regression): the budgeted walk still
    /// stat'ed up to 20k entries on the UI thread every 2 s
    /// refresh, freezing the frame on a big workspace. One
    /// scan at a time; a generation drops stale results; the
    /// previous listing for the same view stays on screen
    /// while it refreshes, and another agent/area's listing
    /// is never shown as this view's.
    files_rx: Option<Receiver<FilesResult>>,
    files_inflight: Option<(u64, String, String)>,
    /// Cancel flag for the inflight walk (regression): switching
    /// agent/area cancels the other view's scan instead of
    /// waiting out a slow filesystem, and the person can
    /// cancel a refresh by hand.
    files_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Live walk threads incl. abandoned superseded ones
    /// (regression audit): cancel is cooperative, a worker stuck
    /// in one syscall never sees it, so switching views must
    /// not spawn unbounded stuck threads.
    files_active_walks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    files_scan_gen: u64,
    /// Filtered row indices for (generation, query).
    files_filter_cache: Option<(u64, String, std::rc::Rc<Vec<usize>>)>,
    /// Files preview (regression): selected (agent id, path) and
    /// its bounded text, keyed by path+mtime+len so an edited
    /// file re-previews but a repaint never re-reads.
    /// (agent id, dir_key, path): area is part of the key
    /// (regression audit), same rel path in agent folder vs
    /// workspace must not preview/attach the wrong file.
    file_selected: Option<(String, String, String)>,
        file_preview_cache: Option<(String, std::time::SystemTime, u64,
        std::rc::Rc<Option<(String, bool)>>)>,
    /// Preview workers (regression): image decode and text read
    /// off the UI thread, keyed like their caches.
    preview_img_rx: Option<Receiver<(String, Option<egui::ColorImage>)>>,
    preview_img_inflight: Option<String>,
    preview_text_rx: Option<Receiver<(String, std::time::SystemTime, u64,
        Option<(String, bool)>)>>,
    preview_text_inflight: Option<String>,
    /// Live preview workers incl. superseded ones (regression):
    /// selecting another file starts its preview at once
    /// instead of waiting on a hung network read, but rapid
    /// clicking must not spawn unbounded decode threads.
    preview_active_workers: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Proof/demo: expand the pane as soon as it connects.
    browser_expand_demo: bool,
    /// Per-agent composer draft: switching agents (including the
    /// takeover auto-switch) must not erase typed text/attachments.
    drafts: std::collections::HashMap<String, Draft>,
    /// Thread list cache: (agent id, refreshed at, threads).
    /// Listing reads each archive head; never per frame.
    threads_cache: Option<(String, std::time::Instant, Vec<ineedspace::store::ThreadInfo>)>,
    /// History attachment thumbnails by path (None = not an image
    /// or over the dimension cap; never retried per frame).
    hist_thumbs: std::collections::HashMap<String, Option<egui::TextureHandle>>,
    /// Stop completely clicked: the next close request is real.
    close_confirmed: bool,
    /// Background turns (routine/mailbox/workflow) registered by
    /// agent id (regression): before this they ran on detached
    /// controls, invisible in the roster and impossible to Stop
    /// from the GUI even though comments claimed otherwise.
    bg_registry: std::sync::Arc<std::sync::Mutex<
        std::collections::HashMap<String, std::sync::Arc<TurnControl>>>>,
    bg_event_tx: Sender<(String, AgentEvent)>,
    bg_event_rx: Receiver<(String, AgentEvent)>,
    bg_seen: std::collections::HashSet<String>,
    /// History page size per agent (regression pagination).
    history_limits: std::collections::HashMap<String, usize>,
    /// Roster/thread content search (regression): runs on a worker
    /// thread, never the UI thread. `search_roster` is the last
    /// completed scan for `search_done_query`; while a newer
    /// query scans, rows stay visible instead of vanishing.
    search_gen: u64,
    search_rx: Option<Receiver<SearchResult>>,
    search_inflight: Option<(u64, String)>,
    search_done_query: String,
    search_done_thread_agent: String,
    search_roster: std::collections::HashMap<String, bool>,
    search_stamps: std::collections::HashMap<String, (u64, u128)>,
    search_recheck: std::time::Instant,
    /// Installed manifests cache for Settings > Plugins:
    /// re-read at most every 2 s, not parsed per frame.
    /// (refreshed at, (plugin, manifest hash) rows, bad rows):
    /// the hash the tick binds is computed once per refresh,
    /// not per plugin per frame (regression audit).
    plugins_cache: Option<(std::time::Instant,
        Vec<(team::Plugin, String)>, Vec<String>)>,
    /// Team panel event-log cache (regression): one parse of
    /// events.jsonl for every tab, stamp-checked at most every
    /// 250 ms. The panel used to re-read and re-parse the whole
    /// log per repaint (inbox/channel/routines/workflows, plus
    /// workflow_runs once per workflow row). Own mutations in
    /// the panel invalidate it for an instant update.
    team_events_cache: Option<(FileStamp, std::time::Instant,
        std::time::Instant, std::rc::Rc<Vec<mailbox::Event>>)>,
    /// Harness detection cache (regression): statuses() resolves
    /// every CLI command against PATH + install dirs, and the
    /// custom list re-read its JSON and resolved each command,
    /// all per frame in wizard/settings. Refreshed every 2 s
    /// and invalidated when an install finishes or a custom
    /// harness is added, so "ready" still appears promptly.
    harness_cache: Option<(std::time::Instant,
        Vec<harness::HarnessStatus>,
        Vec<(harness::CustomHarness, bool)>,
        Option<String>)>,
    /// Settings Agent-tab IO cache (regression): skills list
    /// (two directory walks) per agent, refreshed every 2 s.
    skills_cache: Option<(String, std::time::Instant,
        Vec<(String, skills::SkillScope)>)>,
    /// Workspace-folder existence for the settings warning:
    /// (agent id, path, checked at, is_dir), 2 s refresh
    /// instead of a stat per frame.
    workspace_dir_cache: Option<(String, String,
        std::time::Instant, bool)>,
    /// In-chat find (regression): (agent, query, match ordinal,
    /// scroll pending). Top search doubles as find query.
    find_state: Option<(String, String, usize, bool)>,
    /// Thread content-search cache: (agent, query, at, hits).
    thread_hits_cache: Option<(String, String, (u64, u128),
        Vec<ineedspace::store::ThreadHit>)>,
    /// Debounce: (query, changed at). Search scans files, so it
    /// waits for typing to pause instead of scanning per key.
    search_debounce: (String, std::time::Instant),
    /// Files view per agent: true = workspace folder.
    files_ws: std::collections::HashMap<String, bool>,
    /// Files rows shown per (agent, area, search) (regression):
    /// Show more past the first 200 without rendering 5000 rows
    /// per frame by default. Keyed so switching agent, area, or
    /// search starts back at 200 instead of inheriting a huge
    /// list (and its per-frame cost) from another view.
    files_limits: std::collections::HashMap<String, usize>,
    /// Single-instance lock held for the GUI lifetime (regression).
    _instance_lock: Option<ineedspace::store::FileLock>,
    focus_stamp: FileStamp,
    /// Per-frame IO throttles (regression): takeover-request and
    /// focus-request files polled at most every 300 ms, not
    /// every repaint; avatar decode tried once per index.
    last_takeover_poll: Option<std::time::Instant>,
    last_focus_poll: Option<std::time::Instant>,
    avatar_tried: [bool; 7],
}

/// One completed worker search scan (regression).
struct SearchResult {
    gen: u64,
    query: String,
    thread_agent: String,
    /// Stamps unchanged since the last scan: keep old results.
    unchanged: bool,
    roster: std::collections::HashMap<String, bool>,
    stamps: std::collections::HashMap<String, (u64, u128)>,
    thread_hits: Vec<ineedspace::store::ThreadHit>,
}

/// One completed Files walk from the worker (regression).
struct FilesResult {
    gen: u64,
    agent_id: String,
    dir_key: String,
    rows: Vec<FileRow>,
    truncated: bool,
    skipped_links: usize,
    /// Wall time of the walk, for refresh backoff (regression):
    /// a 10 s scan must not restart 2 s after it lands.
    duration: Duration,
}

/// Refresh backoff after a slow Files scan (regression): fast
/// scans keep the 2 s cadence; a scan that took T waits
/// about T (clamped 2..30 s) before the next refresh, so a
/// slow share is not walked back-to-back forever.
fn files_refresh_backoff(duration: Duration) -> Option<Duration> {
    if duration <= Duration::from_secs(2) { None }
    else { Some((duration * 2).min(Duration::from_secs(30))) }
}

/// What the Files view should do this frame (regression).
/// Pure so the state machine is unit-tested without a GUI:
/// a matching fresh cache shows; a matching stale cache
/// shows and refreshes; a mismatched cache never shows
/// (wrong agent/area), it waits for its own scan; one
/// worker at a time, so a scan for another view is waited
/// out instead of spawning a second walk.
#[derive(PartialEq, Debug)]
enum FilesAction {
    Show,
    ShowAndScan,
    ScanAndWait,
    WaitScan,
    WaitOtherScan,
}

fn files_action(cache_matches: bool, stale: bool,
                inflight_matches: bool, inflight_any: bool,
                retry_wait: bool)
    -> FilesAction {
    if retry_wait && !inflight_any {
        // Worker died recently: show what we have (or the
        // error), do not respawn a walk every frame.
        if cache_matches { FilesAction::Show } else { FilesAction::WaitScan }
    } else if cache_matches && !stale {
        FilesAction::Show
    } else if inflight_matches {
        if cache_matches { FilesAction::Show } else { FilesAction::WaitScan }
    } else if inflight_any {
        if cache_matches { FilesAction::Show } else { FilesAction::WaitOtherScan }
    } else if cache_matches {
        FilesAction::ShowAndScan
    } else {
        FilesAction::ScanAndWait
    }
}

/// One Files-view row with everything the frame needs
/// precomputed at listing-refresh time (regression): the frame
/// used to strip_prefix + display + to_lowercase + size-format
/// for up to 5000 files on every repaint.
struct FileRow {
    path: std::path::PathBuf,
    /// Display path precomputed: selection compare and
    /// attach used to allocate it per row per frame.
    path_label: String,
    rel: String,
    rel_lower: String,
    size_label: String,
    /// Short type badge (regression): text, not emoji — the
    /// bundled font has no color-emoji glyphs, so an emoji
    /// icon renders as tofu on Windows.
    badge: &'static str,
    badge_color: egui::Color32,
    /// Relative modified label ("3h ago"), precomputed.
    date_label: String,
    modified: std::time::SystemTime,
    len: u64,
}

fn file_badge(path: &std::path::Path) -> (&'static str, egui::Color32) {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let c = egui::Color32::from_rgb;
    // Name checks before extension (audit): secrets get a red
    // KEY badge — one Attach click sends them to the model.
    if name.starts_with(".env") || name.ends_with(".pem")
        || name.ends_with(".key") || name == "id_rsa"
        || name == "id_ed25519" {
        return ("KEY", c(185, 28, 28));
    }
    match name.as_str() {
        "dockerfile" => return ("DOC", c(2, 132, 199)),
        "makefile" => return ("MAKE", c(71, 85, 105)),
        "license" | "licence" => return ("LIC", c(100, 116, 139)),
        _ => {}
    }
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "bmp" =>
            ("IMG", c(219, 39, 119)),
        "mp4" | "mov" | "webm" | "mkv" | "avi" => ("VID", c(147, 51, 234)),
        "mp3" | "wav" | "ogg" | "flac" | "m4a" => ("AUD", c(234, 88, 12)),
        "md" | "markdown" => ("MD", c(37, 99, 235)),
        "txt" | "log" => ("TXT", c(100, 116, 139)),
        "rs" => ("RS", c(194, 65, 12)),
        "py" => ("PY", c(146, 104, 4)),
        "js" | "mjs" | "cjs" => ("JS", c(133, 77, 14)),
        "ts" | "tsx" | "jsx" => ("TS", c(37, 99, 235)),
        "json" | "jsonl" => ("{}", c(13, 148, 136)),
        "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "env" =>
            ("CFG", c(71, 85, 105)),
        "html" | "htm" => ("WEB", c(220, 38, 38)),
        "css" => ("CSS", c(2, 132, 199)),
        "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" => ("SH", c(22, 163, 74)),
        "pdf" => ("PDF", c(185, 28, 28)),
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" => ("ZIP", c(146, 64, 14)),
        "exe" | "dll" | "so" | "dylib" | "bin" | "apk" => ("BIN", c(51, 65, 85)),
        "csv" | "tsv" | "xlsx" | "xls" => ("CSV", c(21, 128, 61)),
        "db" | "sqlite" | "sqlite3" | "sql" => ("DB", c(8, 145, 178)),
        _ if name.starts_with('.') => ("DOT", c(100, 116, 139)),
        _ => ("FILE", c(100, 116, 139)),
    }
}

/// Relative modified label; older than 30 days falls back to
/// a UTC calendar date (no tz database in the binary, and a
/// wrong-local-time date is worse than a plain UTC one).
fn date_label(modified: std::time::SystemTime,
              now: std::time::SystemTime) -> String {
    if modified == std::time::UNIX_EPOCH {
        return "unknown".into();
    }
    let Ok(age) = now.duration_since(modified) else {
        return "in the future".into();
    };
    let secs = age.as_secs();
    if secs < 90 { return "just now".into(); }
    if secs < 3600 { return format!("{}m ago", secs / 60); }
    if secs < 86400 { return format!("{}h ago", secs / 3600); }
    if secs < 30 * 86400 { return format!("{}d ago", secs / 86400); }
    let days = modified.duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86400) as i64).unwrap_or(0);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn file_row(dir: &std::path::Path, path: std::path::PathBuf, len: u64,
            modified: std::time::SystemTime,
            now: std::time::SystemTime) -> FileRow {
    let rel = path.strip_prefix(dir).unwrap_or(&path).display().to_string();
    let (badge, badge_color) = file_badge(&path);
    FileRow {
        rel_lower: rel.to_lowercase(),
        size_label: {
            const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
            let mut v = len as f64;
            let mut u = 0;
            while v >= 1024.0 && u < 3 { v /= 1024.0; u += 1; }
            if u == 0 { format!("{len} B") }
            else { format!("{v:.1} {}", UNITS[u]) }
        },
        badge,
        badge_color,
        date_label: date_label(modified, now),
        modified,
        len,
        path_label: path.display().to_string(),
        path,
        rel,
    }
}

/// Bounded text preview (regression): first 64 KB, NUL sniff
/// rejects binaries, lossy UTF-8, capped lines/chars so a
/// minified bundle cannot freeze the frame. None = binary
/// or unreadable; the caller says so plainly.
fn file_preview_text(path: &std::path::Path) -> Option<(String, bool)> {
    // Guarded read (regression): plain File::open followed a
    // planted symlink and blocked the UI thread on a FIFO
    // swapped in after listing. Same guard as every other
    // read path; cap unchanged.
    let mut buf = ineedspace::store::read_file_guarded(path, 65537).ok()?;
    let truncated_bytes = buf.len() > 65536;
    buf.truncate(65536);
    // UTF-16LE/BE with BOM (Windows Notepad) is text, not binary.
    let decoded: String = if buf.starts_with(&[0xFF, 0xFE])
        || buf.starts_with(&[0xFE, 0xFF]) {
        let le = buf[0] == 0xFF;
        let units: Vec<u16> = buf[2..].chunks_exact(2).map(|c| {
            if le { u16::from_le_bytes([c[0], c[1]]) }
            else { u16::from_be_bytes([c[0], c[1]]) }
        }).collect();
        String::from_utf16_lossy(&units)
    } else {
        if buf.contains(&0) { return None; }
        String::from_utf8_lossy(&buf).into_owned()
    };
    let mut out = String::new();
    let mut truncated = truncated_bytes;
    for line in decoded.lines() {
        if out.lines().count() >= 200 { truncated = true; break; }
        if out.len() + line.len() + 1 > 12000 {
            // Long first line (minified JS) truncates, never
            // reports binary (audit).
            let room = 12000usize.saturating_sub(out.len());
            let mut end = room.min(line.len());
            while end > 0 && !line.is_char_boundary(end) { end -= 1; }
            out.push_str(&line[..end]);
            out.push('\n');
            truncated = true;
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    if out.is_empty() && !buf.is_empty() { return None; }
    Some((out, truncated))
}

/// Indices matching the (already normalized) query. Cached by
/// the caller per listing generation + query, so a repaint
/// never rescans 5000 rows.
fn file_filter(rows: &[FileRow], q: &str) -> Vec<usize> {
    if q.is_empty() { return (0..rows.len()).collect(); }
    // Every word must match somewhere in the path, so
    // "evidence notes" finds evidence/notes.md (audit).
    let words: Vec<&str> = q.split_whitespace().collect();
    rows.iter().enumerate()
        .filter(|(_, r)| words.iter().all(|w| r.rel_lower.contains(w)))
        .map(|(n, _)| n).collect()
}

/// One agent's Team panel buffers (regression).
#[derive(Clone, PartialEq, Debug)]
struct TeamDraft {
    mail_to: String,
    mail_text: String,
    channel_name: String,
    channel_text: String,
    routine_text: String,
    routine_minutes: String,
    wf_name: String,
    wf_steps: String,
}

impl Default for TeamDraft {
    fn default() -> Self {
        Self {
            mail_to: String::new(),
            mail_text: String::new(),
            channel_name: "hunt".into(),
            channel_text: String::new(),
            routine_text: String::new(),
            routine_minutes: "60".into(),
            wf_name: String::new(),
            wf_steps: String::new(),
        }
    }
}

#[derive(Default)]
struct Draft {
    input: String,
    attachments: Vec<String>,
    attachment_sources: Vec<String>,
    thumbs: Vec<(String, egui::TextureHandle)>,
}

/// Env status without ever showing a value: set (green) or
/// missing (red, with where it must be set: this process only
/// sees env from launch time).
fn env_status_label(ui: &mut egui::Ui, needs_env: &str) {
    for var in team::needs_env_list(needs_env).unwrap_or_default() {
        if std::env::var(&var).map(|v| !v.is_empty()).unwrap_or(false) {
            ui.colored_label(egui::Color32::from_rgb(22, 163, 74),
                format!("{var} set"));
        } else {
            ui.add(egui::Label::new(egui::RichText::new(format!(
                "{var} missing: set env, restart app")).color(RED)).wrap());
        }
    }
}

fn load_ui_prefs(root: &std::path::Path) -> (f32, bool) {
    let Ok(text) = std::fs::read_to_string(root.join("ui.json")) else { return (1.0, true) };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return (1.0, true) };
    let zoom = v.get("zoom").and_then(|z| z.as_f64()).unwrap_or(1.0) as f32;
    (zoom.clamp(0.5, 1.5), v.get("show_side").and_then(|b| b.as_bool()).unwrap_or(true))
}
fn save_ui_prefs(root: &std::path::Path, zoom: f32, show_side: bool) {
    let _ = ineedspace::store::write_atomic(&root.join("ui.json"),
        serde_json::json!({"zoom": zoom, "show_side": show_side}).to_string().as_bytes());
}

impl App {
    pub fn new(store: Store) -> Self {
        let (agents, roster_err) = match store.agents_checked() {
            Ok(a) => (a, String::new()),
            Err(e) => (Vec::new(), format!("Agent list is damaged, not empty: {e}")),
        };
        let show_wizard = agents.is_empty() && roster_err.is_empty();
        let wiz_avatar = (0..7u8)
            .find(|i| !agents.iter().any(|a| a.avatar == *i))
            .unwrap_or((agents.len() % 7) as u8);
        let (browser_tx, browser_rx) = channel();
        let (bg_event_tx, bg_event_rx) = channel();
        let roster_stamp = file_stamp(&store.root.join("agents.json"));
        let (saved_zoom, saved_side) = load_ui_prefs(&store.root);
        let mut app = Self {
            store,
            agents,
            selected: 0,
            input: String::new(),
            controls: std::collections::HashMap::new(),
            rxs: std::collections::HashMap::new(),
            live_texts: std::collections::HashMap::new(),
            panes: std::collections::HashMap::new(),
            zoom: saved_zoom,
            show_settings: std::env::var("INEEDSPACE_CATALOG_DEMO").is_ok()
                || std::env::var("INEEDSPACE_SETTINGS_DEMO").is_ok(),
            show_wizard,
            wiz_name: String::new(),
            wiz_avatar,
            wiz_harness: "embedded".into(),
            wiz_workspace: String::new(),
            confirm_delete: false,
            delete_purge: false,
            close_ask: false,
            attachments: Vec::new(),
            attachment_sources: Vec::new(),
            thumbs: Vec::new(),
            notice: if !roster_err.is_empty() { roster_err }
                else if std::env::var("INEEDSPACE_NOTICE_DEMO").is_ok() {
                "Popup tab opened, now showing it: Sign in".into()
            } else { String::new() },
            install_rx: None,
            voice_rx: None,
            voice_stash: std::collections::HashMap::new(),
            show_team: std::env::var("INEEDSPACE_TEAM_PANEL").is_ok(),
            team_agent_id: None,
            team_tab: std::env::var("INEEDSPACE_TEAM_TAB").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
            mail_to: String::new(),
            custom_label: String::new(),
            custom_cmd: String::new(),
            catalog_search: std::env::var("INEEDSPACE_CATALOG_DEMO").unwrap_or_default(),
            settings_tab: if std::env::var("INEEDSPACE_CATALOG_DEMO").is_ok() { 2 } else { 0 },
            bg_rx: None,
            picker_rx: None,
            remote_pending: Vec::new(),
            remote_check: std::time::Instant::now(),
            remote_rx: None,
            browser_tx,
            browser_rx,
            settings_name_draft: None,
            settings_agent_id: None,
            notice_seen: String::new(),
            notice_since: std::time::Instant::now(),
            history_cache: std::collections::HashMap::new(),
            todo_cache: std::collections::HashMap::new(),
            roster_stamp,
            roster_checked: std::time::Instant::now(),
            roster_parsed: std::time::Instant::now(),
            external_running: std::collections::HashMap::new(),
            external_stopping: std::collections::HashSet::new(),
            files_cache: Default::default(),
            files_gen: 0,
            files_error: None,
            files_retry_after: None,
            files_rx: None,
            files_inflight: None,
            files_cancel: None,
            files_active_walks: Default::default(),
            files_scan_gen: 0,
            files_filter_cache: None,
            file_selected: std::env::var("INEEDSPACE_FILE_PREVIEW")
                .ok().map(|p| (String::new(), String::new(), p)),
            file_preview_cache: None,
            preview_img_rx: None,
            preview_img_inflight: None,
            preview_text_rx: None,
            preview_text_inflight: None,
            preview_active_workers: Default::default(),
            browser_expand_demo:
                std::env::var("INEEDSPACE_BROWSER_EXPAND").is_ok(),
            drafts: std::collections::HashMap::new(),
            threads_cache: None,
            hist_thumbs: std::collections::HashMap::new(),
            close_confirmed: false,
            bg_registry: Default::default(),
            bg_event_tx,
            bg_event_rx,
            bg_seen: Default::default(),
            history_limits: Default::default(),
            search_gen: 0,
            search_rx: None,
            search_inflight: None,
            search_done_query: String::new(),
            search_done_thread_agent: String::new(),
            search_roster: Default::default(),
            search_stamps: Default::default(),
            search_recheck: std::time::Instant::now(),
            plugins_cache: None,
            team_events_cache: None,
            harness_cache: None,
            skills_cache: None,
            workspace_dir_cache: None,
            find_state: None,
            thread_hits_cache: None,
            search_debounce: (String::new(),
                std::time::Instant::now() - std::time::Duration::from_secs(1)),
            files_ws: Default::default(),
            files_limits: Default::default(),
            _instance_lock: None,
            focus_stamp: (0, None),
            last_takeover_poll: None,
            last_focus_poll: None,
            avatar_tried: [false; 7],
            mail_text: String::new(),
            channel_name: "hunt".into(),
            channel_text: String::new(),
            routine_text: String::new(),
            routine_minutes: "60".into(),
            team_drafts: Default::default(),
            team_draft_agent_id: None,
            last_routine_check: std::time::Instant::now(),
            pending_attach: std::env::var("INEEDSPACE_ATTACH")
                .map(|p| vec![(None, p, None)])
                .unwrap_or_default(),
            takeover_demo: std::env::var("INEEDSPACE_TAKEOVER_DEMO").is_ok(),
            avatar_tex: vec![None, None, None, None, None, None, None],
            show_side: saved_side,
            wiz_step: 0,
            search: std::env::var("INEEDSPACE_SEARCH_DEMO").unwrap_or_default(),
            top_tab: std::env::var("INEEDSPACE_TOP_TAB").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(2),
            pinned_only: false,
            wf_name: String::new(),
            wf_steps: String::new(),
        };
        app.ensure_controls();
        if std::env::var("INEEDSPACE_RUNNING_DEMO").is_ok() {
            if let Some(a) = app.current().cloned() {
                app.live_texts.insert(a.id.clone(),
                    "Recon jalan: scope kebaca, surface lagi dipetakan...".into());
                app.control_for(&a.id).seed_demo_running(&a.id);
            }
        }
        if std::env::var("INEEDSPACE_BG_DEMO").is_ok() {
            if let Some(a) = app.current().cloned() {
                let control = bg_register(&app.bg_registry, &a.id);
                control.seed_demo_running(&a.id);
                app.bg_seen.insert(a.id.clone());
                app.live_texts.insert(a.id.clone(),
                    "Background recon jalan: surface lagi dipetakan...".into());
            }
        }
        if std::env::var("INEEDSPACE_PERMISSION_DEMO").is_ok() {
            // Front: an edit with a visible diff. Behind it: a
            // second agent queued, so the modal queue line and
            // roster waiting state are screenshot-provable.
            let opts = || vec![
                PermissionOption { option_id: "allow_once".into(), name: "Allow once".into(), kind: "allow_once".into() },
                PermissionOption { option_id: "reject_once".into(), name: "Reject".into(), kind: "reject_once".into() },
            ];
            if let Some(a) = app.current().cloned() {
                app.control_for(&a.id).seed_demo_running(&a.id);
                app.control_for(&a.id).seed_demo_permission(PermissionRequest {
                    title: "Edit src/main.rs".into(),
                    detail: "edit".into(),
                    diff: "--- src/main.rs\n+++ src/main.rs\n fn main() {\n-    let port = 8080;\n+    let port = 9090;\n     serve(port);\n".into(),
                    options: opts(),
                });
                let second = app.agents.iter().find(|x| x.id != a.id).cloned()
                    .unwrap_or_else(|| a.clone());
                app.control_for(&second.id).seed_demo_running(&second.id);
                app.control_for(&second.id).seed_demo_permission(PermissionRequest {
                    title: "Run shell command".into(),
                    detail: "execute\n{\n  \"command\": \"ls -la\"\n}".into(),
                    diff: String::new(),
                    options: opts(),
                });
            }
        }
        // Optional: open the browser pane straight away (demo/testing),
        // on the same worker path as the Open button.
        if let Ok(url) = std::env::var("INEEDSPACE_BROWSER_URL") {
            if let Some(a) = app.current().cloned() {
                app.panes.entry(a.id.clone()).or_default().url = url.clone();
                app.open_browser(&a, &url);
            }
        }
        app
    }

    fn bg_control(&self, agent_id: &str) -> Option<std::sync::Arc<TurnControl>> {
        self.bg_registry.lock().ok()
            .and_then(|m| m.get(agent_id).cloned())
    }
    fn bg_running(&self, agent_id: &str) -> bool {
        self.bg_control(agent_id)
            .map(|c| c.state() == TurnState::Running
                && c.active_agent().as_deref() == Some(agent_id))
            .unwrap_or(false)
    }

    /// Honest status: only the agent with a live turn can be
    /// ready/running/waiting; every other agent is idle. The global
    /// permission prompt belongs to that live agent alone.
    fn agent_status(&self, agent: &Agent) -> (&'static str, egui::Color32) {
        // Background turns (routine/workflow) own the control via
        // active_agent even though no chat channel is open for them:
        // their roster row must read running/waiting, not idle.
        let control = self.control_for(&agent.id);
        let bg = self.bg_running(&agent.id);
        let is_live = self.rxs.contains_key(&agent.id) || bg
            || control.active_agent().as_deref() == Some(agent.id.as_str());
        status_label(
            is_live,
            control.is_paused_for(&agent.id).is_some(),
            is_live && control.pending_permission().is_some(),
            bg || control.state() == TurnState::Running,
            is_live,
            !is_live && self.external_running.get(&agent.id).copied().unwrap_or(false),
        )
    }

    fn next_unused_avatar(&self) -> u8 {
        (0..7u8)
            .find(|i| !self.agents.iter().any(|a| a.avatar == *i))
            .unwrap_or((self.agents.len() % 7) as u8)
    }

    fn avatar_image(&self, ui: &mut egui::Ui, index: u8, size: f32) {
        match &self.avatar_tex[(index.min(6)) as usize] {
            Some(tex) => {
                ui.add(egui::Image::new((tex.id(), egui::vec2(size, size)))
                    .corner_radius(8.0));
            }
            None => { ui.label("[avatar]"); }
        }
    }

    fn current(&self) -> Option<&Agent> {
        self.agents.get(self.selected)
    }

    /// Create a control for every roster agent that lacks one.
    /// Permission requests wait for the person in a modal here.
    fn ensure_controls(&mut self) {
        for a in &self.agents {
            self.controls.entry(a.id.clone()).or_insert_with(|| {
                let c = std::sync::Arc::new(TurnControl::new());
                c.set_permission_surface(PermissionSurface::Ui);
                c
            });
        }
    }
    fn refresh_agents(&mut self) {
        self.agents = self.store.agents();
        self.roster_stamp = file_stamp(&self.store.root.join("agents.json"));
        self.roster_parsed = std::time::Instant::now();
        self.ensure_controls();
    }
    /// This agent's own turn control. Falls back to a fresh
    /// detached control only for an id not on the roster
    /// (deleted mid-frame), never shared between agents.
    fn control_for(&self, agent_id: &str) -> std::sync::Arc<TurnControl> {
        self.controls.get(agent_id).cloned().unwrap_or_else(|| {
            let c = std::sync::Arc::new(TurnControl::new());
            c.set_permission_surface(PermissionSurface::Ui);
            c
        })
    }
    fn any_running(&self) -> bool {
        self.controls.values().any(|c| c.state() == TurnState::Running)
            || !self.rxs.is_empty()
            || self.bg_registry.lock().map(|m|
                m.values().any(|c| c.state() == TurnState::Running))
                .unwrap_or(false)
    }
    /// First agent waiting on a permission decision, if any.
    fn pending_permission_agent(&self)
        -> Option<(String, u64, PermissionRequest)> {
        self.permission_queue().into_iter().next()
    }
    /// Every waiting permission across agents, roster order then
    /// queue order (regression): modal shows the line behind the
    /// front request instead of hiding it.
    fn permission_queue(&self) -> Vec<(String, u64, PermissionRequest)> {
        let mut all: Vec<(u64, String, u64, PermissionRequest)> =
            self.agents.iter().flat_map(|a| {
                self.controls.get(&a.id)
                    .map(|c| c.pending_permissions_seq())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(seq, id, req)| (seq, a.id.clone(), id, req))
                    .collect::<Vec<_>>()
            }).collect();
        all.sort_by_key(|(seq, _, _, _)| *seq);
        all.into_iter().map(|(_, owner, id, req)| (owner, id, req)).collect()
    }

    /// Every agent switch goes through here: draft, attachments,
    /// new-task and delete-confirm belong to one agent and must
    /// never leak into another (delete+purge armed for A must not
    /// appear armed for B).
    fn select_agent(&mut self, i: usize) {
        if self.selected == i { return; }
        // Keyboard capture belongs to the pane you were driving;
        // switching agents (incl. takeover auto-switch) never
        // silently retargets your typing to another tab.
        for pane in self.panes.values_mut() {
            pane.kbd_focus = false;
        }
        // Stash the outgoing agent's draft; restore the incoming
        // agent's. Delete-confirm still never carries over.
        if let Some(prev) = self.agents.get(self.selected).cloned() {
            self.drafts.insert(prev.id, Draft {
                input: std::mem::take(&mut self.input),
                attachments: std::mem::take(&mut self.attachments),
                attachment_sources: std::mem::take(
                    &mut self.attachment_sources),
                thumbs: std::mem::take(&mut self.thumbs),
            });
        }
        self.selected = i;
        if let Some(agent) = self.current().cloned() {
            if let Some(d) = self.drafts.remove(&agent.id) {
                self.input = d.input;
                self.attachments = d.attachments;
                self.attachment_sources = d.attachment_sources;
                self.thumbs = d.thumbs;
            }
        }
        self.confirm_delete = false;
        self.delete_purge = false;
        if self.show_settings
            && self.settings_agent_id.as_deref()
                != self.current().map(|a| a.id.as_str()) {
            self.show_settings = false;
            self.settings_agent_id = None;
            self.settings_name_draft = None;
        }
        // A voice transcript recorded for this agent while another
        // was selected lands here, never in the other composer.
        if let Some(agent) = self.current().cloned() {
            if let Some(text) = self.voice_stash.remove(&agent.id) {
                append_voice(&mut self.input, &text);
                self.notice = "Voice added to the message box.".into();
            }
        }
    }

    /// Every Settings open goes through here: start on the Agent
    /// tab (never reopen on Danger from last time), delete disarmed,
    /// name draft fresh for the selected agent.
    fn open_settings(&mut self) {
        self.settings_tab = 0;
        self.catalog_search.clear();
        self.confirm_delete = false;
        self.delete_purge = false;
        self.settings_name_draft = None;
        self.settings_agent_id = self.current().map(|a| a.id.clone());
        self.show_settings = true;
    }

    fn team_draft_snapshot(&self) -> TeamDraft {
        TeamDraft {
            mail_to: self.mail_to.clone(),
            mail_text: self.mail_text.clone(),
            channel_name: self.channel_name.clone(),
            channel_text: self.channel_text.clone(),
            routine_text: self.routine_text.clone(),
            routine_minutes: self.routine_minutes.clone(),
            wf_name: self.wf_name.clone(),
            wf_steps: self.wf_steps.clone(),
        }
    }

    fn team_draft_restore(&mut self, d: TeamDraft) {
        self.mail_to = d.mail_to;
        self.mail_text = d.mail_text;
        self.channel_name = d.channel_name;
        self.channel_text = d.channel_text;
        self.routine_text = d.routine_text;
        self.routine_minutes = d.routine_minutes;
        self.wf_name = d.wf_name;
        self.wf_steps = d.wf_steps;
    }

    /// Buffers belong to one agent at a time; switching the
    /// panel to another agent stashes the old buffers and
    /// restores that agent's own (regression).
    fn team_draft_switch(&mut self, agent_id: Option<String>) {
        if self.team_draft_agent_id == agent_id {
            return;
        }
        if let Some(old) = self.team_draft_agent_id.take() {
            let snap = self.team_draft_snapshot();
            self.team_drafts.insert(old, snap);
        }
        let draft = agent_id.as_ref()
            .and_then(|id| self.team_drafts.remove(id))
            .unwrap_or_default();
        self.team_draft_restore(draft);
        self.team_draft_agent_id = agent_id;
    }

    fn team_draft_purge(&mut self, agent_id: &str) {
        self.team_drafts.remove(agent_id);
        if self.team_draft_agent_id.as_deref() == Some(agent_id) {
            self.team_draft_agent_id = None;
            self.team_draft_restore(TeamDraft::default());
        }
    }

    fn open_team(&mut self) {
        self.team_agent_id = self.current().map(|a| a.id.clone());
        self.team_draft_switch(self.team_agent_id.clone());
        self.show_team = true;
    }

    fn open_wizard(&mut self) {
        self.wiz_step = 0;
        self.wiz_name.clear();
        self.wiz_workspace.clear();
        self.wiz_harness = "embedded".into();
        self.wiz_avatar = self.next_unused_avatar();
        self.show_wizard = true;
    }

    /// Any modal owns the screen (regression): drag-drop attach
    /// must not land in the composer behind a dialog the owner
    /// is reading, and shortcuts already key off the same set.
    fn modal_open(&self) -> bool {
        self.show_wizard || self.show_settings || self.show_team
            || self.close_ask
            || self.panes.values().any(|p| p.expanded)
            || self.pending_permission_agent().is_some()
            || !self.remote_pending.is_empty()
    }

    /// Display name for an event sender/recipient: agent ids
    /// resolve to roster names, reserved senders stay literal.
    /// The inbox used to show raw ids like hunter-1798...-0.
    fn sender_label(&self, id: &str) -> String {
        self.agents.iter().find(|a| a.id == id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    /// One cached parse of the team event log (regression).
    fn team_events(&mut self) -> std::rc::Rc<Vec<mailbox::Event>> {
        if let Some((_, checked, _, evs)) = &self.team_events_cache {
            if !should_recheck(checked.elapsed(),
                Duration::from_millis(250)) {
                return evs.clone();
            }
        }
        let stamp = file_stamp(&mailbox::events_log_path(&self.store));
        if let Some((old, checked, parsed, evs)) =
            &mut self.team_events_cache {
            *checked = std::time::Instant::now();
            if *old == stamp
                && !should_recheck(parsed.elapsed(), CACHE_MAX_AGE) {
                return evs.clone();
            }
        }
        let evs = std::rc::Rc::new(mailbox::events(&self.store));
        let now = std::time::Instant::now();
        self.team_events_cache = Some((stamp, now, now, evs.clone()));
        evs
    }

    fn refresh_harness_cache(&mut self) {
        let fresh = self.harness_cache.as_ref()
            .map(|(at, _, _, _)| !should_recheck(at.elapsed(),
                Duration::from_secs(2)))
            .unwrap_or(false);
        if !fresh {
            // Damage is shown, not an empty list (regression):
            // custom_harnesses() swallowed the error, so a
            // broken file looked like "no custom harnesses".
            let (custom, custom_err) =
                match harness::custom_harnesses_checked(&self.store.root) {
                    Ok(list) => (list.into_iter().map(|ch| {
                        let found = harness::resolve(&ch.command).is_some();
                        (ch, found)
                    }).collect(), None),
                    Err(e) => (Vec::new(), Some(e)),
                };
            self.harness_cache = Some((std::time::Instant::now(),
                harness::statuses(), custom, custom_err));
        }
    }

    fn harness_statuses_cached(&mut self) -> Vec<harness::HarnessStatus> {
        self.refresh_harness_cache();
        self.harness_cache.as_ref()
            .map(|(_, st, _, _)| st.clone()).unwrap_or_default()
    }

    fn custom_harnesses_cached(&mut self)
        -> Vec<(harness::CustomHarness, bool)> {
        self.refresh_harness_cache();
        self.harness_cache.as_ref()
            .map(|(_, _, ch, _)| ch.clone()).unwrap_or_default()
    }

    fn custom_harness_error_cached(&mut self) -> Option<String> {
        self.refresh_harness_cache();
        self.harness_cache.as_ref()
            .and_then(|(_, _, _, e)| e.clone())
    }

    fn skills_cached(&mut self, agent_id: &str,
        agent_dir: &std::path::Path)
        -> Vec<(String, skills::SkillScope)> {
        let fresh = self.skills_cache.as_ref()
            .map(|(id, at, _)| id == agent_id
                && !should_recheck(at.elapsed(), Duration::from_secs(2)))
            .unwrap_or(false);
        if !fresh {
            // Display own skills first; injection order
            // (bundled gate first) is list_skills' own order.
            let mut shown = skills::list_skills(
                &self.store.root, Some(agent_dir));
            shown.sort_by_key(|(_, scope)| match scope {
                skills::SkillScope::Agent => 0,
                skills::SkillScope::Global => 1,
            });
            self.skills_cache = Some((agent_id.to_string(),
                std::time::Instant::now(), shown));
        }
        self.skills_cache.as_ref()
            .map(|(_, _, v)| v.clone()).unwrap_or_default()
    }

    fn workspace_is_dir_cached(&mut self, agent_id: &str,
        path: &str) -> bool {
        let fresh = self.workspace_dir_cache.as_ref()
            .map(|(id, p, at, _)| id == agent_id && p == path
                && !should_recheck(at.elapsed(), Duration::from_secs(2)))
            .unwrap_or(false);
        if !fresh {
            self.workspace_dir_cache = Some((agent_id.to_string(),
                path.to_string(), std::time::Instant::now(),
                std::path::Path::new(path).is_dir()));
        }
        self.workspace_dir_cache.as_ref()
            .map(|(_, _, _, d)| *d).unwrap_or(false)
    }

    /// Cached history_tail (regression): stat at most every 250 ms
    /// per agent, re-parse only when chat.jsonl changed, Rc out
    /// so roster preview/search/chat never clone the messages.
    fn cached_history(&mut self, agent_id: &str)
        -> std::rc::Rc<Vec<ineedspace::store::Message>> {
        let limit = self.history_limits.get(agent_id).copied().unwrap_or(200);
        if let Some((_, checked, _, cached_limit, msgs)) = self.history_cache.get(agent_id) {
            if *cached_limit >= limit
                && !should_recheck(checked.elapsed(), Duration::from_millis(250)) {
                return msgs.clone();
            }
        }
        let stamp = file_stamp(&self.store.chat_path(agent_id));
        if let Some((old, checked, parsed, cached_limit, msgs)) = self.history_cache.get_mut(agent_id) {
            *checked = std::time::Instant::now();
            if *old == stamp && *cached_limit >= limit
                && !should_recheck(parsed.elapsed(), CACHE_MAX_AGE) {
                return msgs.clone();
            }
        }
        let msgs = std::rc::Rc::new(self.store.history_tail(agent_id, limit));
        let now = std::time::Instant::now();
        self.history_cache.insert(agent_id.to_string(),
            (stamp, now, now, limit, msgs.clone()));
        msgs
    }

    /// Cached todos (regression): stat at most every 500 ms,
    /// re-read only when todo.json changed. A damaged file stays
    /// an error string, never an empty plan.
    fn cached_todos(&mut self, agent_id: &str)
        -> std::rc::Rc<Result<Vec<ineedspace::store::TodoItem>, String>> {
        if let Some((_, checked, _, todos)) = self.todo_cache.get(agent_id) {
            if !should_recheck(checked.elapsed(), Duration::from_millis(500)) {
                return todos.clone();
            }
        }
        let stamp = file_stamp(&self.store.agent_dir(agent_id).join("todo.json"));
        if let Some((old, checked, parsed, todos)) = self.todo_cache.get_mut(agent_id) {
            *checked = std::time::Instant::now();
            if *old == stamp
                && !should_recheck(parsed.elapsed(), CACHE_MAX_AGE) {
                return todos.clone();
            }
        }
        let todos = std::rc::Rc::new(
            self.store.todos_checked(agent_id).map_err(|e| e.to_string()));
        let now = std::time::Instant::now();
        self.todo_cache.insert(agent_id.to_string(),
            (stamp, now, now, todos.clone()));
        todos
    }

    fn cached_preview(&mut self, agent_id: &str) -> String {
        // Live streaming text wins over stale history preview.
        if let Some(live) = self.live_texts.get(agent_id) {
            if !live.trim().is_empty() {
                return preview_text(live);
            }
            if self.rxs.contains_key(agent_id) || self.bg_running(agent_id) {
                return "Thinking...".into();
            }
        }
        self.cached_history(agent_id)
            .iter().rev()
            .find(|m| m.kind == "text")
            .map(|m| preview_text(&m.text))
            .unwrap_or_else(|| "No messages yet".into())
    }

    fn cached_contains(&mut self, agent_id: &str, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        // Completed worker scan first: it covers current +
        // archived, a superset of the loaded page, so the UI
        // thread does no matching at all once it lands.
        if self.search_done_query == query_lower {
            return self.search_roster.get(agent_id).copied().unwrap_or(false);
        }
        // While scanning: loaded page only, in-memory, same
        // match definition as the store scan (regression).
        if self.cached_history(agent_id).iter()
            .any(|m| m.kind == "text"
                && ineedspace::store::search_match(&m.text, query_lower)) {
            return true;
        }
        // Scan for this query still running on the worker:
        // keep the row (the Chats list says Searching...) rather
        // than hiding every agent until it lands.
        true
    }

    /// Drop completed/inflight search results (thread opened or
    /// archived under the same query).
    fn invalidate_search(&mut self) {
        self.search_gen += 1;
        self.search_rx = None;
        self.search_inflight = None;
        self.search_done_query.clear();
        self.search_done_thread_agent.clear();
        self.search_roster.clear();
        self.search_stamps.clear();
        self.thread_hits_cache = None;
        self.search_recheck = std::time::Instant::now()
            - Duration::from_secs(10);
    }

    /// Roster + thread content search off the UI thread
    /// (regression). Debounced 250 ms; one scan at a time; a
    /// generation counter drops stale results; every 5 s the
    /// worker rechecks file stamps and rescans only on change.
    fn poll_search(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.search_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.search_rx = None;
                    if self.search_inflight.as_ref()
                        .map(|(gen, _)| *gen) == Some(res.gen) {
                        self.search_inflight = None;
                        if !res.unchanged {
                            self.search_roster = res.roster;
                            self.search_stamps = res.stamps.clone();
                            let stamp = res.stamps.get(&res.thread_agent)
                                .copied().unwrap_or((0, 0));
                            self.thread_hits_cache = Some((
                                res.thread_agent.clone(), res.query.clone(),
                                stamp, res.thread_hits));
                        }
                        self.search_done_query = res.query;
                        self.search_done_thread_agent = res.thread_agent;
                        self.search_recheck = std::time::Instant::now();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.search_rx = None;
                    self.search_inflight = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
        }
        let q = self.search.split_whitespace()
            .collect::<Vec<_>>().join(" ").to_lowercase();
        if q.is_empty() {
            if !self.search_done_query.is_empty()
                || self.search_inflight.is_some() {
                self.invalidate_search();
            }
            return;
        }
        if self.search_debounce.0 != q {
            self.search_debounce = (q.clone(), std::time::Instant::now());
        }
        if self.search_debounce.1.elapsed() < Duration::from_millis(250) {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        if self.search_inflight.is_some() {
            return;
        }
        let thread_agent = self.current()
            .map(|a| a.id.clone()).unwrap_or_default();
        let fresh = self.search_done_query == q
            && self.search_done_thread_agent == thread_agent
            && self.search_recheck.elapsed() < Duration::from_secs(5);
        if fresh {
            return;
        }
        self.search_gen += 1;
        let gen = self.search_gen;
        let (tx, rx) = channel();
        self.search_rx = Some(rx);
        self.search_inflight = Some((gen, q.clone()));
        let store = self.store.clone();
        let agent_ids: Vec<String> =
            self.agents.iter().map(|a| a.id.clone()).collect();
        let prev_query = self.search_done_query.clone();
        let prev_thread_agent = self.search_done_thread_agent.clone();
        let prev_stamps = self.search_stamps.clone();
        std::thread::spawn(move || {
            let stamps: std::collections::HashMap<String, (u64, u128)> =
                agent_ids.iter()
                    .map(|id| (id.clone(), store.search_stamp(id)))
                    .collect();
            if prev_query == q && prev_thread_agent == thread_agent
                && prev_stamps == stamps {
                let _ = tx.send(SearchResult {
                    gen, query: q, thread_agent, unchanged: true,
                    roster: Default::default(), stamps,
                    thread_hits: Vec::new(),
                });
                return;
            }
            let mut roster = std::collections::HashMap::new();
            let mut thread_hits = Vec::new();
            for id in &agent_ids {
                let hits = store.search_threads(id, &q);
                roster.insert(id.clone(), !hits.is_empty());
                if *id == thread_agent {
                    thread_hits = hits;
                }
            }
            let _ = tx.send(SearchResult {
                gen, query: q, thread_agent, unchanged: false,
                roster, stamps, thread_hits,
            });
        });
    }

    /// Attach via the native OS file dialog, on a worker thread so
    /// the GUI never blocks. Drag and drop keeps working too.
    fn pick_click(&mut self, images: bool) {
        if self.picker_rx.is_some() {
            self.notice = "File dialog already open.".into();
            return;
        }
        let Some(agent) = self.current().cloned() else {
            self.notice = "Create an agent first, then attach files to it.".into();
            return;
        };
        let (tx, rx) = channel();
        self.picker_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send((agent.id, agent.name, extras::pick_file(images)));
        });
    }

    /// Open (or navigate) an agent's browser pane. Launch +
    /// connect runs on a worker thread: it can block ~20 s on a
    /// cold Chromium, and the GUI thread must stay responsive
    /// (permission modal, steer, repaint) the whole time. The
    /// result carries the agent id, so a session that lands
    /// after a switch/delete is filed under its own agent or
    /// dropped (killing its Chromium), never shown as another's.
    fn open_browser(&mut self, agent: &Agent, url: &str) {
        if self.panes.get_mut(&agent.id).map(|p| p.state.handoff_active()).unwrap_or(false) {
            self.notice = "You hold this tab. Click Done first, then Open can navigate.".into();
            return;
        }
        if let Err(e) = ineedspace::browser::validate_navigate_url(url) {
            self.notice = e;
            return;
        }
        let pane = self.panes.entry(agent.id.clone()).or_default();
        pane.url = url.to_string();
        pane.current_url = url.to_string();
        pane.url_dirty = false;
        pane.state.url = url.to_string();
        if let Some(cdp) = &mut pane.cdp {
            if let Err(e) = cdp.navigate(url) {
                self.notice = e;
            }
            return;
        }
        if pane.connecting {
            self.notice = format!("{}'s browser is already starting...", agent.name);
            return;
        }
        pane.connecting = true;
        self.notice = format!("Starting {}'s browser...", agent.name);
        let profile = profile_dir(&self.store.agent_dir(&agent.id));
        let (id, name, url) = (agent.id.clone(), agent.name.clone(), url.to_string());
        let tx = self.browser_tx.clone();
        std::thread::spawn(move || {
            let result = CdpBrowser::connect(&profile, &url);
            let _ = tx.send((id, name, result));
        });
    }

    /// Expand/shrink the browser pane (regression). Expanded is a
    /// full-window overlay and the page viewport really becomes
    /// 1280x800; shrink returns to the 480x720 panel slice. With
    /// no page open yet the flag sticks and poll() applies the
    /// size when the connect lands.
    fn set_browser_expanded(&mut self, agent_id: &str, expanded: bool) {
        let pane = self.panes.entry(agent_id.to_string()).or_default();
        pane.expanded = expanded;
        if expanded && pane.state.handoff_active() {
            pane.kbd_focus = true;
        }
        let (w, h) = if expanded { EXPANDED_VIEWPORT } else { PANE_VIEWPORT };
        if let Some(cdp) = &mut pane.cdp {
            if let Err(e) = cdp.set_viewport(w, h) {
                self.notice = e;
            }
        }
    }

    /// Full keyboard forwarding while a takeover is held and the
    /// pane has keyboard focus (regression). Runs before the app's
    /// own shortcuts (Ctrl+K search, Ctrl +/- zoom) and drains
    /// Key/Text/clipboard events out of egui's input, so Tab
    /// cannot walk focus to a button and arrows cannot scroll
    /// the chat while the person is driving the page. A click
    /// outside the frame releases the keyboard; modals keep it.
    fn forward_keyboard(&mut self, ctx: &egui::Context) {
        if self.show_wizard || self.show_settings || self.show_team
            || self.close_ask || self.pending_permission_agent().is_some()
            || !self.remote_pending.is_empty() {
            return;
        }
        let Some(agent_id) = self.current().map(|a| a.id.clone()) else {
            return;
        };
        let Some(pane) = self.panes.get_mut(&agent_id) else { return };
        if !pane.kbd_focus {
            return;
        }
        if !pane.state.handoff_active() || pane.cdp.is_none() {
            pane.kbd_focus = false;
            return;
        }
        // Click outside the page frame: keyboard back to the app
        // (composer, Done, Shrink all stay clickable/typable).
        let frame_rect = pane.frame_rect;
        let clicked_outside = ctx.input(|i| i.events.iter().any(|e| {
            matches!(e, egui::Event::PointerButton { pos, pressed: true, .. }
                if frame_rect.map(|r| !r.contains(*pos)).unwrap_or(false))
        }));
        if clicked_outside {
            pane.kbd_focus = false;
            return;
        }
        // No text field may keep egui focus under the capture.
        if let Some(focused) = ctx.memory(|m| m.focused()) {
            ctx.memory_mut(|m| m.surrender_focus(focused));
        }
        let events: Vec<egui::Event> = ctx.input_mut(|i| {
            let mut taken = Vec::new();
            i.events.retain(|e| {
                if matches!(e, egui::Event::Key { .. }
                    | egui::Event::Text(_)
                    | egui::Event::Copy | egui::Event::Cut
                    | egui::Event::Paste(_)) {
                    taken.push(e.clone());
                    false
                } else {
                    true
                }
            });
            taken
        });
        if events.is_empty() {
            return;
        }
        let Some(pane) = self.panes.get_mut(&agent_id) else { return };
        let Some(cdp) = &mut pane.cdp else { return };
        for event in events {
            let result = match event {
                egui::Event::Text(text) => {
                    if text.is_empty() { Ok(()) } else { cdp.type_text(&text) }
                }
                egui::Event::Paste(text) => cdp.type_text(&text),
                egui::Event::Copy => cdp.dispatch_key(&BrowserKey {
                    key: "c".into(), code: "KeyC".into(),
                    modifiers: if cfg!(target_os = "macos") { 4 } else { 2 },
                    text: None, vk: Some(67),
                }),
                egui::Event::Cut => cdp.dispatch_key(&BrowserKey {
                    key: "x".into(), code: "KeyX".into(),
                    modifiers: if cfg!(target_os = "macos") { 4 } else { 2 },
                    text: None, vk: Some(88),
                }),
                egui::Event::Key { key, pressed: true, modifiers, .. } => {
                    match cdp_key_for(key, modifiers) {
                        Some(k) => cdp.dispatch_key(&k),
                        None => Ok(()),
                    }
                }
                _ => Ok(()),
            };
            if let Err(e) = result {
                self.notice = e;
                break;
            }
        }
    }

    /// Browser pane body, shared by the right-panel slice and
    /// the expanded full-window overlay (regression).
    fn browser_pane_ui(&mut self, ui: &mut egui::Ui, a: &Agent) {
        // Header: title, Expand/Shrink, keyboard state (regression).
        let (expanded, held, kbd, has_page) = {
            let pane = self.panes.entry(a.id.clone()).or_default();
            (pane.expanded, pane.state.handoff_active(), pane.kbd_focus,
             pane.cdp.is_some() || pane.texture.is_some() || pane.connecting)
        };
        let mut toggle_expand = false;
        let mut release_keys = false;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("\u{25ce}").size(18.0).color(BLUE)); ui.strong(egui::RichText::new("Browser").size(18.0));
            ui.colored_label(MUTED, format!("{}'s tab", a.name));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Expand before a page exists opened an
                // empty overlay (regression audit); gate it
                // like Take over.
                if ui.add_enabled(expanded || has_page,
                        egui::Button::new(if expanded { "Shrink" } else { "Expand" }))
                    .on_hover_text(if expanded {
                        "Back to the side panel (480x720 page)"
                    } else if has_page {
                        "Full-window browser (1280x800 page)"
                    } else {
                        "Open a page first"
                    }).clicked() {
                    toggle_expand = true;
                }
                if held && kbd && ui.button("Release keys").clicked() {
                    release_keys = true;
                }
            });
        });
        if held {
            ui.colored_label(MUTED, if kbd {
                "Keyboard goes to the page: arrows, Tab, Esc, Ctrl combos. Click outside the page to release."
            } else {
                "Click the page to type with your keyboard."
            });
        }
        if release_keys {
            if let Some(pane) = self.panes.get_mut(&a.id) {
                pane.kbd_focus = false;
            }
        }
        if toggle_expand {
            self.set_browser_expanded(&a.id, !expanded);
        }
                    // This agent's own pane/profile/tab. Notice collected
                    // locally: pane borrows self.panes, notice is self.
                    let mut notice: Option<String> = None;
                    let pane = self.panes.entry(a.id.clone()).or_default();
                    let mut open_url: Option<String> = None;
                    ui.horizontal(|ui| {
                        let url_edit = ui.add(
                            egui::TextEdit::singleline(&mut pane.url)
                                .desired_width((ui.available_width() - 82.0).max(80.0)),
                        );
                        if url_edit.changed() {
                            pane.url_dirty = true;
                        }
                        let url_enter = url_edit.has_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let label = if pane.connecting { "Starting..." } else { "Open" };
                        if ui.add_enabled(!pane.connecting, egui::Button::new(label)).clicked()
                            || (url_enter && !pane.connecting) {
                            open_url = Some(pane.url.clone());
                        }
                    });
                    if let Some(url) = open_url {
                        // Deferred: open_browser borrows all of self,
                        // the pane borrow above must end first. It
                        // spawns the connect on a worker thread.
                        let _ = pane;
                        self.open_browser(a, &url);
                        return;
                    }
                    let control = self.control_for(&a.id);
                    let pane = self.panes.entry(a.id.clone()).or_default();
                    if pane.state.handoff_active() {
                        let reason = pane.state.handoff.as_ref()
                            .map(|h| h.reason.clone()).unwrap_or_default();
                        let left = pane.state.handoff_left_secs();
                        ui.colored_label(RED, takeover_banner(&reason, left));
                        if ui.button("Done").clicked() {
                            match pane.state.finish_handoff("owner") {
                                Ok(_) => {
                                    pane.input.clear();
                                    pane.kbd_focus = false;
                                    control.resume_for(&a.id);
                                    notice = Some(if control.state() == TurnState::Running {
                                        "Takeover finished. Agent resuming.".into()
                                    } else {
                                        "Takeover finished.".into()
                                    });
                                }
                                Err(e) => notice = Some(e),
                            }
                        }
                    } else if pane.cdp.is_some() && ui.button("Take over tab").clicked() {
                        // Per-agent pause (regression): holding this
                        // tab never resumes another agent's turn.
                        if pane.state.start_handoff("manual", "owner", Duration::from_secs(180)).is_ok() {
                            pane.input.clear();
                            pane.kbd_focus = true;
                            let _ = control.pause_for(&a.id, "manual");
                        }
                    }
                    if pane.state.handoff_active() {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut pane.input)
                                    .hint_text("Type into page...")
                                    .desired_width((ui.available_width() - 150.0).max(70.0)),
                            );
                            if ui.button("Type").clicked() {
                                match &mut pane.cdp {
                                    Some(cdp) => match cdp.type_text(&pane.input.clone()) {
                                        Ok(()) => pane.input.clear(),
                                        Err(e) => notice = Some(e),
                                    },
                                    None => notice = Some("Browser is not open yet.".into()),
                                }
                            }
                            if ui.button("Enter").clicked() {
                                match &mut pane.cdp {
                                    Some(cdp) => if let Err(e) = cdp.press_key("Enter") { notice = Some(e); },
                                    None => notice = Some("Browser is not open yet.".into()),
                                }
                            }
                        });
                    }
                    // Frame + tabs scroll inside the Browser
                    // slice; URL and takeover controls above
                    // stay pinned (Done must never scroll away).
                    let frame_h = ui.available_height().max(60.0);
                    let frame_cap_h = frame_h;
                    egui::ScrollArea::vertical().id_salt("browser-pane")
                        .max_height(frame_h).auto_shrink([false, false])
                        .show(ui, |ui| {
                    // Popup/main tabs (regression): switch targets
                    // when the page opened more than one.
                    let mut switch_to: Option<String> = None;
                    if let Some(cdp) = &pane.cdp {
                        if cdp.targets().len() > 1 {
                            ui.horizontal_wrapped(|ui| {
                                for t in cdp.targets() {
                                    let label = if t.title.trim().is_empty() {
                                        t.url.clone()
                                    } else { t.title.clone() };
                                    let label: String = label.chars().take(24).collect();
                                    let cur = t.id == cdp.current_target();
                                    if ui.selectable_label(cur, label).clicked() && !cur {
                                        switch_to = Some(t.id.clone());
                                    }
                                }
                            });
                        }
                    }
                    if let Some(id) = switch_to {
                        if let Some(cdp) = &mut pane.cdp {
                            match cdp.switch_target(&id) {
                                Ok(()) => {
                                    pane.texture = None;
                                    if let Some(u) = cdp.current_url() {
                                        pane.current_url = u.to_string();
                                        pane.state.url = u.to_string();
                                        if !pane.url_dirty {
                                            pane.url = u.to_string();
                                        }
                                    }
                                }
                                Err(e) => notice = Some(e),
                            }
                        }
                    }
                    if let Some(tex) = &pane.texture {
                        // Fit the real frame aspect; never stretch tall.
                        let tex_size = tex.size_vec2();
                        let aspect = if tex_size.x > 0.0 { tex_size.y / tex_size.x } else { 0.75 };
                        // Fit width AND the Browser slice
                        // height: a portrait frame at full
                        // panel width was ~426px tall and
                        // pushed controls off screen.
                        let avail = ui.available_width();
                        let w = avail.min((frame_cap_h - 8.0).max(60.0) / aspect.max(0.1));
                        let size = egui::vec2(w, w * aspect);
                        let mut resp = None;
                        ui.horizontal(|ui| {
                            ui.add_space(((avail - w) / 2.0).max(0.0));
                            resp = Some(ui.add(
                                egui::Image::new((tex.id(), size))
                                    .sense(egui::Sense::click()),
                            ));
                        });
                        let resp = resp.unwrap();
                        pane.frame_rect = Some(resp.rect);
                        // Wheel over the held frame scrolls
                        // the page, not the panel (regression).
                        if pane.state.handoff_active() && resp.hovered() {
                            let dy = ui.input(|i| i.smooth_scroll_delta.y);
                            if dy.abs() > 0.5 {
                                if let Some(cdp) = &mut pane.cdp {
                                    let _ = cdp.scroll_by(-dy * 2.0);
                                }
                            }
                        }
                        if resp.clicked() {
                            if pane.state.handoff_active() {
                                pane.kbd_focus = true;
                                if let (Some(pos), Some(cdp)) =
                                    (resp.interact_pointer_pos(), &mut pane.cdp)
                                {
                                    let r = resp.rect;
                                    let _ = cdp.click_ratio(
                                        (pos.x - r.min.x) / r.width(),
                                        (pos.y - r.min.y) / r.height(),
                                    );
                                }
                            } else {
                                notice = Some(
                                    "Take over the tab first, then your clicks go to the page.".into(),
                                );
                            }
                        }
                    } else {
                        // Full placeholder frame (regression): the
                        // empty/loading state was one muted line
                        // over ~400px of void. Centered soft
                        // frame fills the slice, same layout in
                        // the expanded overlay.
                        let (title, sub) = if pane.connecting {
                            ("Starting browser...",
                             "Opening this agent's tab.")
                        } else if pane.cdp.is_some() {
                            ("Loading page...",
                             "Waiting for the first frame.")
                        } else {
                            ("No page open",
                             "Type a URL above and click Open, or ask the agent to browse.")
                        };
                        let h = (frame_cap_h - 8.0).max(90.0);
                        egui::Frame::new()
                            .fill(egui::Color32::from_rgb(243, 245, 248))
                            .stroke(egui::Stroke::new(1.0,
                                egui::Color32::from_rgb(221, 226, 234)))
                            .corner_radius(10.0)
                            .inner_margin(egui::Margin::same(16))
                            .show(ui, |ui| {
                                ui.set_min_height(h - 32.0);
                                ui.vertical_centered(|ui| {
                                    ui.add_space(
                                        ((h - 150.0) / 2.0).max(0.0));
                                    ui.label(egui::RichText::new(
                                        "\u{25ce}").size(44.0).color(BLUE));
                                    ui.strong(egui::RichText::new(title)
                                        .size(18.0));
                                    ui.colored_label(MUTED, sub);
                                    if pane.connecting
                                        || pane.cdp.is_some() {
                                        ui.add(egui::Spinner::new());
                                    }
                                });
                            });
                    }
                    });
                    if let Some(n) = notice {
                        self.notice = n;
                    }
    }

    fn send(&mut self) {
        let Some(agent) = self.current().cloned() else {
            return;
        };
        // Attachments actually reach the agent: paths in the prompt.
        let prompt = prompt_for(&self.input, &self.attachments);
        if prompt.is_empty() {
            return;
        }
        if prompt.chars().count() > 2000 {
            self.notice = "Message is over 2000 characters. Shorten it, or attach it as a file.".into();
            return;
        }
        // Per-agent control (regression): this agent running means
        // steer IT; another agent running never blocks this send.
        let control = self.control_for(&agent.id);
        if control.state() == TurnState::Running {
            match control.steer(&prompt) {
                Ok(()) => {
                    self.notice = "Steer queued for the running turn.".into();
                    self.input.clear();
                    self.attachments.clear();
                    self.attachment_sources.clear();
                    self.thumbs.clear();
                }
                Err(e) => self.notice = e,
            }
            return;
        }
        if self.rxs.contains_key(&agent.id) {
            self.notice = "A turn is already starting for this agent. Wait a moment.".into();
            return;
        }
        // Open the store BEFORE clearing the composer: on failure
        // the typed message and attachments must survive.
        let store = match Store::open(&self.store.root) {
            Ok(s) => s,
            Err(e) => { self.notice = format!("Could not open data folder: {e}"); return; }
        };
        // Harness must resolve BEFORE the composer clears: run_turn
        // fails on a missing CLI before saving the message, so
        // clearing first would lose the typed prompt entirely.
        let command = harness::find(&agent.harness).map(|d| d.command.to_string())
            .or_else(|| harness::custom_harnesses(&store.root).into_iter()
                .find(|h| h.id == agent.harness).map(|h| h.command));
        match command {
            Some(cmd) if harness::resolve(&cmd).is_some() => {}
            Some(cmd) => {
                self.notice = format!(
                    "{cmd} is not installed yet. Click Install in Settings; your message stays here.");
                return;
            }
            None => {
                self.notice = format!(
                    "Unknown harness '{}'. Pick one in Settings; your message stays here.",
                    agent.harness);
                return;
            }
        }
        // Workspace + cross-process turn lock also fail before
        // the message is saved: check before clearing, or the
        // typed prompt is lost with only a notice to show.
        if let Some(ws) = &agent.workspace {
            if !ws.trim().is_empty() && !std::path::Path::new(ws).is_dir() {
                self.notice = format!(
                    "This agent's workspace folder does not exist: {ws}. Fix it in Settings; your message stays here.");
                return;
            }
        }
        if self.bg_running(&agent.id) {
            // Background turn in THIS window: steer it instead of
            // the misleading other-window refusal (regression).
            if let Some(bg) = self.bg_control(&agent.id) {
                match bg.steer(&prompt) {
                    Ok(()) => {
                        self.notice = "Steer queued for the background turn.".into();
                        self.input.clear();
                        self.attachments.clear();
                        self.attachment_sources.clear();
                        self.thumbs.clear();
                    }
                    Err(e) => self.notice = e,
                }
                return;
            }
        }
        if turn_running_elsewhere(&self.store, &agent.id) {
            self.notice = "This agent is already running in another ineedspace window. Wait for it; your message stays here.".into();
            return;
        }
        self.input.clear();
        self.attachments.clear();
        self.attachment_sources.clear();
        self.thumbs.clear();
        self.live_texts.insert(agent.id.clone(), String::new());
        let (tx, rx) = channel();
        self.rxs.insert(agent.id.clone(), rx);
        std::thread::spawn(move || {
            let tx2 = tx.clone();
            let mut on_event = |ev: AgentEvent| {
                let _ = tx2.send(UiEvent::Agent(ev));
            };
            let result = run_turn(&store, &agent, &prompt, &control, &mut on_event);
            let _ = tx.send(UiEvent::Done(result));
        });
    }

    /// Install runs ONLY here, from a click, on a worker thread.
    fn install_click(&mut self, def: harness::HarnessDef) {
        if self.install_rx.is_some() {
            self.notice = "An install is already running. Wait for it to finish.".into();
            return;
        }
        self.notice = format!("Installing {} ...", def.label);
        let (tx, rx) = channel();
        self.install_rx = Some(rx);
        std::thread::spawn(move || {
            let msg = match harness::run_install(&def) {
                Ok(m) => m,
                Err(e) => e,
            };
            let _ = tx.send(msg);
        });
    }

    /// Mic: record 5 s on a worker thread, VAD-trim, transcribe with
    /// the owner STT command if set; text lands in the composer.
    fn mic_click(&mut self) {
        if self.voice_rx.is_some() { self.notice = "Already recording...".into(); return; }
        let Some(agent) = self.current().cloned() else {
            self.notice = "Create an agent first, then use the mic for it.".into();
            return;
        };
        self.notice = "Recording 5 seconds... speak now.".into();
        let (tx, rx) = channel();
        self.voice_rx = Some(rx);
        let root = self.store.root.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<String, String> {
                let store = Store::open(&root).map_err(|e| e.to_string())?;
                let cmd = std::env::var("INEEDSPACE_MIC_CMD").ok();
                let (path, _info, _kept) = extras::voice_record(&store, 5, cmd.as_deref())?;
                match ineedspace::team::transcribe(&path) {
                    Ok(t) if !t.trim().is_empty() => Ok(t.trim().to_string()),
                    Ok(_) => Err(format!("Recorded {}. Set INEEDSPACE_STT_CMD for speech-to-text.", path.display())),
                    Err(e) => Err(format!("Recorded {}. {e}", path.display())),
                }
            })();
            let _ = tx.send((agent.id, agent.name, result));
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        self.poll_search(ctx);
        // Per-frame IO caches (regression): roster + other-window
        // probes run once a second here, never per frame/row.
        if should_recheck(self.roster_checked.elapsed(), Duration::from_secs(1)) {
            self.roster_checked = std::time::Instant::now();
            for a in &self.agents {
                let running = turn_running_elsewhere(&self.store, &a.id);
                self.external_running.insert(a.id.clone(), running);
            }
            let stamp = file_stamp(&self.store.root.join("agents.json"));
            if stamp != self.roster_stamp
                || should_recheck(self.roster_parsed.elapsed(),
                    CACHE_MAX_AGE) {
                self.roster_stamp = stamp;
                self.roster_parsed = std::time::Instant::now();
                match self.store.agents_checked() {
                    Ok(fresh) => {
                        let selected_id = self.current().map(|a| a.id.clone());
                        let was_empty = self.agents.is_empty();
                        // A deleted agent's pane/browser dies with it.
                        self.panes.retain(|id, _| {
                            fresh.iter().any(|a| &a.id == id)
                        });
                        self.agents = fresh;
                        self.ensure_controls();
                        if let Some(id) = selected_id {
                            if let Some(i) = self.agents.iter()
                                .position(|a| a.id == id) {
                                self.selected = i;
                            } else {
                                // Selected agent deleted externally:
                                // its draft must not retarget to
                                // whoever shifted into the index.
                                self.input.clear();
                                self.attachments.clear();
                                self.attachment_sources.clear();
                                self.thumbs.clear();
                                self.confirm_delete = false;
                                self.delete_purge = false;
                                self.drafts.remove(&id);
                                self.team_draft_purge(&id);
                                if self.settings_agent_id.as_deref()
                                    == Some(id.as_str()) {
                                    self.show_settings = false;
                                    self.settings_agent_id = None;
                                    self.settings_name_draft = None;
                                }
                                self.selected = 0;
                            }
                        }
                        if was_empty && !self.agents.is_empty()
                            && self.wiz_name.trim().is_empty() {
                            self.show_wizard = false;
                        }
                    }
                    // Damaged roster: keep the last good list,
                    // say so once (stamp already updated).
                    Err(e) => self.notice =
                        format!("Agent list is damaged, not empty: {e}"),
                }
            }
        }
        // Notices are transient status, not permanent banners: a
        // stale "Agent resuming." must not sit on top forever.
        if self.notice != self.notice_seen {
            self.notice_seen = self.notice.clone();
            self.notice_since = std::time::Instant::now();
        } else if !self.notice.is_empty()
            && self.notice_since.elapsed() > Duration::from_secs(20)
        {
            self.notice.clear();
            self.notice_seen.clear();
        }
        // Remote input consumer: pending requests from the paired
        // viewer wait for the owner decision in this window.
        if let Some(rx) = &self.remote_rx {
            match rx.try_recv() {
                Ok(msg) => {
                    self.notice = msg;
                    self.remote_rx = None;
                    self.remote_check = std::time::Instant::now()
                        - Duration::from_secs(2);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.notice = "Remote decision ended without a result. Check remote pending.".into();
                    self.remote_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.remote_check.elapsed() > Duration::from_secs(1) {
            self.remote_check = std::time::Instant::now();
            // Only touch the queue when one exists: polling must
            // not create remote/ on machines that never pair.
            self.remote_pending =
                if self.store.root.join("remote").join("input.jsonl").exists() {
                    extras::remote_pending_inputs(&self.store)
                } else {
                    Vec::new()
                };
        }
        // Browser connect results from worker threads.
        loop {
            match self.browser_rx.try_recv() {
                Ok((agent_id, agent_name, result)) => {
                    let alive = self.agents.iter().any(|a| a.id == agent_id);
                    match result {
                        Ok(cdp) if alive => {
                            let pane = self.panes.entry(agent_id.clone()).or_default();
                            pane.connecting = false;
                            if pane.cdp.is_none() {
                                pane.cdp = Some(cdp);
                                pane.frames = 0;
                                pane.texture = None;
                                // Expand chosen before the page
                                // opened (or demo env) applies now.
                                if self.browser_expand_demo {
                                    pane.expanded = true;
                                }
                                if pane.expanded {
                                    if let Some(cdp) = &mut pane.cdp {
                                        let (w, h) = EXPANDED_VIEWPORT;
                                        let _ = cdp.set_viewport(w, h);
                                    }
                                }
                            }
                            self.notice = format!("{agent_name}'s browser pane live.");
                        }
                        Ok(_cdp) => {
                            // Agent deleted while connecting: drop
                            // kills the Chromium, nothing resurrects.
                        }
                        Err(e) => {
                            if let Some(pane) = self.panes.get_mut(&agent_id) {
                                pane.connecting = false;
                            }
                            if alive {
                                self.notice = e;
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
        // Background turn events (regression): live text lands in
        // the same bubble interactive turns use; the roster row
        // reads running from the registry, Stop works there.
        loop {
            match self.bg_event_rx.try_recv() {
                Ok((agent_id, ev)) => {
                    self.bg_seen.insert(agent_id.clone());
                    match ev {
                        AgentEvent::Text(t) => {
                            self.live_texts.entry(agent_id).or_default().push_str(&t);
                        }
                        AgentEvent::Tool(t) => {
                            if t.starts_with("Permission") || t.starts_with("Paused:") {
                                self.notice = t;
                            }
                        }
                        _ => {}
                    }
                }
                Err(_) => break,
            }
        }
        // Background turn finished: drop its live bubble (the
        // reply is in history) unless an interactive turn owns it.
        let bg_now: std::collections::HashSet<String> = self.bg_registry
            .lock().map(|m| m.keys().cloned().collect()).unwrap_or_default();
        let bg_done: Vec<String> = self.bg_seen.iter()
            .filter(|id| !bg_now.contains(*id)).cloned().collect();
        for id in bg_done {
            self.bg_seen.remove(&id);
            if !self.rxs.contains_key(&id) {
                self.live_texts.remove(&id);
                self.history_cache.remove(&id);
            }
        }
        if !bg_now.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        // Routines auto-fire on a timer while the app runs.
        if self.last_routine_check.elapsed() > Duration::from_secs(5) {
            self.last_routine_check = std::time::Instant::now();
            // Fire due routines + wake mailbox recipients on a
            // worker thread. Background origin: permission
            // declines, no modal ever pops for these turns.
            if self.bg_rx.is_none() {
                let (tx, rx) = channel();
                self.bg_rx = Some(rx);
                let root = self.store.root.clone();
                let registry = self.bg_registry.clone();
                let event_tx = self.bg_event_tx.clone();
                std::thread::spawn(move || {
                    let Ok(store) = Store::open(&root) else { return };
                    let declined = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let d1 = declined.clone();
                    let mut runner = |agent_id: &str, text: &str| -> Result<String, String> {
                        // Checked roster (regression): a damaged
                        // roster read as "not found" burned a
                        // routine retry claim with a false reason.
                        let agent = store.agents_checked()
                            .map_err(|e| format!("agent roster damaged: {e}"))?
                            .into_iter().find(|a| a.id == agent_id)
                            .ok_or_else(|| format!("routine agent {agent_id} not found; delivered to inbox only"))?;
                        let d = d1.clone();
                        let etx = event_tx.clone();
                        let aid = agent.id.clone();
                        let mut sink = move |ev: AgentEvent| {
                            if let AgentEvent::Tool(t) = &ev {
                                if t.starts_with("Permission declined") || t.starts_with("Permission cancelled") {
                                    d.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                            let _ = etx.send((aid.clone(), ev));
                        };
                        // Registered fresh control (regression):
                        // parallel with interactive turns, and
                        // the GUI can see + Stop this turn.
                        let control = bg_register(&registry, &agent.id);
                        let result = run_turn_background(&store, &agent, text,
                            &control, &mut sink);
                        bg_unregister(&registry, &agent.id, &control);
                        result
                    };
                    let fired = mailbox::run_due_routines(&store, ineedspace::store::now_ms(), &mut runner);
                    // Mailbox wake: unread mail runs a turn on the
                    // recipient (acked after success in mailbox).
                    let mut wake_runner = |agent_id: &str, text: &str| -> Result<String, String> {
                        let agent = store.resolve_agent(agent_id)
                            .map_err(|e| format!("{e}; mail stays unread"))?;
                        let etx = event_tx.clone();
                        let aid = agent.id.clone();
                        let mut sink = move |ev: AgentEvent| {
                            let _ = etx.send((aid.clone(), ev));
                        };
                        let control = bg_register(&registry, &agent.id);
                        let result = run_turn_background(&store, &agent, text,
                            &control, &mut sink);
                        bg_unregister(&registry, &agent.id, &control);
                        result
                    };
                    let woken = mailbox::wake_recipients(&store, &mut wake_runner);
                    let mut notes: Vec<String> = Vec::new();
                    if !fired.is_empty() {
                        notes.push(format!("Routine ran: {}",
                            fired.iter().map(|(e, r)| match r {
                                Ok(_) => e.text.clone(),
                                Err(err) => format!("{} ({err})", e.text),
                            }).collect::<Vec<_>>().join("; ")));
                    }
                    if !woken.is_empty() {
                        notes.push(format!("Mailbox woke: {}",
                            woken.iter().map(|(e, r)| match r {
                                Ok(_) => format!("{} (from {})", e.to, e.from),
                                Err(err) => format!("{} failed ({err}); mail stays unread", e.to),
                            }).collect::<Vec<_>>().join("; ")));
                    }
                    let n_declined = declined.load(std::sync::atomic::Ordering::SeqCst);
                    if n_declined > 0 {
                        notes.push(format!("{n_declined} permission(s) declined (background, no modal)."));
                    }
                    if !notes.is_empty() {
                        let _ = tx.send(notes.join(" "));
                    }
                });
            }
        }
        if let Some(rx) = &self.bg_rx {
            match rx.try_recv() {
                Ok(msg) => { self.notice = msg; self.bg_rx = None; }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => { self.bg_rx = None; }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.picker_rx {
            match rx.try_recv() {
                Ok((agent_id, agent_name, Ok(Some(path)))) => {
                    let here = self.current().map(|a| a.id.as_str())
                        == Some(agent_id.as_str());
                    self.pending_attach.push((Some(agent_id), path, None));
                    if !here {
                        self.notice = format!(
                            "File ready for {agent_name}. Switch back to attach it there."
                        );
                    }
                    self.picker_rx = None;
                }
                Ok((_, _, Ok(None))) => { self.picker_rx = None; }
                Ok((_, _, Err(e))) => { self.notice = e; self.picker_rx = None; }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.notice = "File dialog ended without a result. Try Attach again.".into();
                    self.picker_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.install_rx {
            match rx.try_recv() {
                Ok(msg) => {
                    self.notice = msg;
                    self.install_rx = None;
                    // Detection cache must not keep saying
                    // "not installed" after an install lands.
                    self.harness_cache = None;
                }
                // A dead worker must not block every later install.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.notice = "Install ended without a result. Check Settings, then try again.".into();
                    self.install_rx = None;
                    self.harness_cache = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.voice_rx {
            match rx.try_recv() {
                Ok((agent_id, agent_name, result)) => {
                    match result {
                        Ok(text) => {
                            if self.current().map(|a| a.id.as_str())
                                == Some(agent_id.as_str())
                            {
                                append_voice(&mut self.input, &text);
                                self.notice = "Voice added to the message box.".into();
                            } else {
                                append_voice(self.voice_stash
                                    .entry(agent_id).or_default(), &text);
                                self.notice = format!(
                                    "Voice text ready for {agent_name}. Switch back to use it there."
                                );
                            }
                        }
                        Err(e) => self.notice = e,
                    }
                    self.voice_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.notice = "Recording ended without a result. Try Mic again.".into();
                    self.voice_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        // Takeover expiry resumes a paused turn by itself,
        // per agent: several tabs can be held at once now.
        let paused: Vec<String> = self.controls.values()
            .filter_map(|c| c.pause_info().map(|p| p.agent_id)).collect();
        for agent_id in paused {
            let expired = match self.panes.get_mut(&agent_id) {
                Some(pane) => {
                    let expired = !pane.state.handoff_active();
                    if expired { pane.input.clear(); pane.kbd_focus = false; }
                    expired
                }
                None => true,
            };
            if expired {
                let control = self.control_for(&agent_id);
                control.resume_for(&agent_id);
                self.notice = if control.state() == TurnState::Running {
                    "Takeover expired. Agent resuming.".into()
                } else {
                    "Takeover expired.".into()
                };
            }
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        // Poll only the selected agent's pane; other agents' browsers
        // stay alive with their own profile/tab, frames resume on switch.
        if let Some(aid) = self.current().map(|a| a.id.clone()) {
            let mut demo_notice = false;
            let demo_control = self.control_for(&aid);
            if let Some(pane) = self.panes.get_mut(&aid) {
                if let Some(cdp) = &mut pane.cdp {
                    cdp.poll();
                    // URL bar follows the page (regression):
                    // in-page navigation/redirect/popup moved
                    // the target URL; sync unless typing.
                    if let Some(u) = cdp.current_url() {
                        if u != pane.current_url {
                            pane.current_url = u.to_string();
                            pane.state.url = u.to_string();
                            if !pane.url_dirty {
                                pane.url = u.to_string();
                            }
                        }
                    }
                    if let Some(n) = cdp.popup_notice.take() {
                        pane.texture = None;
                        self.notice = n;
                    }
                    if cdp.frames_seen != pane.frames {
                        pane.frames = cdp.frames_seen;
                        if let Some((w, h, rgba)) = &cdp.frame {
                            let img = egui::ColorImage::from_rgba_unmultiplied(
                                [*w as usize, *h as usize],
                                rgba,
                            );
                            pane.texture = Some(ctx.load_texture(
                                format!("browser-pane-{aid}"),
                                img,
                                Default::default(),
                            ));
                        }
                    }
                    ctx.request_repaint_after(Duration::from_millis(200));
                    if self.takeover_demo && pane.frames > 0 {
                        self.takeover_demo = false;
                        let _ = pane.state.start_handoff("manual", "owner", Duration::from_secs(180));
                        let _ = demo_control.pause_for(&aid, "manual");
                        let _ = cdp.click_ratio(0.3, 0.1);
                        let _ = cdp.type_text("halo gui takeover");
                        pane.kbd_focus = true;
                        demo_notice = true;
                    }
                }
            }
            if demo_notice {
                self.notice = "Takeover demo: typed into page while held.".into();
            }
        }
        // Drain every agent's turn channel (parallel turns).
        let mut pending_takeovers: Vec<(String, String)> = Vec::new();
        // Model-called request_takeover tool (regression) lands as a
        // request file from the browser MCP server; the GUI is
        // the person surface, so it pauses the turn and holds
        // the tab. Stale requests are dropped, never replayed.
        // Throttled (regression): was a read_to_string per agent
        // per frame. 300 ms is plenty for a human takeover.
        let takeover_agents = if poll_due(&mut self.last_takeover_poll, 300) {
            self.agents.clone()
        } else {
            Vec::new()
        };
        for a in takeover_agents {
            let path = self.store.agent_dir(&a.id)
                .join("takeover-request.json");
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let _ = std::fs::remove_file(&path);
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
                else { continue };
            let fresh = v.get("ts_ms").and_then(|t| t.as_u64())
                .map(|t| (t as u128) + 60_000
                    >= ineedspace::store::now_ms())
                .unwrap_or(false);
            if !fresh { continue; }
            let reason = v.get("reason").and_then(|r| r.as_str())
                .unwrap_or("manual").to_string();
            let control = self.control_for(&a.id);
            if control.pause_for(&a.id, &reason) {
                ineedspace::browser_mcp::set_lease_paused(
                    &self.store, &a, true);
                pending_takeovers.push((a.id.clone(), reason));
            }
        }
        let mut finished: Vec<String> = Vec::new();
        let agent_ids: Vec<String> = self.rxs.keys().cloned().collect();
        for agent_id in agent_ids {
            let mut done = false;
            loop {
                let ev = match self.rxs.get(&agent_id).map(|rx| rx.try_recv()) {
                    Some(Ok(ev)) => ev,
                    Some(Err(std::sync::mpsc::TryRecvError::Empty)) => break,
                    Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                        if !done {
                            done = true;
                            let live = self.live_texts.get(&agent_id)
                                .cloned().unwrap_or_default();
                            if live.is_empty() {
                                self.notice = "The turn ended unexpectedly. Send again.".into();
                            } else {
                                let saved = self.store.append_message(&agent_id,
                                    &ineedspace::store::Message {
                                        role: "agent".into(), kind: "text".into(),
                                        text: format!("{}\n\n[Turn ended unexpectedly. Partial reply saved.]",
                                            live.trim_end()),
                                        ts_ms: ineedspace::store::now_ms(),
                                    }).is_ok();
                                if saved {
                                    self.live_texts.remove(&agent_id);
                                    self.notice = "The turn ended unexpectedly (partial reply saved in chat).".into();
                                } else {
                                    self.notice = "The turn ended unexpectedly (partial reply kept above).".into();
                                }
                            }
                        }
                        break;
                    }
                    None => break,
                };
                match ev {
                    UiEvent::Agent(AgentEvent::TakeoverRequest(reason)) => {
                        pending_takeovers.push((agent_id.clone(), reason));
                    }
                    UiEvent::Agent(AgentEvent::Text(t)) => {
                        self.live_texts.entry(agent_id.clone()).or_default().push_str(&t);
                    }
                    UiEvent::Agent(AgentEvent::Tool(t)) => {
                        if t.starts_with("Permission") || t.starts_with("Paused:")
                            || t.starts_with("Takeover") {
                            self.notice = t;
                        }
                    }
                    UiEvent::Agent(_) => {}
                    UiEvent::Done(result) => {
                        done = true;
                        let had_partial = self.live_texts.get(&agent_id)
                            .map(|t| !t.is_empty()).unwrap_or(false);
                        self.live_texts.remove(&agent_id);
                        if let Err(e) = result {
                            self.notice = if had_partial {
                                format!("{e} (partial reply saved in chat)")
                            } else { e };
                        }
                    }
                }
            }
            if done { finished.push(agent_id); }
        }
        if !finished.is_empty() {
            for id in &finished { self.rxs.remove(id); }
            self.refresh_agents();
        }
        for (owner_id, reason) in pending_takeovers {
            if let Some(idx) = self.agents.iter().position(|a| a.id == owner_id) {
                let name = self.agents[idx].name.clone();
                self.select_agent(idx);
                self.top_tab = 0;
                self.show_side = true;
                let pane = self.panes.entry(owner_id.clone()).or_default();
                if !pane.state.handoff_active() {
                    let _ = pane.state.start_handoff(
                        &reason, "owner", Duration::from_secs(180));
                    pane.input.clear();
                }
                self.notice = format!(
                    "{name} asks you to take over the tab: {reason}. Handle it in the Browser panel, then click Done.");
            }
        }
        if self.any_running()
            || self.pending_permission_agent().is_some() {
            ctx.request_repaint_after(Duration::from_millis(120));
        } else if self.bg_rx.is_some() || self.install_rx.is_some()
            || self.voice_rx.is_some() || self.picker_rx.is_some()
            || !self.rxs.is_empty()
            || self.panes.values().any(|p| p.connecting)
            || self.remote_rx.is_some() || !self.remote_pending.is_empty() {
            // Worker results must land without mouse movement.
            ctx.request_repaint_after(Duration::from_millis(250));
        } else {
            // Routine auto-fire timer (5 s check above) must stay
            // alive while the window sits idle/minimized.
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Held pane with keyboard focus eats keys first (regression):
        // Ctrl+K/Ctrl+zoom must not fire while driving the page.
        self.forward_keyboard(ctx);
        if !self.show_wizard && !self.show_settings && !self.show_team
            && self.pending_permission_agent().is_none()
            && ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::K)) {
            ctx.memory_mut(|m| m.request_focus(egui::Id::new("chat-search")));
        }
        // Esc clears search (unless a modal/takeover owns Esc).
        if !self.search.is_empty() && !self.show_wizard && !self.show_settings
            && !self.show_team && self.pending_permission_agent().is_none()
            && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.search.clear();
            self.find_state = None;
        }
        // One zoom owner (regression): egui's own Ctrl +/- handler
        // double-applied (0.1 step then snap-back to our 0.05).
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let old_zoom = self.zoom;
        ctx.input(|i| {
            if i.modifiers.ctrl {
                if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                    self.zoom = (self.zoom + 0.05).min(1.5);
                }
                if i.key_pressed(egui::Key::Minus) {
                    self.zoom = (self.zoom - 0.05).max(0.5);
                }
                if i.key_pressed(egui::Key::Num0) {
                    self.zoom = 1.0;
                }
            }
        });
        if (self.zoom - old_zoom).abs() > f32::EPSILON {
            self.notice = format!("Zoom {}%", (self.zoom * 100.0).round() as i32);
            save_ui_prefs(&self.store.root, self.zoom, self.show_side);
        }
        ctx.set_zoom_factor(self.zoom); // zoom x native DPI, not override
        // Load bundled avatar textures once.
        for i in 0..7u8 {
            if !self.avatar_tried[i as usize] {
                self.avatar_tried[i as usize] = true;
                self.avatar_tex[i as usize] = avatar_texture(ctx, i);
            }
        }
        let mut style = (*ctx.style()).clone();
        style.visuals = egui::Visuals::light();
        style.visuals.panel_fill = BG;
        use egui::FontFamily::Proportional;
        style.text_styles.insert(egui::TextStyle::Body, egui::FontId::new(16.0, Proportional));
        style.text_styles.insert(egui::TextStyle::Button, egui::FontId::new(16.0, Proportional));
        style.text_styles.insert(egui::TextStyle::Heading, egui::FontId::new(22.0, Proportional));
        style.text_styles.insert(egui::TextStyle::Small, egui::FontId::new(13.0, Proportional));
        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
        style.spacing.button_padding = egui::vec2(11.0, 6.0);
        // One blue family: egui's cyan selection clashed with tabs.
        style.visuals.selection.bg_fill = egui::Color32::from_rgb(219, 231, 252);
        style.visuals.window_fill = PANEL;
        ctx.set_style(style);
        self.poll(ctx);
        // Second launch / tray click asked us forward (regression).
        // Stat throttled (regression); repaint timer keeps the
        // 300 ms poll alive while idle.
        ctx.request_repaint_after(Duration::from_millis(300));
        if poll_due(&mut self.last_focus_poll, 300) {
            let stamp = file_stamp(&self.store.root.join("focus-request"));
            if stamp != self.focus_stamp {
                self.focus_stamp = stamp;
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }

        // Close asks: background (minimize) or stop completely.
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_confirmed {
            // Cancel every close until a choice is made: a second
            // X click used to bypass the dialog and kill the turn.
            self.close_ask = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if self.close_ask {
            // Real modal (regression addendum): the background
            // must not stay clickable behind a close decision.
            let close_modal = egui::Modal::new(
                egui::Id::new("close-ask-modal")).show(ctx, |ui| {
                    ui.set_width(modal_width(ctx.content_rect().width(), 460.0));
                    ui.heading("Close ineedspace?");
                    ui.label(if cfg!(windows) {
                        "Hide to the tray and keep agents running, or stop everything and close?"
                    } else {
                        "Minimize and keep agents running, or stop everything and close?"
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui.button(if cfg!(windows) { "Hide to tray, keep running" } else { "Minimize, keep running" }).clicked() {
                            self.close_ask = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                        if ui.button("Stop completely").clicked() {
                            // Ask every turn to stop cleanly
                            // first; process exit is the backstop.
                            for c in self.controls.values() { c.request_stop(); }
                            if let Ok(m) = self.bg_registry.lock() {
                                for c in m.values() { c.request_stop(); }
                            }
                            self.close_confirmed = true;
                            self.close_ask = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if ui.button("Cancel").clicked() {
                            self.close_ask = false;
                        }
                    });
                });
            if close_modal.should_close() {
                self.close_ask = false;
            }
        }

        // Drag and drop files or images onto the window.
        // Behind a modal (regression) a drop must not silently
        // attach to the composer the dialog covers: refuse it
        // plainly instead. Picker results below are explicit
        // and target-bound, so they still land.
        let (raw_dropped, pathless): (Vec<String>, usize) =
            ctx.input(|i| {
                let paths: Vec<String> = i.raw.dropped_files.iter()
                    .filter_map(|f| f.path.as_ref()
                        .map(|p| p.display().to_string()))
                    .collect();
                let pathless = i.raw.dropped_files.len() - paths.len();
                (paths, pathless)
            });
        if pathless > 0 && !self.modal_open() {
            self.notice =
                "That drop had no file path (dragged image or text?). Save it as a file first, then drop or Attach it.".into();
        }
        let mut dropped: Vec<(String, Option<String>)> =
            if self.modal_open() {
            if !raw_dropped.is_empty() {
                self.notice =
                    "Close this dialog first, then drop files to attach them.".into();
            }
            Vec::new()
        } else {
            raw_dropped.into_iter().map(|p| (p, None)).collect()
        };
        // Pending picker/files attach only to their target agent;
        // others stay queued until that agent is selected again.
        // Behind a modal they stay queued too (regression
        // addendum): a chip landing under a backdrop would ride
        // the next Send unseen, same hazard as a refused drop.
        if !self.modal_open() {
            let current_id = self.current().map(|a| a.id.clone());
            let mut still_pending = Vec::new();
            for (target, path, root) in
                std::mem::take(&mut self.pending_attach) {
                if target.is_none() || target == current_id {
                    dropped.push((path, root));
                } else {
                    still_pending.push((target, path, root));
                }
            }
            self.pending_attach = still_pending;
        }
        if !dropped.is_empty() {
            if let Some(agent) = self.current().cloned() {
                if dropped.len() > 20 {
                    self.notice = format!(
                        "Attaching the first 20 of {} files.", dropped.len());
                    dropped.truncate(20);
                }
                for (path, scan_root) in dropped {
                    // Files-listing attach revalidation
                    // (regression audit): final component must
                    // not be a symlink and the canonical path
                    // must stay under the scan root.
                    if let Some(root) = &scan_root {
                        let ok = std::fs::symlink_metadata(&path)
                            .map(|m| m.is_file()
                                && !m.file_type().is_symlink())
                            .unwrap_or(false)
                            && match (std::fs::canonicalize(&path),
                                      std::fs::canonicalize(root)) {
                                (Ok(p), Ok(r)) => p.starts_with(&r),
                                _ => false,
                            };
                        if !ok {
                            self.notice = format!(
                                "Not attaching {path}: it changed since the listing (link or outside the folder). Refresh Files and try again.");
                            continue;
                        }
                    }
                    // Dedupe by source before copying: dropping
                    // the same file twice used to copy it twice
                    // and send it twice.
                    let src_key = std::fs::canonicalize(&path)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| path.clone());
                    if self.attachment_sources.contains(&src_key) {
                        self.notice = "That file is already attached.".into();
                        continue;
                    }
                    match self.store.attach(&agent.id, std::path::Path::new(&path)) {
                        Ok(dst) => {
                            // Image attachments get a real thumbnail
                            // preview (dimension-capped decode).
                            if let Some(tex) = load_thumb(ctx, &dst, 96) {
                                self.thumbs
                                    .push((dst.display().to_string(), tex));
                            }
                            self.attachments.push(dst.display().to_string());
                            self.attachment_sources.push(src_key);
                        }
                        Err(e) => self.notice = format!("Could not attach {path}: {e}"),
                    }
                }
            } else {
                self.notice = "Create an agent first, then drop files onto it.".into();
            }
        }

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                self.avatar_image(ui, 0, 38.0);
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        ui.strong(egui::RichText::new("ineedspace").size(21.0).color(egui::Color32::from_rgb(20,24,38)));
                        ui.colored_label(RED, "+");
                    });
                    ui.colored_label(MUTED, egui::RichText::new("W O R K S P A C E").size(10.0));
                });
                ui.separator();
                for (i, label) in ["\u{25c9} Chat", "Agents", "\u{25a4} Files"].iter().enumerate() {
                    let sel = self.top_tab == i;
                    let btn = egui::Button::new(*label)
                        .fill(if sel { egui::Color32::from_rgb(219,231,252) } else { PANEL })
                        .corner_radius(10.0);
                    if ui.add(btn).clicked() {
                        self.top_tab = i;
                    }
                }
                // Below 980px logical width (small window or high
                // zoom) search/zoom/panel move to a second row:
                // one row clipped Settings and the zoom controls.
                let narrow = ctx.content_rect().width() < 980.0;
                let panel_shown = self.show_side && ctx.content_rect().width() >= RIGHT_PANEL_MIN_W;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("\u{2699} Settings").clicked() {
                        if self.agents.is_empty() {
                            self.notice = "Create an agent first, then Settings opens for it.".into();
                        } else {
                            self.open_settings();
                        }
                    }
                    if !narrow {
                        // Zoom is Ctrl +/-/0 only (regression declutter:
                        // a permanent trio for a rare action).
                        if ui.button(if panel_shown { "Hide panel" } else { "Show panel" }).clicked() {
                            let (show, note) = panel_toggle(self.show_side, ctx.content_rect().width());
                            self.show_side = show;
                            save_ui_prefs(&self.store.root, self.zoom, self.show_side);
                            if let Some(note) = note { self.notice = note.into(); }
                        }
                        ui.add(egui::TextEdit::singleline(&mut self.search)
                            .id(egui::Id::new("chat-search"))
                            .hint_text("\u{1f50d} Search  Ctrl+K").desired_width(170.0));
                        if !self.search.is_empty()
                            && ui.small_button("\u{2715}").clicked() {
                            self.search.clear();
                            self.find_state = None;
                        }
                    }
                });
            });
            if ctx.content_rect().width() < 980.0 {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.search)
                        .id(egui::Id::new("chat-search"))
                        .hint_text("\u{1f50d} Search agents...  Ctrl+K").desired_width(220.0));
                    if !self.search.is_empty()
                        && ui.small_button("\u{2715}").clicked() {
                        self.search.clear();
                        self.find_state = None;
                    }
                    if ui.button(if self.show_side && ctx.content_rect().width() >= RIGHT_PANEL_MIN_W { "Hide panel" } else { "Show panel" }).clicked() {
                        let (show, note) = panel_toggle(self.show_side, ctx.content_rect().width());
                        self.show_side = show;
                        save_ui_prefs(&self.store.root, self.zoom, self.show_side);
                        if let Some(note) = note { self.notice = note.into(); }
                    }
                });
            }
        });

        // Left: New agent, filters, agent rows, local workspace.
        let win_w = ctx.content_rect().width();
        egui::SidePanel::left("agents")
            .resizable(true)
            .default_width(272.0)
            // Center keeps room: both panels maxed in a 980px
            // window used to crush chat to ~200px (regression).
            .width_range(210.0..=(win_w - 300.0 - 420.0).clamp(210.0, 340.0))
            .show(ctx, |ui| {
                let new_chat = egui::Button::new(egui::RichText::new("+  New agent").color(egui::Color32::WHITE).size(16.0))
                    .fill(BLUE)
                    .corner_radius(11.0).min_size(egui::vec2(ui.available_width(), 40.0));
                if ui.add(new_chat).clicked() {
                    self.open_wizard();
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.selectable_label(!self.pinned_only, "All agents").clicked() { self.pinned_only = false; }
                    if ui.selectable_label(self.pinned_only, "Pinned").clicked() { self.pinned_only = true; }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Team").clicked() { self.open_team(); }
                    });
                });
                ui.add_space(4.0);
                let q = self.search.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
                if !q.is_empty() && self.search_done_query != q {
                    ui.colored_label(MUTED, "Searching chats...");
                }
                egui::ScrollArea::vertical().id_salt("agents-list").max_height((ui.available_height() * if self.agents.len() > 6 { 0.68 } else if self.agents.len() <= 3 { 0.42 } else { 0.52 }).max(80.0)).show(ui, |ui| {
                    let mut order: Vec<usize> = (0..self.agents.len()).collect();
                    order.sort_by_key(|&i| !self.agents[i].pinned);
                    let mut shown = 0usize;
                    for i in order {
                        let agent_owned = self.agents[i].clone();
                        let agent = &agent_owned;
                        if self.pinned_only && !agent.pinned { continue; }
                        if !q.is_empty() && !agent.name.to_lowercase().contains(&q)
                            && !self.cached_contains(&agent.id, &q) { continue; }
                        let selected = i == self.selected;
                        let fill = if selected { egui::Color32::from_rgb(232,240,254) } else { PANEL };
                        let resp = egui::Frame::new().fill(fill).corner_radius(12.0)
                            .inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    self.avatar_image(ui, agent.avatar, 40.0);
                                    ui.vertical(|ui| {
                                        ui.horizontal(|ui| {
                                            ui.add(egui::Label::new(egui::RichText::new(&agent.name).strong()).truncate()).on_hover_text(&agent.name);
                                            let (status, color) = self.agent_status(agent);
                                            ui.colored_label(color, status);
                                            if agent.pinned { ui.colored_label(RED, "pinned"); }
                                        });
                                        if !agent.role.is_empty() {
                                            ui.add(egui::Label::new(
                                                egui::RichText::new(&agent.role).color(MUTED)).truncate());
                                        }
                                        let preview = self.cached_preview(&agent.id);
                                        ui.add(egui::Label::new(
                                            egui::RichText::new(preview).color(MUTED)).truncate());
                                    });
                                });
                            }).response;
                        shown += 1;
                        if resp.interact(egui::Sense::click()).clicked() {
                            self.select_agent(i);
                        }
                        ui.add_space(4.0);
                    }
                    if self.agents.is_empty() {
                        ui.colored_label(MUTED, "No agents yet. New agent creates your first agent.");
                    } else if shown == 0 {
                        ui.colored_label(MUTED, "No agents match your search.");
                    }
                });
                // Chats (regression): current + archived threads for
                // the selected agent, replacing the dead footer.
                // Clicking a past chat swaps it in (current is
                // archived first, nothing deleted).
                ui.separator();
                if let Some(agent) = self.current().cloned() {
                    let busy = self.rxs.contains_key(&agent.id)
                        || self.external_running.get(&agent.id)
                            .copied().unwrap_or(false);
                    ui.horizontal(|ui| {
                        ui.strong("Chats");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add_enabled(!busy, egui::Button::new("+ New")).clicked() {
                                match ineedspace::turn::clear_context(&self.store, &agent) {
                                    Ok(msg) => {
                                        self.history_cache.remove(&agent.id);
                                        self.live_texts.remove(&agent.id);
                                        self.threads_cache = None;
                                        self.thread_hits_cache = None;
                                        self.find_state = None;
                                        self.invalidate_search();
                                        self.notice = msg;
                                    }
                                    Err(e) => self.notice = e,
                                }
                            }
                        });
                    });
                    let stale = self.threads_cache.as_ref()
                        .map(|(id, at, _)| id != &agent.id
                            || at.elapsed() > std::time::Duration::from_secs(5))
                        .unwrap_or(true);
                    if stale {
                        let threads = self.store.threads(&agent.id);
                        self.threads_cache = Some((agent.id.clone(),
                            std::time::Instant::now(), threads));
                    }
                    let threads = self.threads_cache.as_ref()
                        .map(|(_, _, t)| t.clone()).unwrap_or_default();
                    let q = self.search.split_whitespace()
                        .collect::<Vec<_>>().join(" ").to_lowercase();
                    // Content hits come from the search worker
                    // (regression); the UI thread never scans files.
                    let debounce_done = self.search_done_query == q;
                    let hits: Vec<ineedspace::store::ThreadHit> =
                        if q.is_empty() {
                            Vec::new()
                        } else {
                            self.thread_hits_cache.as_ref()
                                .filter(|(id, query, _, _)| {
                                    id == &agent.id && query == &q
                                })
                                .map(|(_, _, _, h)| h.clone())
                                .unwrap_or_default()
                        };
                    egui::ScrollArea::vertical().id_salt("threads")
                        .max_height((ui.available_height()).max(60.0))
                        .show(ui, |ui| {
                        if !q.is_empty() {
                            // Search mode: threads whose messages
                            // contain the query, with snippet.
                            if hits.is_empty() {
                                ui.colored_label(MUTED, if debounce_done {
                                    "No chat messages match your search."
                                } else { "Searching..." });
                            }
                            for hit in &hits {
                                let short = short_title(&hit.title);
                                let label = format!("{} \u{b7} {} match{}",
                                    if hit.current { format!("Current \u{b7} {short}") } else { short },
                                    hit.matches,
                                    if hit.matches == 1 { "" } else { "es" });
                                let btn = egui::Button::new(
                                    egui::RichText::new(label).size(14.0)
                                        .color(if hit.current { BLUE } else { egui::Color32::from_rgb(30, 41, 59) }))
                                    .fill(if hit.current { egui::Color32::from_rgb(232, 240, 254) } else { PANEL })
                                    .corner_radius(8.0)
                                    .min_size(egui::vec2(ui.available_width(), 30.0));
                                let resp = ui.add_enabled(!busy, btn)
                                    .on_hover_text(&hit.title);
                                ui.add(egui::Label::new(
                                    egui::RichText::new(&hit.snippet)
                                        .size(12.0).color(MUTED)).wrap());
                                ui.add_space(4.0);
                                if resp.clicked() && hit.current {
                                    self.find_state = Some((agent.id.clone(),
                                        q.clone(), 0, true));
                                }
                                if resp.clicked() && !hit.current {
                                    match ineedspace::turn::open_thread(&self.store, &agent, &hit.id) {
                                        Ok(msg) => {
                                            self.history_cache.remove(&agent.id);
                                            self.live_texts.remove(&agent.id);
                                            self.threads_cache = None;
                                            self.invalidate_search();
                                            // Jump to first match in the
                                            // opened archive (regression
                                            // audit: was None, landing
                                            // at the bottom instead).
                                            self.find_state = Some((agent.id.clone(),
                                                q.clone(), 0, true));
                                            self.notice = msg;
                                        }
                                        Err(e) => self.notice = e,
                                    }
                                }
                            }
                            return;
                        }
                        let mut past = 0usize;
                        for t in &threads {
                            if !t.current { past += 1; }
                            let short = short_title(&t.title);
                            let label = if t.current {
                                format!("Current \u{b7} {short}")
                            } else {
                                short
                            };
                            let btn = egui::Button::new(
                                egui::RichText::new(label).size(14.0)
                                    .color(if t.current { BLUE } else { egui::Color32::from_rgb(30, 41, 59) }))
                                .fill(if t.current { egui::Color32::from_rgb(232, 240, 254) } else { PANEL })
                                .corner_radius(8.0)
                                .min_size(egui::vec2(ui.available_width(), 30.0));
                            let resp = ui.add_enabled(!busy, btn)
                                .on_hover_text(format!("{}\n{} messages", t.title, t.messages));
                            if resp.clicked() && !t.current {
                                match ineedspace::turn::open_thread(&self.store, &agent, &t.id) {
                                    Ok(msg) => {
                                        self.history_cache.remove(&agent.id);
                                        self.live_texts.remove(&agent.id);
                                        self.threads_cache = None;
                                        self.thread_hits_cache = None;
                                        self.find_state = None;
                                        self.invalidate_search();
                                        self.notice = msg;
                                    }
                                    Err(e) => self.notice = e,
                                }
                            }
                        }
                        if past == 0 {
                            ui.colored_label(MUTED, "No past chats yet. + New archives this one.");
                        }
                    });
                }
            });

        // Takeover fallback (regression): zooming in can shrink
        // the logical width under 980 and hide the right
        // panel mid-handoff; Done must stay reachable.
        if !(self.show_side && ctx.content_rect().width() >= RIGHT_PANEL_MIN_W) {
            if let Some(a) = self.current().cloned() {
                let (held, expanded) = self.panes.get_mut(&a.id)
                    .map(|pane| (pane.state.handoff_active(), pane.expanded))
                    .unwrap_or((false, false));
                if held && !expanded {
                    let control = self.control_for(&a.id);
                    egui::TopBottomPanel::top("takeover-fallback")
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                ui.colored_label(RED,
                                    "You hold the browser tab. Panel is hidden (narrow window or zoom).");
                                if ui.button("Expand").clicked() {
                                    self.set_browser_expanded(&a.id, true);
                                }
                                if ui.button("Done").clicked() {
                                    if let Some(pane) = self.panes.get_mut(&a.id) {
                                        let _ = pane.state.finish_handoff("owner");
                                        pane.input.clear();
                                        pane.kbd_focus = false;
                                    }
                                    control.resume_for(&a.id);
                                    self.notice = "Takeover finished.".into();
                                }
                            });
                        });
                }
            }
        }

        // Right: Todo above Browser (split scroll, regression).
        if self.show_side && ctx.content_rect().width() >= RIGHT_PANEL_MIN_W {
        egui::SidePanel::right("side")
            .resizable(true)
            .default_width(300.0)
            .width_range(230.0..=(win_w - 272.0 - 420.0).clamp(230.0, 440.0))
            .show(ctx, |ui| {
              // Split scroll (regression): Todo slice on top,
              // Browser slice below, each scrolls alone.
              let desired_todo = self.current().cloned()
                  .map(|a| match &*self.cached_todos(&a.id) {
                      Ok(t) => todo_desired_height(t.len()),
                      Err(_) => 156.0, // error line + stack
                  }).unwrap_or_else(|| todo_desired_height(0));
              let (todo_h, browser_h) =
                  right_split_heights(ui.available_height(), desired_todo);
              let panel_w = ui.available_width();
              ui.allocate_ui(egui::vec2(panel_w, todo_h), |ui| {
                ui.horizontal(|ui| { ui.label(egui::RichText::new("\u{2611}").size(18.0).color(RED)); ui.strong(egui::RichText::new("Todo").size(18.0)); });
                if let Some(a) = self.current().cloned() {
                    // Cached (regression): no read/parse per frame.
                    let todos_rc = self.cached_todos(&a.id);
                    let mut todo_err = false;
                    let todos: Vec<ineedspace::store::TodoItem> =
                        match &*todos_rc {
                            Ok(t) => t.clone(),
                            Err(e) => { todo_err = true; ui.colored_label(RED, e.clone()); Vec::new() }
                        };
                    let done = todos.iter().filter(|t| t.status == "done" || t.status == "completed").count();
                    if todos.is_empty() && !todo_err {
                        // Agent-owned (owner correction
                        // 2027-01-02): plain empty state, no
                        // manual Add task input/button.
                        ui.colored_label(MUTED,
                            "No tasks yet. The agent adds tasks as it works.");
                    } else if !todos.is_empty() {
                        ui.horizontal(|ui| {
                            ui.label("Progress");
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(format!("{done} of {} done", todos.len()));
                            });
                        });
                        let frac = done as f32 / todos.len() as f32;
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::hover());
                        ui.painter().rect_filled(rect, 4.0, egui::Color32::from_rgb(226,232,240));
                        if frac > 0.0 {
                            let mut fill_rect = rect;
                            fill_rect.set_width(rect.width() * frac);
                            ui.painter().rect_filled(fill_rect, 4.0, BLUE);
                        }
                    }
                    // Read-only rows: checkbox/status are the
                    // agent's (todowrite / todo.updated), the
                    // user only watches. No toggle, no Add.
                    let items_h = ui.available_height().max(0.0);
                    egui::ScrollArea::vertical().id_salt("todo-items")
                        .max_height(items_h).auto_shrink([false, false])
                        .show(ui, |ui| {
                    for t in todos.iter() {
                        ui.horizontal(|ui| {
                            let checked = t.status == "done" || t.status == "completed";
                            ui.label(egui::RichText::new(
                                if checked { "\u{2611}" } else { "\u{2610}" })
                                .color(if checked { BLUE } else { MUTED }));
                            if t.status == "running" || t.status == "in_progress" {
                                ui.colored_label(BLUE, "\u{25cf}");
                            }
                            let mut rt = egui::RichText::new(&t.text);
                            if checked { rt = rt.color(MUTED).strikethrough(); }
                            ui.add(egui::Label::new(rt).truncate()).on_hover_text(&t.text);
                        });
                    }
                    });
                }
              });
              ui.separator();
              ui.allocate_ui(egui::vec2(panel_w, browser_h), |ui| {
                if let Some(a) = self.current().cloned() {
                    let expanded = self.panes.get(&a.id)
                        .map(|pane| pane.expanded).unwrap_or(false);
                    if expanded {
                        // Placeholder frame (regression), not a
                        // header over a void.
                        egui::Frame::new()
                            .fill(egui::Color32::from_rgb(243, 245, 248))
                            .stroke(egui::Stroke::new(1.0,
                                egui::Color32::from_rgb(221, 226, 234)))
                            .corner_radius(10.0)
                            .inner_margin(egui::Margin::same(16))
                            .show(ui, |ui| {
                                ui.set_min_height(
                                    (browser_h - 32.0).max(90.0));
                                ui.vertical_centered(|ui| {
                                    ui.add_space(
                                        ((browser_h - 190.0) / 2.0)
                                            .max(0.0));
                                    ui.label(egui::RichText::new(
                                        "\u{25ce}").size(44.0)
                                        .color(BLUE));
                                    ui.strong(egui::RichText::new(
                                        "Browser expanded").size(18.0));
                                    ui.colored_label(MUTED,
                                        "The page is over the window.");
                                    if ui.button("Shrink").clicked() {
                                        self.set_browser_expanded(
                                            &a.id, false);
                                    }
                                });
                            });
                    } else {
                        self.browser_pane_ui(ui, &a);
                    }
                }
              });
            });
        }

        // Center: real top-tab views. Chat is the conversation,
        // Agents is the roster as cards, Files is the agent folder.
        egui::CentralPanel::default().show(ctx, |ui| {
            if self.top_tab == 1 {
                self.agents_view(ui);
                return;
            }
            if self.top_tab == 2 {
                self.files_view(ui);
                return;
            }
            let Some(agent) = self.current().cloned() else {
                ui.heading("Create your first agent");
                ui.label("The wizard asks for a name, an avatar, and a harness.");
                return;
            };
            ui.horizontal(|ui| {
                self.avatar_image(ui, agent.avatar, 44.0);
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(egui::RichText::new(&agent.name).size(19.0).strong()).truncate()).on_hover_text(&agent.name);
                        let (status, color) = self.agent_status(&agent);
                        ui.colored_label(color, status);
                    });
                    if !agent.role.is_empty() {
                        ui.colored_label(MUTED, &agent.role);
                    }
                    // Pin lives in Settings, New chat in the
                    // Chats list, Settings in the top bar (loop
                    // 29 declutter: header is name + status).
                });
            });
            ui.separator();
            let history = self.cached_history(&agent.id);
            let hist_limit = self.history_limits.get(&agent.id).copied().unwrap_or(200);
            if history.len() >= hist_limit {
                ui.horizontal(|ui| {
                    ui.colored_label(MUTED,
                        format!("Showing latest {hist_limit} messages"));
                    if ui.button("Load older").clicked() {
                        self.history_limits.insert(agent.id.clone(), hist_limit + 200);
                        self.history_cache.remove(&agent.id);
                    }
                });
            }
            // In-chat find (regression): top search highlights
            // matches in this chat; Prev/Next jumps between
            // matching bubbles. Older-than-page matches say so.
            let find_q = self.search.split_whitespace()
                .collect::<Vec<_>>().join(" ").to_lowercase();
            if !find_q.is_empty() {
                let loaded_matches = history.iter()
                    .filter(|m| m.kind == "text"
                        && ineedspace::store::search_match(&m.text, &find_q))
                    .count();
                let total_matches = self.thread_hits_cache.as_ref()
                    .filter(|(id, query, _, _)| id == &agent.id && query == &find_q)
                    .and_then(|(_, _, _, hits)| hits.iter()
                        .find(|h| h.current).map(|h| h.matches))
                    .unwrap_or(loaded_matches);
                let stale_find = self.find_state.as_ref()
                    .map(|(id, query, _, _)| id != &agent.id || query != &find_q)
                    .unwrap_or(true);
                if stale_find {
                    self.find_state = Some((agent.id.clone(), find_q.clone(), 0, false));
                }
                ui.horizontal(|ui| {
                    ui.colored_label(MUTED, format!(
                        "Find: {loaded_matches} message{} in loaded chat{}",
                        if loaded_matches == 1 { "" } else { "s" },
                        if total_matches > loaded_matches {
                            format!(" ({total_matches} total, Load older for the rest)")
                        } else { String::new() }));
                    if loaded_matches > 0 {
                        let pos = self.find_state.as_ref().map(|f| f.2).unwrap_or(0)
                            .min(loaded_matches - 1);
                        ui.label(format!("{} of {loaded_matches}", pos + 1));
                        if ui.small_button("Prev").clicked() {
                            let next = if pos == 0 { loaded_matches - 1 } else { pos - 1 };
                            self.find_state = Some((agent.id.clone(), find_q.clone(), next, true));
                        }
                        if ui.small_button("Next").clicked() {
                            let next = (pos + 1) % loaded_matches;
                            self.find_state = Some((agent.id.clone(), find_q.clone(), next, true));
                        }
                    }
                    if ui.small_button("Clear").clicked() {
                        self.search.clear();
                        self.find_state = None;
                    }
                });
            }
            egui::TopBottomPanel::bottom("composer")
                .show_separator_line(false)
                .show_inside(ui, |ui| {
                if !self.attachments.is_empty() {
                    let mut remove: Option<usize> = None;
                    ui.horizontal_wrapped(|ui| {
                        for (idx, path) in self.attachments.iter().enumerate() {
                            if let Some((_, tex)) = self.thumbs.iter().find(|(p, _)| p == path) {
                                ui.add(egui::Image::new((tex.id(), egui::vec2(48.0, 48.0))));
                            }
                            let name = std::path::Path::new(path)
                                .file_name().map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| path.clone());
                            ui.label(attach_display_name(&name)
                                .chars().take(24).collect::<String>())
                                .on_hover_text(&name);
                            if ui.small_button("x").clicked() { remove = Some(idx); }
                        }
                    });
                    if let Some(idx) = remove {
                        let gone = self.attachments.remove(idx);
                        if idx < self.attachment_sources.len() {
                            self.attachment_sources.remove(idx);
                        }
                        self.thumbs.retain(|(p, _)| p != &gone);
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    // One Attach (images auto-detected), Mic, and
                    // the counter only near the limit (regression).
                    if ui.button("+ Attach").on_hover_text("Attach a file or image, or drop files anywhere").clicked() {
                        self.pick_click(false);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let n = prompt_for(&self.input, &self.attachments).chars().count();
                        if n > 1600 {
                            ui.colored_label(if n > 2000 { RED } else { MUTED }, format!("{n} / 2000"));
                        }
                        if ui.button("Mic").clicked() { self.mic_click(); }
                    });
                });
                ui.horizontal_top(|ui| {
                    let control = self.control_for(&agent.id);
                    let bg_control = self.bg_control(&agent.id)
                        .filter(|c| c.state() == TurnState::Running
                            && c.active_agent().as_deref() == Some(agent.id.as_str()));
                    let running = (control.state() == TurnState::Running
                        && control.active_agent().as_deref() == Some(agent.id.as_str()))
                        || bg_control.is_some();
                    // Turn owned by another window/process
                    // (regression): Stop via the stop file.
                    let external = !running && self.external_running
                        .get(&agent.id).copied().unwrap_or(false);
                    let edit = ui.add(
                        egui::TextEdit::multiline(&mut self.input)
                            .id(egui::Id::new("composer"))
                            .hint_text(if bg_control.is_some() {
                                "Background turn running. Steer it, or Stop. (Ctrl+Enter)"
                            } else if external {
                                "Turn running in another window. Stop it, or wait."
                            } else if running {
                                "Steer the running agent... (Ctrl+Enter to send)"
                            } else {
                                "Message the agent... (Ctrl+Enter to send)"
                            })
                            .desired_rows(2)
                            .desired_width((ui.available_width() - if running || external { 172.0 } else { 96.0 }).max(90.0)),
                    );
                    if running {
                        // Stop cuts the turn (cancel/abort); Steer
                        // beside it redirects instead. Background
                        // turns are registered now (regression), so
                        // Stop reaches them too.
                        let stopping = control.stop_requested()
                            || bg_control.as_ref().map(|c| c.stop_requested()).unwrap_or(false);
                        let stop_btn = egui::Button::new(
                            egui::RichText::new(if stopping { "Stopping" } else { "Stop" }).color(RED),
                        )
                        .fill(egui::Color32::from_rgb(254, 226, 226))
                        .corner_radius(10.0)
                        .min_size(egui::vec2(64.0, 40.0));
                        if ui.add_enabled(!stopping, stop_btn).clicked() {
                            let mut asked = control.request_stop();
                            if let Some(bg) = &bg_control {
                                asked = bg.request_stop() || asked;
                            }
                            if asked {
                                self.notice = "Stopping the turn...".into();
                            }
                        }
                    }
                    if external {
                        let stopping = self.external_stopping.contains(&agent.id);
                        let stop_btn = egui::Button::new(
                            egui::RichText::new(if stopping { "Stopping" } else { "Stop" }).color(RED),
                        )
                        .fill(egui::Color32::from_rgb(254, 226, 226))
                        .corner_radius(10.0)
                        .min_size(egui::vec2(64.0, 40.0));
                        if ui.add_enabled(!stopping, stop_btn)
                            .on_hover_text("Stop the turn running in another window/process")
                            .clicked() {
                            match ineedspace::turn::request_turn_stop(&self.store, &agent) {
                                Ok(_) => {
                                    self.external_stopping.insert(agent.id.clone());
                                    self.notice = "Stopping the other window's turn...".into();
                                }
                                Err(e) => self.notice = e,
                            }
                        }
                    } else {
                        self.external_stopping.remove(&agent.id);
                    }
                    let label = if running { "Steer" } else { "Send" };
                    let send_btn = egui::Button::new(
                        egui::RichText::new(label).color(egui::Color32::WHITE),
                    )
                    .fill(BLUE)
                    .corner_radius(10.0)
                    .min_size(egui::vec2(78.0, 40.0));
                    let ctrl_enter = edit.has_focus()
                        && ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Enter));
                    if ui.add_enabled(!external, send_btn).clicked() || (ctrl_enter && !external) {
                        self.send();
                    }
                });
                // Suggestion chips (approved design): fill the
                // composer, never send on their own.
                ui.horizontal_wrapped(|ui| {
                    for chip in ["+ Recon this target",
                                 "+ Check this finding",
                                 "\u{2630} Summarize changes",
                                 "+ Write the report"] {
                        if ui.small_button(chip).clicked() {
                            // Append, never overwrite: a chip click
                            // must not eat a half-written steer.
                            let text = chip.chars().skip(2).collect::<String>();
                            let text = text.trim();
                            if self.input.trim().is_empty() {
                                self.input = text.to_string();
                            } else if !self.input.ends_with(char::is_whitespace) {
                                self.input.push(' ');
                                self.input.push_str(text);
                            } else {
                                self.input.push_str(text);
                            }
                            ui.ctx().memory_mut(|m| m.request_focus(
                                egui::Id::new("composer")));
                        }
                    }
                });
                });
            egui::ScrollArea::vertical()
                .id_salt(("chat", &agent.id))
                // Reading older pages must not yank to bottom.
                .stick_to_bottom(true) // regression: egui sticks only when already at bottom; Load older must not kill follow-forever
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Another agent's kept partial reply must not
                    // suppress this agent's empty state.
                    let live_text = self.live_texts.get(&agent.id).cloned().unwrap_or_default();
                    let live_here = self.rxs.contains_key(&agent.id)
                        || self.bg_running(&agent.id) || !live_text.is_empty();
                    if history.is_empty() && !live_here {
                        ui.add_space(60.0);
                        ui.vertical_centered(|ui| {
                            self.avatar_image(ui, agent.avatar, 64.0);
                            ui.strong(format!("Say hello to {}", agent.name));
                            ui.colored_label(MUTED, "Ask for recon, a finding check, or anything. Steer appears only while it runs.");
                        });
                    }
                    // Bubbles fit the actual center width (narrow
                    // window / high zoom), capped at design widths.
                    let avail = ui.available_width();
                    // regression audit: caps were 430/470 in a
                    // ~776px column, wasting the design width.
                    let user_bubble = (avail * 0.82).min(640.0).max(140.0);
                    let agent_bubble = (avail - 64.0).min(680.0).max(140.0);
                    let blocks = group_history(&history);
                    let last_block = blocks.len().saturating_sub(1);
                    let running_here = self.rxs.contains_key(&agent.id)
                        || self.bg_running(&agent.id);
                    let mut match_ord = 0usize;
                    for (bi, block) in blocks.iter().enumerate() {
                        match block {
                            ChatBlock::Reasoning { text, ts_ms } => {
                                // Live tail block starts open so the
                                // person watches it think; older
                                // blocks stay collapsed to one line.
                                egui::CollapsingHeader::new(
                                    egui::RichText::new(format!(
                                        "Reasoning \u{b7} {}", reasoning_preview(text)))
                                        .color(MUTED).size(14.0))
                                    .id_salt(("reasoning", &agent.id, ts_ms,
                                        md_seed(&[text])))
                                    .default_open(running_here && bi == last_block)
                                    .show(ui, |ui| {
                                        ui.colored_label(MUTED, text);
                                    });
                            }
                            ChatBlock::Tool { text, ts_ms, count } => {
                                let label = if *count > 1 {
                                    format!("Tool \u{b7} {text} (x{count})")
                                } else {
                                    format!("Tool \u{b7} {text}")
                                };
                                if text.chars().count() > 120 {
                                    egui::CollapsingHeader::new(
                                        egui::RichText::new(format!(
                                            "Tool \u{b7} {}...", reasoning_preview(text)))
                                            .color(MUTED).size(14.0))
                                        .id_salt(("tool", &agent.id, ts_ms,
                                        md_seed(&[text])))
                                        .show(ui, |ui| { ui.label(*text); });
                                } else {
                                    ui.colored_label(MUTED,
                                        egui::RichText::new(label).size(14.0));
                                }
                            }
                            ChatBlock::Msg(msg) => {
                                let is_match = msg.kind == "text"
                                    && ineedspace::store::search_match(&msg.text, &find_q);
                                let ord = if is_match {
                                    let o = match_ord; match_ord += 1; Some(o)
                                } else { None };
                                let is_target = ord.is_some()
                                    && self.find_state.as_ref()
                                        .map(|(_, _, pos, pending)| *pending && Some(*pos) == ord)
                                        .unwrap_or(false);
                                let resp = if msg.role == "user" {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                        egui::Frame::new()
                                            .fill(egui::Color32::from_rgb(219,231,252))
                                            .corner_radius(14.0)
                                            .inner_margin(egui::Margin::same(10))
                                            .show(ui, |ui| {
                                                ui.set_max_width(user_bubble);
                                                // Bubble sits right, content
                                                // reads left-to-right top-down.
                                                ui.with_layout(
                                                    egui::Layout::top_down(egui::Align::Min),
                                                    |ui| {
                                                // Attached images render as
                                                // thumbnails (regression), not
                                                // raw paths; other files
                                                // show their name only.
                                                let (head, files) = match msg.text
                                                    .split_once("\n[attached files]\n") {
                                                    Some((h, f)) => (h, f),
                                                    None => (msg.text.as_str(), ""),
                                                };
                                                if !head.trim().is_empty() {
                                                    render_markdown(ui, head, user_bubble, &find_q,
                                                        md_seed(&[&agent.id, &msg.ts_ms.to_string(), &msg.role, &msg.text]));
                                                }
                                                for path in files.lines()
                                                    .map(str::trim)
                                                    .filter(|p| !p.is_empty()) {
                                                    let name = std::path::Path::new(path)
                                                        .file_name()
                                                        .map(|n| n.to_string_lossy().into_owned())
                                                        .unwrap_or_else(|| path.to_string());
                                                    // Direct child only,
                                                    // guarded decode (loop
                                                    // 50, same rule as
                                                    // image_attachments):
                                                    // canonicalize-prefix
                                                    // then re-open raced a
                                                    // symlink/FIFO swap.
                                                    // Cache key carries
                                                    // mtime+len so a
                                                    // replaced file
                                                    // re-thumbs.
                                                    let attach_dir = self.store
                                                        .agent_dir(&agent.id)
                                                        .join("attachments");
                                                    let parent_ok =
                                                        std::path::Path::new(path)
                                                        .parent()
                                                        .map(|par| par.file_name()
                                                            .map(|n| n == "attachments")
                                                            .unwrap_or(false)
                                                            && par.parent()
                                                                .and_then(|a| a.file_name())
                                                                .map(|n| n.to_string_lossy()
                                                                    == ineedspace::store::sanitize(&agent.id))
                                                                .unwrap_or(false))
                                                        .unwrap_or(false);
                                                    let stored = attach_dir.join(&name);
                                                    let stamp = std::fs::symlink_metadata(&stored)
                                                        .map(|m| format!("{}-{}",
                                                            m.len(),
                                                            m.modified().ok()
                                                                .and_then(|t| t.duration_since(
                                                                    std::time::UNIX_EPOCH).ok())
                                                                .map(|d| d.as_millis())
                                                                .unwrap_or(0)))
                                                        .unwrap_or_default();
                                                    let cache_key =
                                                        format!("{path}#{stamp}");
                                                    if !self.hist_thumbs
                                                        .contains_key(&cache_key)
                                                        && self.hist_thumbs.len() > 128 {
                                                        self.hist_thumbs.clear();
                                                    }
                                                    let ctx = ui.ctx().clone();
                                                    let tex = self.hist_thumbs
                                                        .entry(cache_key)
                                                        .or_insert_with(|| {
                                                            if parent_ok {
                                                                load_thumb(&ctx, &stored, 240)
                                                            } else { None }
                                                        }).clone();
                                                    match tex {
                                                        Some(tex) => {
                                                            let size = tex.size_vec2();
                                                            let scale = (240.0 / size.x.max(1.0)).min(1.0);
                                                            ui.add(egui::Image::new(
                                                                (tex.id(), size * scale)));
                                                            ui.colored_label(MUTED,
                                                                egui::RichText::new(
                                                                    attach_display_name(&name))
                                                                    .size(12.0));
                                                        }
                                                        None => {
                                                            ui.colored_label(MUTED,
                                                                format!("Attached: {}",
                                                                    attach_display_name(&name)));
                                                        }
                                                    }
                                                }
                                                    });
                                            });
                                    })
                                } else {
                                    ui.horizontal(|ui| {
                                        self.avatar_image(ui, agent.avatar, 36.0);
                                        egui::Frame::new()
                                            .fill(PANEL)
                                            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(226,232,240)))
                                            .corner_radius(14.0)
                                            .inner_margin(egui::Margin::same(10))
                                            .show(ui, |ui| {
                                                ui.set_max_width(agent_bubble);
                                              ui.vertical(|ui| {
                                                render_markdown(ui, &msg.text, agent_bubble, &find_q,
                                                    md_seed(&[&agent.id, &msg.ts_ms.to_string(), &msg.role, &msg.text]));
                                              });
                                            });
                                    })
                                };
                                if is_target {
                                    resp.response.scroll_to_me(Some(egui::Align::Center));
                                    if let Some(f) = &mut self.find_state { f.3 = false; }
                                }
                                ui.add_space(8.0);
                            }
                        }
                    }
                    // Live reply renders as the agent's bubble,
                    // streaming in place; before the first token
                    // (and between tool calls) it says Thinking
                    // instead of showing nothing at all.
                    if running_here || !live_text.is_empty() {
                        ui.horizontal(|ui| {
                            self.avatar_image(ui, agent.avatar, 36.0);
                            egui::Frame::new()
                                .fill(PANEL)
                                .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(226,232,240)))
                                .corner_radius(14.0)
                                .inner_margin(egui::Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_max_width(agent_bubble);
                                    if live_text.is_empty() {
                                        ui.colored_label(MUTED, "Thinking...");
                                    } else {
                                        render_markdown(ui, &live_text, agent_bubble, &find_q,
                                            md_seed(&[&agent.id, "live"]));
                                        if running_here {
                                            ui.colored_label(MUTED, "...");
                                        }
                                    }
                                });
                        });
                    }
                });
        });

        // Expanded browser overlay (regression): full-window pane
        // at 1280x800 page size. Same body as the panel slice;
        // Shrink in its header returns to the slice. Rendered
        // before modals/toast so those stay on top.
        if let Some(a) = self.current().cloned() {
            let expanded = self.panes.get(&a.id)
                .map(|pane| pane.expanded).unwrap_or(false);
            if expanded {
                let rect = ctx.content_rect().shrink(12.0);
                egui::Window::new("Browser expanded")
                    .id(egui::Id::new("browser-expanded"))
                    .title_bar(false)
                    .collapsible(false)
                    .resizable(false)
                    .fixed_pos(rect.min)
                    .fixed_size(rect.size())
                    .show(ctx, |ui| {
                        let size = ui.available_size();
                        ui.allocate_ui(size, |ui| {
                            self.browser_pane_ui(ui, &a);
                        });
                    });
            }
        }

        // Notice overlay (regression): floating toast, never in flow,
        // so appearing/expiring shifts no layout. Modals show the
        // notice inside themselves instead.
        // Also hidden while a decision modal is up (regression
        // audit): permission/remote show the notice inside
        // themselves (double render), and the Foreground toast
        // floated clickable over the close-ask modal. Expanded
        // browser keeps the toast: nothing else shows it there.
        if !self.notice.is_empty()
            && !self.show_wizard && !self.show_team && !self.show_settings
            && !self.close_ask
            && self.pending_permission_agent().is_none()
            && self.remote_pending.is_empty()
        {
            let mut close = false;
            egui::Area::new(egui::Id::new("notice-toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -86.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgb(30, 41, 59))
                        .corner_radius(12.0)
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .shadow(egui::Shadow {
                            offset: [0, 4], blur: 16, spread: 0,
                            color: egui::Color32::from_black_alpha(60),
                        })
                        .show(ui, |ui| {
                            ui.set_max_width(modal_width(
                                ctx.content_rect().width(), 560.0));
                            ui.horizontal(|ui| {
                                ui.add(egui::Label::new(
                                    egui::RichText::new(&self.notice)
                                        .color(egui::Color32::WHITE))
                                    .truncate())
                                    .on_hover_text(&self.notice);
                                if ui.button("x").clicked() { close = true; }
                            });
                        });
                });
            if close {
                self.notice.clear();
                self.notice_seen.clear();
            }
        }

        // Decision modals own the screen (regression): wizard/
        // settings/team keep their state but are not drawn
        // under a permission/remote backdrop, and remote waits
        // behind permission instead of stacking on top of it.
        let deciding = !self.permission_queue().is_empty()
            || !self.remote_pending.is_empty();
        if !deciding {
            match modal_layer(self.show_wizard, self.show_team,
                self.show_settings) {
                ModalLayer::Wizard => self.wizard(ctx),
                ModalLayer::Team => self.team_panel(ctx),
                ModalLayer::Settings => self.settings(ctx),
                ModalLayer::None => {}
            }
        }
        self.permission_modal(ctx);
        if self.permission_queue().is_empty() {
            self.remote_modal(ctx);
        }
    }
}

impl App {
    fn agents_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Agents");
            ui.colored_label(MUTED, format!("{} total", self.agents.len()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("+ New agent").clicked() {
                    self.open_wizard();
                }
                if ui.button("Team").clicked() { self.open_team(); }
            });
        });
        ui.separator();
        if self.agents.is_empty() {
            ui.colored_label(MUTED, "No agents yet. New agent creates your first agent.");
            return;
        }
        let q = self.search.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        egui::ScrollArea::vertical().id_salt("agents-view").auto_shrink([false, false]).show(ui, |ui| {
            // Pinned first, same order as the roster.
            let mut order: Vec<usize> = (0..self.agents.len()).collect();
            order.sort_by_key(|&i| !self.agents[i].pinned);
            let mut shown = 0usize;
            for i in order {
                let agent_owned = self.agents[i].clone();
                let agent = &agent_owned;
                if self.pinned_only && !agent.pinned { continue; }
                if !q.is_empty() && !agent.name.to_lowercase().contains(&q)
                    && !self.cached_contains(&agent.id, &q) { continue; }
                shown += 1;
                let preview = self.cached_preview(&agent.id);
                let (status, color) = self.agent_status(agent);
                egui::Frame::new()
                    .fill(PANEL)
                    .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(226, 232, 240)))
                    .corner_radius(12.0)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            self.avatar_image(ui, agent.avatar, 52.0);
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.add(egui::Label::new(egui::RichText::new(&agent.name).strong()).truncate()).on_hover_text(&agent.name);
                                    ui.colored_label(color, status);
                                    if agent.pinned { ui.colored_label(RED, "pinned"); }
                                });
                                let role = if agent.role.is_empty() { String::new() } else { format!("{} \u{b7} ", agent.role) };
                                ui.colored_label(MUTED, format!("{role}{} \u{b7} {}", agent.harness,
                                    if agent.model.is_empty() { "default model" } else { &agent.model }));
                                ui.colored_label(MUTED, preview);
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("\u{2699} Settings").clicked() {
                                    self.select_agent(i);
                                    self.open_settings();
                                }
                                if ui.button("Open chat").clicked() {
                                    self.select_agent(i);
                                    self.top_tab = 0;
                                }
                            });
                        });
                    });
                ui.add_space(6.0);
            }
            if shown == 0 {
                ui.colored_label(MUTED, "No agents match your search.");
            }
        });
    }

    fn files_view(&mut self, ui: &mut egui::Ui) {
        let Some(agent) = self.current().cloned() else {
            ui.heading("Files");
            ui.colored_label(MUTED, "Create an agent first.");
            return;
        };
        // Two areas (regression): agent folder (attachments, memory)
        // and the workspace folder where the agent's work lands.
        // Before this Files always showed the internal folder,
        // so a custom-workspace agent's output was invisible.
        let ws_path = agent.workspace.clone()
            .filter(|w| !w.trim().is_empty())
            .map(std::path::PathBuf::from);
        let want_ws = self.files_ws.get(&agent.id).copied()
            .unwrap_or(ws_path.is_some());
        // is_dir via the 2 s cache, not a stat per frame (regression).
        let ws_is_dir = match &ws_path {
            Some(w) => self.workspace_is_dir_cached(&agent.id, &w.display().to_string()),
            None => false,
        };
        let show_ws = want_ws && ws_is_dir;
        let dir = if show_ws {
            ws_path.clone().unwrap()
        } else {
            self.store.agent_dir(&agent.id)
        };
        ui.horizontal(|ui| {
            self.avatar_image(ui, agent.avatar, 40.0);
            ui.vertical(|ui| {
                ui.heading(format!("{} files", agent.name));
                ui.colored_label(MUTED, if show_ws {
                    "Workspace folder (Open folder shows the full path)"
                } else if ws_path.is_some() && want_ws {
                    "Workspace folder is missing; showing agent folder. Fix it in Settings."
                } else {
                    "Agent folder (Open folder shows the full path)"
                });
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Open folder").clicked() {
                    let opener = if cfg!(windows) { "explorer" }
                        else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
                    let mut opener_cmd = std::process::Command::new(opener);
                    ineedspace::harness::clean_env(&mut opener_cmd);
                    match ineedspace::child::no_window(
                        opener_cmd.arg(&dir)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null()))
                        .spawn() {
                        Ok(_) => self.notice = format!("Files: {}", dir.display()),
                        Err(e) => self.notice = format!("Could not open {}: {e}", dir.display()),
                    }
                }
                if ui.button("Attach file").clicked() { self.pick_click(false); }
            });
        });
        ui.horizontal(|ui| {
            if ui.selectable_label(!show_ws, "Agent folder").clicked() {
                self.files_ws.insert(agent.id.clone(), false);
            }
            let ws_label = if ws_path.is_some() { "Workspace" } else { "Workspace (not set)" };
            if ui.add_enabled(ws_path.is_some(),
                egui::Button::selectable(show_ws, ws_label)).clicked() {
                self.files_ws.insert(agent.id.clone(), true);
            }
            if ws_path.is_none() {
                ui.colored_label(MUTED, "Set a workspace in Settings to see agent work here.");
            }
        });
        ui.separator();
        let q = self.search.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        // Search must filter before the cap: capping at newest 200
        // first made older matches invisible while the UI claimed
        // no files matched. Listing is cached 2 s (regression): the
        // recursive walk + per-file stat was per frame.
        // Key includes the area flag (regression audit): agent
        // folder listing hides internal files, workspace does
        // not, so a workspace pointing at the agent folder
        // must not reuse the other area's cached listing.
        let dir_key = format!("{}|{}", if show_ws { "ws" } else { "agent" },
            dir.display());
        // Drain the walk worker first (regression): a result for
        // another view is cached under its own key, it just
        // never renders as this view's listing. Inflight is
        // cleared on every terminal path (audit: a gen
        // mismatch used to wedge it forever).
        if let Some(rx) = &self.files_rx {
            match rx.try_recv() {
                Ok(res) => {
                    // Clear tracking only on gen match
                    // (regression audit): a stale result must
                    // not kill a newer scan's tracking.
                    let gen_match = self.files_inflight.as_ref()
                        .map(|(gen, _, _)| *gen) == Some(res.gen);
                    if gen_match {
                        self.files_rx = None;
                        self.files_cancel = None;
                        self.files_inflight = None;
                        self.files_gen = self.files_gen.wrapping_add(1);
                        let gen = self.files_gen;
                        if self.files_error.as_ref().map(|(a, k, _)|
                            a == &res.agent_id && k == &res.dir_key)
                            .unwrap_or(false) {
                            self.files_error = None;
                        }
                        if let Some(backoff) =
                            files_refresh_backoff(res.duration) {
                            self.files_retry_after = Some((
                                res.agent_id.clone(), res.dir_key.clone(),
                                std::time::Instant::now() + backoff));
                        }
                        self.files_cache.insert(
                            (res.agent_id, res.dir_key),
                            (std::time::Instant::now(), gen,
                             std::rc::Rc::new(res.rows), res.truncated,
                             res.skipped_links));
                        // Cap 8 listings, evict oldest.
                        while self.files_cache.len() > 8 {
                            let oldest = self.files_cache.iter()
                                .min_by_key(|(_, (at, _, _, _, _))| *at)
                                .map(|(k, _)| k.clone());
                            match oldest {
                                Some(k) => { self.files_cache.remove(&k); }
                                None => break,
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.files_rx = None;
                    self.files_cancel = None;
                    // Worker died: explicit error + 2 s backoff,
                    // never a fabricated empty listing (audit).
                    if let Some((_, aid, key)) = self.files_inflight.take() {
                        self.files_error = Some((aid.clone(), key.clone(),
                            "Files scan stopped before finishing. Retrying shortly.".into()));
                        self.files_retry_after = Some((aid, key,
                            std::time::Instant::now()
                                + Duration::from_secs(2)));
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(
                        Duration::from_millis(100));
                }
            }
        }
        // Another view's scan no longer blocks this one
        // (regression): cancel it and start ours this frame.
        // The dropped receiver makes its send fail; its
        // partial rows are never cached.
        if self.files_inflight.as_ref()
            .map(|(_, id, key)| id != &agent.id || key != &dir_key)
            .unwrap_or(false) {
            if let Some(cancel) = &self.files_cancel {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.files_rx = None;
            self.files_inflight = None;
            self.files_cancel = None;
            self.files_scan_gen = self.files_scan_gen.wrapping_add(1);
        }
        let cache_key = (agent.id.clone(), dir_key.clone());
        let cached = self.files_cache.get(&cache_key);
        let cache_matches = cached.is_some();
        let stale = cached
            .map(|(at, _, _, _, _)| should_recheck(
                at.elapsed(), Duration::from_secs(2)))
            .unwrap_or(true);
        let inflight_matches = self.files_inflight.as_ref()
            .map(|(_, id, key)| id == &agent.id && key == &dir_key)
            .unwrap_or(false);
        let retry_wait = self.files_retry_after.as_ref()
            .map(|(id, key, at)| id == &agent.id && key == &dir_key
                && std::time::Instant::now() < *at)
            .unwrap_or(false);
        let action = files_action(cache_matches, stale,
            inflight_matches, self.files_inflight.is_some(), retry_wait);
        if matches!(action,
            FilesAction::ShowAndScan | FilesAction::ScanAndWait)
            && self.files_active_walks
                .load(std::sync::atomic::Ordering::Relaxed) >= 3 {
            // Abandoned stuck walks cap (regression audit):
            // cooperative cancel cannot interrupt a hung
            // syscall, so do not pile up threads; say so and
            // retry shortly.
            self.files_error = Some((agent.id.clone(), dir_key.clone(),
                "Previous file scans are still finishing on a slow folder. Retrying shortly.".into()));
            self.files_retry_after = Some((agent.id.clone(),
                dir_key.clone(), std::time::Instant::now()
                    + Duration::from_secs(2)));
        } else if matches!(action,
            FilesAction::ShowAndScan | FilesAction::ScanAndWait) {
            self.files_scan_gen = self.files_scan_gen.wrapping_add(1);
            let gen = self.files_scan_gen;
            let (tx, rx) = channel();
            self.files_rx = Some(rx);
            self.files_inflight = Some((gen, agent.id.clone(),
                dir_key.clone()));
            let cancel = std::sync::Arc::new(
                std::sync::atomic::AtomicBool::new(false));
            self.files_cancel = Some(cancel.clone());
            let store = self.store.clone();
            let agent_id = agent.id.clone();
            let scan_key = dir_key.clone();
            let scan_dir = dir.clone();
            let active = self.files_active_walks.clone();
            active.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let spawned = std::thread::Builder::new()
                .name("files-walk".into()).spawn(move || {
                struct Guard(std::sync::Arc<
                    std::sync::atomic::AtomicUsize>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1,
                            std::sync::atomic::Ordering::Relaxed);
                    }
                }
                let _guard = Guard(active);
                let started = std::time::Instant::now();
                // 15 s deadline (regression): entry budget alone
                // does not bound a hung filesystem.
                let deadline = started + Duration::from_secs(15);
                let (listed, truncated, cancelled, skipped_links) =
                    if show_ws {
                    store.list_files_budget_cancellable(
                        &scan_dir, 5000, false, &cancel, Some(deadline))
                } else {
                    store.list_agent_files_cancellable(
                        &agent_id, 5000, &cancel, Some(deadline))
                };
                if cancelled { return; }
                let now = std::time::SystemTime::now();
                let rows: Vec<FileRow> = listed.into_iter()
                    .map(|(path, len, modified)|
                        file_row(&scan_dir, path, len, modified, now))
                    .collect();
                let _ = tx.send(FilesResult {
                    gen, agent_id, dir_key: scan_key, rows, truncated,
                    skipped_links, duration: started.elapsed(),
                });
            });
            if spawned.is_err() {
                self.files_active_walks.fetch_sub(1,
                    std::sync::atomic::Ordering::Relaxed);
                self.files_rx = None;
                self.files_inflight = None;
                self.files_cancel = None;
                self.files_error = Some((agent.id.clone(),
                    dir_key.clone(),
                    "Could not start the file scan. Retrying shortly.".into()));
                self.files_retry_after = Some((agent.id.clone(),
                    dir_key.clone(), std::time::Instant::now()
                        + Duration::from_secs(2)));
            }
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        let files_error_msg = self.files_error.as_ref()
            .filter(|(aid, key, _)| aid == &agent.id && key == &dir_key)
            .map(|(_, _, msg)| msg.clone());
        let has_files_error = files_error_msg.is_some();
        if let Some(msg) = files_error_msg {
                ui.horizontal(|ui| {
                    ui.colored_label(egui::Color32::from_rgb(185, 28, 28), &msg);
                    if retry_wait && ui.button("Scan now").clicked() {
                        self.files_retry_after = None;
                        self.files_error = None;
                        ui.ctx().request_repaint();
                    }
                });
        }
        if retry_wait && !has_files_error {
            // Backoff with no error (slow scan) must still
            // explain itself and offer an override (regression
            // audit: blank pane for up to 30 s otherwise).
            ui.horizontal(|ui| {
                ui.colored_label(MUTED,
                    "File refresh paused after a slow scan.");
                if ui.button("Scan now").clicked() {
                    self.files_retry_after = None;
                    ui.ctx().request_repaint();
                }
            });
        }
        if !cache_matches {
            // Never render another agent/area's listing here.
            if !retry_wait {
                ui.horizontal(|ui| {
                    ui.colored_label(MUTED, "Scanning files...");
                    if ui.button("Cancel scan").clicked() {
                        if let Some(cancel) = &self.files_cancel {
                            cancel.store(true,
                                std::sync::atomic::Ordering::Relaxed);
                        }
                        self.files_rx = None;
                        self.files_inflight = None;
                        self.files_cancel = None;
                        self.files_scan_gen =
                            self.files_scan_gen.wrapping_add(1);
                        self.files_error = Some((agent.id.clone(),
                            dir_key.clone(), "Scan cancelled.".into()));
                        self.files_retry_after = Some((agent.id.clone(),
                            dir_key.clone(), std::time::Instant::now()
                                + Duration::from_secs(60)));
                        ui.ctx().request_repaint();
                    }
                });
            }
            return;
        }
        if inflight_matches {
            ui.horizontal(|ui| {
                ui.colored_label(MUTED, "Refreshing file list...");
                if ui.button("Cancel scan").clicked() {
                    if let Some(cancel) = &self.files_cancel {
                        cancel.store(true,
                            std::sync::atomic::Ordering::Relaxed);
                    }
                    self.files_rx = None;
                    self.files_inflight = None;
                    self.files_cancel = None;
                    self.files_scan_gen =
                        self.files_scan_gen.wrapping_add(1);
                    // Back off instead of rescanning next frame;
                    // Scan now (error row) overrides by hand.
                    self.files_error = Some((agent.id.clone(),
                        dir_key.clone(), "Scan cancelled.".into()));
                    self.files_retry_after = Some((agent.id.clone(),
                        dir_key.clone(), std::time::Instant::now()
                            + Duration::from_secs(60)));
                    ui.ctx().request_repaint();
                }
            });
        }
        let (gen, files, files_truncated, skipped_links) =
            self.files_cache.get(&cache_key)
            .map(|(_, g, f, t, l)| (*g, f.clone(), *t, *l))
            .unwrap_or((0, std::rc::Rc::new(Vec::new()), false, 0));
        // Filtered indices cached per (generation, query): a
        // repaint never rescans the listing (regression).
        let filter_fresh = self.files_filter_cache.as_ref()
            .map(|(g, query, _)| *g == gen && query == &q).unwrap_or(false);
        if !filter_fresh {
            self.files_filter_cache = Some((gen, q.clone(),
                std::rc::Rc::new(file_filter(&files, &q))));
        }
        let indices = self.files_filter_cache.as_ref()
            .map(|(_, _, v)| v.clone()).unwrap_or_default();
        // Show-more page size for this exact view (regression).
        let limit_key = format!("{}|{}|{}|{}", agent.id,
            if show_ws { "ws" } else { "agent" }, dir.display(), q);
        if self.files_limits.len() > 64
            && !self.files_limits.contains_key(&limit_key) {
            self.files_limits.clear();
        }
        let files_limit = self.files_limits.get(&limit_key)
            .copied().unwrap_or(200).max(200);
        if files_truncated {
            ui.colored_label(MUTED, "Partial listing: scan budget, time limit, or 5000-file cap reached; some files are not shown or searched.");
        }
        if skipped_links > 0 {
            ui.colored_label(MUTED, format!(
                "Links in this folder are not followed or listed: {skipped_links}."));
        }
        if files.is_empty() {
            if !inflight_matches && skipped_links == 0 {
                ui.colored_label(MUTED, "No files yet. Attachments and agent work land here.");
            }
            return;
        }
        // Selected preview row (regression), cloned out of the
        // listing so the borrow ends before mutating self.
        let selected_row = self.file_selected.as_ref()
            .and_then(|(aid, key, path)| {
            if !aid.is_empty() && aid != &agent.id { return None; }
            if !key.is_empty() && key != &dir_key { return None; }
            files.iter().find(|r| &r.path_label == path
                || &r.rel == path)
                .map(|r| (r.path.clone(), r.rel.clone(), r.badge,
                    r.size_label.clone(), r.date_label.clone(),
                    r.modified, r.len))
        });
        // Show more/fewer pinned above the list (regression): at
        // the bottom of a 200-row scroll nobody finds it.
        if indices.len() > files_limit {
            ui.horizontal(|ui| {
                ui.colored_label(MUTED, format!(
                    "Showing {} of {} matching files.",
                    files_limit, indices.len()));
                if ui.button("Show more").clicked() {
                    self.files_limits.insert(limit_key.clone(),
                        files_limit + 200);
                }
            });
        } else if files_limit > 200 && indices.len() > 200 {
            ui.horizontal(|ui| {
                ui.colored_label(MUTED, format!(
                    "Showing all {} matching files.", indices.len()));
                if ui.button("Show fewer").clicked() {
                    self.files_limits.insert(limit_key.clone(), 200);
                }
            });
        }
        let avail_h = ui.available_height();
        let preview_h = if selected_row.is_some() {
            230.0f32.min(avail_h * 0.45)
        } else { 0.0 };
        let list_h = (avail_h - preview_h).max(80.0);
        if indices.is_empty() {
            ui.colored_label(MUTED, "No files match your search.");
        }
        // Virtualized (regression audit): show() rendered every
        // taken row each frame, so Show more x N built
        // thousands of widgets ~8x/s while an agent ran.
        // show_rows builds only the visible slice; row
        // height is fixed so the scrollbar stays honest.
        let total_rows = indices.len().min(files_limit);
        egui::ScrollArea::vertical().id_salt("files-view")
            .auto_shrink([false, false]).max_height(list_h)
            .show_rows(ui, 34.0, total_rows, |ui, range| {
            for pos in range {
                let row = &files[indices[pos]];
                let is_sel = self.file_selected.as_ref()
                    .map(|(aid, key, p)| (aid.is_empty() || aid == &agent.id)
                        && (key.is_empty() || key == &dir_key)
                        && p == &row.path_label)
                    .unwrap_or(false);
                ui.horizontal(|ui| {
                    ui.set_max_width((ui.available_width() - 12.0).max(200.0));
                    // Type badge (regression): fixed width so names
                    // align; text glyphs, never emoji tofu.
                    egui::Frame::new()
                        .fill(row.badge_color.gamma_multiply(0.12))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(4, 2))
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(30.0, 16.0),
                                egui::Layout::centered_and_justified(
                                    egui::Direction::LeftToRight),
                                |ui| {
                                    ui.add(egui::Label::new(
                                        egui::RichText::new(row.badge)
                                            .size(11.0).strong()
                                            .color(row.badge_color)));
                                });
                        });
                    // Truncate + hover, width reserved for date
                    // + size + Attach: a deep path must not push
                    // them off the row (regression audit).
                    // Narrow center (150% DPI / min width):
                    // date+size columns drop so Preview/
                    // Attach never clip (regression audit).
                    let narrow = ui.available_width() < 560.0;
                    let label_w = (ui.available_width()
                        - if narrow { 190.0 } else { 330.0 }).max(80.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(label_w, 22.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(label_w);
                            let resp = ui.add(egui::Label::new(
                                egui::RichText::new(&row.rel)
                                    .color(if is_sel { BLUE } else {
                                        egui::Color32::from_rgb(30, 41, 59)
                                    })
                                    )
                                .truncate().sense(egui::Sense::click()));
                            // Hover text only when hovered: the
                            // format! ran per row per frame.
                            if resp.hovered() {
                                resp.clone().on_hover_text(format!(
                                    "{}\nClick to preview", row.rel));
                            }
                            if resp.clicked() {
                                self.file_selected = Some((
                                    agent.id.clone(), dir_key.clone(),
                                    row.path_label.clone()));
                            }
                        });
                    if !narrow {
                        ui.allocate_ui_with_layout(
                            egui::vec2(84.0, 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.colored_label(MUTED, &row.date_label);
                            });
                        ui.allocate_ui_with_layout(
                            egui::vec2(72.0, 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.colored_label(MUTED, &row.size_label);
                            });
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Attach").clicked() {
                            self.pending_attach
                                .push((Some(agent.id.clone()),
                                    row.path_label.clone(),
                                    Some(dir.display().to_string())));
                            self.top_tab = 0;
                            self.notice = format!("Attaching {} to {}...",
                                row.rel, agent.name);
                        }
                        if ui.button("Preview").clicked() {
                            self.file_selected = Some((
                                agent.id.clone(), dir_key.clone(),
                                row.path_label.clone()));
                        }
                    });
                });
                ui.separator();
            }
        });
        if indices.len() > total_rows {
            ui.colored_label(MUTED, format!(
                "Showing {total_rows} of {} matching files. Show more is above the list.",
                indices.len()));
        }
        // Preview panel (regression): image thumbnail or bounded
        // text with syntax colors for code files; binary says
        // so plainly. Cached by path+mtime+len.
        if let Some((path, rel, badge, size_label, date_label,
                     modified, len)) = selected_row {
            ui.separator();
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2((ui.available_width() - 300.0).max(80.0), 22.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(egui::Label::new(egui::RichText::new(
                            format!("{badge}  {rel}")).strong())
                            .truncate()).on_hover_text(&rel);
                    });
                ui.colored_label(MUTED,
                    format!("{size_label} \u{b7} {date_label}"));
                ui.with_layout(egui::Layout::right_to_left(
                    egui::Align::Center), |ui| {
                    if ui.button("Close preview").clicked() {
                        self.file_selected = None;
                    }
                    if ui.button("Attach").clicked() {
                        self.pending_attach.push((Some(agent.id.clone()),
                            path.display().to_string(),
                            Some(dir.display().to_string())));
                        self.top_tab = 0;
                        self.notice = format!(
                            "Attaching {rel} to {}...", agent.name);
                    }
                });
            });
            // SVG badge is IMG but no decoder renders it;
            // it is text, so preview it as text (audit).
            let is_image = matches!(badge, "IMG")
                && path.extension().map(|e| e.to_string_lossy()
                    .to_lowercase()).unwrap_or_default() != "svg";
            if is_image {
                // Separate key from history thumbs (audit):
                // history caches 240px / None outside
                // attachments; preview wants 640px and must
                // refresh when the file changes.
                let key = format!("preview:{}:{:?}:{}",
                    path.display(), modified, len);
                // Decode on a worker (regression): sync decode
                // froze the click frame on a big photo.
                if let Some(rx) = &self.preview_img_rx {
                    match rx.try_recv() {
                        Ok((k, color)) => {
                            self.preview_img_rx = None;
                            if self.preview_img_inflight.as_deref()
                                == Some(k.as_str()) {
                                self.preview_img_inflight = None;
                                // Evict preview thumbs only, not
                                // history thumbs (audit).
                                if self.hist_thumbs.len() > 128 {
                                    self.hist_thumbs.retain(|kk, _|
                                        !kk.starts_with("preview:"));
                                }
                                let tex = color.map(|c| ui.ctx()
                                    .load_texture(k.clone(), c,
                                        Default::default()));
                                self.hist_thumbs.insert(k, tex);
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            self.preview_img_rx = None;
                            if let Some(k) =
                                self.preview_img_inflight.take() {
                                self.hist_thumbs.insert(k, None);
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            ui.ctx().request_repaint_after(
                                Duration::from_millis(100));
                        }
                    }
                }
                // Supersede (regression): a different selection
                // starts now; the old worker's receiver is
                // dropped and its result discarded. Slot cap
                // keeps rapid clicking bounded; when full we
                // repaint-poll until a worker actually ends.
                if !self.hist_thumbs.contains_key(&key)
                    && self.preview_img_inflight.as_deref()
                        != Some(key.as_str()) {
                    if preview_worker_slot(&self.preview_active_workers) {
                        let (tx, rx) = channel();
                        self.preview_img_rx = Some(rx);
                        self.preview_img_inflight = Some(key.clone());
                        let p = path.clone();
                        let k = key.clone();
                        let active = self.preview_active_workers.clone();
                        let spawned = std::thread::Builder::new()
                            .name("preview-img".into())
                            .spawn(move || {
                                let color = decode_thumb(&p, 640);
                                active.fetch_sub(1,
                                    std::sync::atomic::Ordering::SeqCst);
                                let _ = tx.send((k, color));
                            });
                        if spawned.is_err() {
                            self.preview_active_workers.fetch_sub(1,
                                std::sync::atomic::Ordering::SeqCst);
                            self.preview_img_rx = None;
                            self.preview_img_inflight = None;
                            self.hist_thumbs.insert(key.clone(), None);
                        }
                    }
                    ui.ctx().request_repaint_after(
                        Duration::from_millis(100));
                }
                match self.hist_thumbs.get(&key) {
                    Some(Some(tex)) => {
                        let size = tex.size_vec2();
                        let max_h = (preview_h - 55.0).clamp(60.0, 170.0);
                        let scale = (ui.available_width() / size.x)
                            .min(max_h / size.y).min(1.0);
                        ui.image((tex.id(), size * scale));
                    }
                    Some(None) => {
                        ui.colored_label(MUTED,
                            "Image preview unavailable (format not previewable, too large, or undecodable).");
                    }
                    None => {
                        ui.colored_label(MUTED, "Loading preview...");
                    }
                }
            } else {
                let key = path.display().to_string();
                // Read on a worker too (regression): 64 KB is
                // small locally, a network workspace is not.
                if let Some(rx) = &self.preview_text_rx {
                    match rx.try_recv() {
                        Ok((k, m, l, text)) => {
                            self.preview_text_rx = None;
                            // Inflight key is path:mtime:len
                            // (regression supersede), result key
                            // is the path.
                            if self.preview_text_inflight.as_deref()
                                .map(|w| w.starts_with(&format!("{k}:")))
                                .unwrap_or(false) {
                                self.preview_text_inflight = None;
                                self.file_preview_cache = Some((
                                    k, m, l, std::rc::Rc::new(text)));
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            self.preview_text_rx = None;
                            self.preview_text_inflight = None;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            ui.ctx().request_repaint_after(
                                Duration::from_millis(100));
                        }
                    }
                }
                let fresh = self.file_preview_cache.as_ref()
                    .map(|(p, m, l, _)| p == &key && *m == modified
                        && *l == len).unwrap_or(false);
                // Supersede like the image path (regression),
                // keyed by path+mtime+len so an edit during a
                // hung read also starts a fresh preview.
                let want = format!("{key}:{:?}:{len}", modified);
                if !fresh
                    && self.preview_text_inflight.as_deref()
                        != Some(want.as_str()) {
                    if preview_worker_slot(&self.preview_active_workers) {
                        let (tx, rx) = channel();
                        self.preview_text_rx = Some(rx);
                        self.preview_text_inflight = Some(want);
                        let p = path.clone();
                        let k = key.clone();
                        let active = self.preview_active_workers.clone();
                        let spawned = std::thread::Builder::new()
                            .name("preview-text".into())
                            .spawn(move || {
                                let text = file_preview_text(&p);
                                active.fetch_sub(1,
                                    std::sync::atomic::Ordering::SeqCst);
                                let _ = tx.send((k, modified, len, text));
                            });
                        if spawned.is_err() {
                            self.preview_active_workers.fetch_sub(1,
                                std::sync::atomic::Ordering::SeqCst);
                            self.preview_text_rx = None;
                            self.preview_text_inflight = None;
                            self.file_preview_cache = Some((
                                key.clone(), modified, len,
                                std::rc::Rc::new(None)));
                        }
                    }
                    ui.ctx().request_repaint_after(
                        Duration::from_millis(100));
                }
                if !fresh {
                    ui.colored_label(MUTED, "Loading preview...");
                }
                let preview = if fresh {
                    self.file_preview_cache.as_ref()
                        .map(|(_, _, _, v)| v.clone())
                        .unwrap_or_default()
                } else {
                    std::rc::Rc::new(None)
                };
                if fresh { egui::ScrollArea::vertical().id_salt("file-preview")
                    .auto_shrink([false, false]).max_height((preview_h - 55.0).max(60.0))
                    .show(ui, |ui| {
                        match &*preview {
                            Some((text, truncated)) if !text.is_empty() => {
                                let lang = path.extension()
                                    .map(|e| e.to_string_lossy()
                                        .to_lowercase())
                                    .unwrap_or_default();
                                ui.add(egui::Label::new(
                                    code_job(text, &lang, ""))
                                    .wrap().selectable(true));
                                if *truncated {
                                    ui.colored_label(MUTED,
                                        "Preview shows the first part only.");
                                }
                            }
                            Some(_) => {
                                ui.colored_label(MUTED, "Empty file.");
                            }
                            None => {
                                ui.colored_label(MUTED,
                                    "No text preview for this file (binary or unreadable). Attach it to let the agent read it.");
                            }
                        }
                    }); }
            }
        }
    }

    fn wizard(&mut self, ctx: &egui::Context) {
        // Three steps max: 1 name+avatar, 2 harness, 3 create.
        // Real modal (regression): backdrop blocks the chat behind
        // it, like Settings. First run has no agent to fall
        // back to, so backdrop/Esc/Close do not dismiss it then.
        let mut open = true;
        let modal = egui::Modal::new(
            egui::Id::new("new-agent-wizard")).show(ctx, |ui| {
                ui.set_width(modal_width(ctx.content_rect().width(), 520.0));
                ui.horizontal(|ui| {
                    ui.heading(format!(
                        "New agent  ({}/3)", self.wiz_step + 1));
                    if !self.agents.is_empty() {
                        ui.with_layout(
                            egui::Layout::right_to_left(
                                egui::Align::Center), |ui| {
                            if ui.button("Close").clicked() {
                                open = false;
                            }
                        });
                    }
                });
                if !self.notice.is_empty() {
                    notice_label(ui, &self.notice);
                }
                if self.agents.is_empty() {
                    ui.colored_label(MUTED,
                        "Create your first agent to continue.");
                }
                // Body scrolls (regression): at zoom 1.5 the
                // harness list / avatar grid overflowed the
                // 485 pt-tall screen and Next/Create fell off.
                egui::ScrollArea::vertical()
                    .id_salt("wizard-body")
                    .max_height(modal_body_height(
                        ctx.content_rect().height(), 170.0, 560.0))
                    .show(ui, |ui| {
                match self.wiz_step {
                    0 => {
                        ui.heading("Name your agent");
                        ui.add(egui::TextEdit::singleline(&mut self.wiz_name)
                            .hint_text("Scout")
                            .desired_width(320.0_f32.min(ui.available_width())));
                        ui.add_space(8.0);
                        ui.label("Pick an avatar");
                        ui.horizontal_wrapped(|ui| {
                            for i in 0..7u8 {
                                let selected = i == self.wiz_avatar;
                                ui.vertical(|ui| {
                                    if let Some(tex) = &self.avatar_tex[i as usize] {
                                        let img = egui::Image::new((tex.id(), egui::vec2(56.0, 56.0)))
                                            .corner_radius(8.0)
                                            .sense(egui::Sense::click());
                                        if ui.add(img).clicked() {
                                            self.wiz_avatar = i;
                                        }
                                    } else {
                                        self.avatar_image(ui, i, 56.0);
                                    }
                                    if ui.selectable_label(selected, if selected { "picked" } else { "pick" }).clicked() {
                                        self.wiz_avatar = i;
                                    }
                                });
                            }
                        });
                        ui.add_space(8.0);
                        if ui.add_enabled(!self.wiz_name.trim().is_empty(), egui::Button::new("Next")).clicked() {
                            self.wiz_step = 1;
                        }
                    }
                    1 => {
                        ui.heading("How does it think?");
                        ui.colored_label(MUTED, "Embedded core is free. Others use their own login.");
                        for status in self.harness_statuses_cached() {
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut self.wiz_harness, status.def.id.to_string(), status.def.label);
                                if status.resolved.is_some() {
                                    ui.colored_label(BLUE, "ready");
                                } else if ui.button("Install").clicked() {
                                    self.install_click(status.def.clone());
                                }
                            });
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Back").clicked() { self.wiz_step = 0; }
                            if ui.button("Next").clicked() { self.wiz_step = 2; }
                        });
                    }
                    _ => {
                        ui.heading("Ready?");
                        ui.horizontal(|ui| {
                            self.avatar_image(ui, self.wiz_avatar, 56.0);
                            ui.vertical(|ui| {
                                ui.strong(self.wiz_name.trim());
                                ui.colored_label(MUTED, &self.wiz_harness);
                                if self.harness_statuses_cached().iter()
                                    .find(|st| st.def.id == self.wiz_harness)
                                    .map(|st| st.resolved.is_none()).unwrap_or(false) {
                                    ui.colored_label(RED, "This harness is not installed yet. Install it in Settings after creating, or go Back and pick Embedded.");
                                }
                                if !self.wiz_workspace.trim().is_empty() {
                                    ui.colored_label(MUTED, format!("Workspace: {}", self.wiz_workspace.trim()));
                                }
                            });
                        });
                        ui.label("Shared workspace folder (optional)");
                        ui.text_edit_singleline(&mut self.wiz_workspace);
                        ui.horizontal(|ui| {
                            if ui.button("Back").clicked() { self.wiz_step = 1; }
                            if ui.button("Create agent").clicked() {
                                let def = harness::find(&self.wiz_harness);
                                let model = def.map(|d| d.default_model).unwrap_or("");
                                let workspace = if self.wiz_workspace.trim().is_empty() { None } else { Some(self.wiz_workspace.trim().to_string()) };
                                match self.store.create_agent(self.wiz_name.trim(), self.wiz_avatar, &self.wiz_harness.clone(), model, workspace) {
                                    Ok(agent) => {
                                        self.refresh_agents();
                                        let pos = self.agents.iter().position(|a| a.id == agent.id).unwrap_or(0);
                                        // select_agent stashes the outgoing
                                        // draft itself; forcing MAX first
                                        // orphaned it into the new agent.
                                        if pos == self.selected {
                                            self.input.clear();
                                            self.attachments.clear();
                                            self.attachment_sources.clear();
                                            self.thumbs.clear();
                                        } else {
                                            self.select_agent(pos);
                                        }
                                        self.show_wizard = false;
                                        self.wiz_name.clear();
                                        self.wiz_step = 0;
                                        self.wiz_avatar = self.next_unused_avatar();
                                    }
                                    Err(e) => self.notice = format!("Could not create agent: {e}"),
                                }
                            }
                        });
                    }
                }
                    });
            });
        if modal.should_close() && !self.agents.is_empty() {
            open = false;
        }
        if !open && !self.agents.is_empty() {
            self.show_wizard = false;
        }
    }

    fn team_panel(&mut self, ctx: &egui::Context) {
        // Real modal (regression), same as Settings/Wizard: the
        // chat behind it is not clickable while it is open.
        // Every tab derives from one cached event-log parse.
        // Bound to the agent it was opened for: if selection
        // moved under it (takeover auto-switch, external
        // delete), close instead of retargeting inbox/routine/
        // deliver to whoever is selected now. Demo-env open
        // adopts the current agent.
        match &self.team_agent_id {
            None => {
                self.team_agent_id =
                    self.current().map(|a| a.id.clone());
                self.team_draft_switch(self.team_agent_id.clone());
            }
            Some(id) if self.current().map(|a| a.id.as_str())
                != Some(id.as_str()) => {
                // Stash this agent's buffers before closing so
                // they cannot retarget to the next agent.
                let bound = self.team_agent_id.clone();
                self.team_draft_switch(bound);
                if let Some(old) = self.team_draft_agent_id.take() {
                    let snap = self.team_draft_snapshot();
                    self.team_drafts.insert(old, snap);
                    self.team_draft_restore(TeamDraft::default());
                }
                self.show_team = false;
                self.team_agent_id = None;
                self.notice =
                    "Team closed: the selected agent changed.".into();
                return;
            }
            _ => {}
        }
        let mut open = true;
        let events = self.team_events();
        let modal = egui::Modal::new(
            egui::Id::new("team-panel-modal")).show(ctx, |ui| {
                ui.set_width(modal_width(ctx.content_rect().width(), 520.0));
                ui.horizontal(|ui| {
                    ui.heading("Team");
                    ui.with_layout(
                        egui::Layout::right_to_left(
                            egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            open = false;
                        }
                    });
                });
                ui.colored_label(MUTED,
                    "Mailbox, channels, routines, workflows");
                if !self.notice.is_empty() {
                    notice_label(ui, &self.notice);
                }
                ui.horizontal(|ui| {
                    for (i, label) in ["Mailbox", "Channels", "Routines", "Workflows"].iter().enumerate() {
                        if ui.selectable_label(self.team_tab == i, *label).clicked() {
                            self.team_tab = i;
                        }
                    }
                });
                ui.separator();
                // Long workflow/inbox lists scroll inside the window
                // instead of growing it past a 728px screen.
                egui::ScrollArea::vertical()
                    .id_salt(("team", self.team_tab))
                    .max_height(modal_body_height(ctx.content_rect().height(), 180.0, 540.0))
                    .show(ui, |ui| {
                match self.team_tab {
                    0 => {
                        if let Some(a) = self.current().cloned() {
                            ui.strong(format!("Inbox for {}", a.name));
                            let inbox = mailbox::inbox_from(&events, &a.id);
                            if inbox.is_empty() {
                                ui.colored_label(MUTED, "No unread mail.");
                            }
                            for ev in inbox {
                                ui.horizontal(|ui| {
                                    ui.label(format!("{}: {}",
                                        self.sender_label(&ev.from), ev.text));
                                    if ui.button("Ack").clicked() {
                                        // Surface ack failure (loop
                                        // 50): a damaged log used
                                        // to look like a dead button.
                                        if let Err(e) = mailbox::ack(&self.store, &a.id, ev.id) {
                                            self.notice = format!("Could not ack: {e}");
                                        }
                                        self.team_events_cache = None;
                                    }
                                });
                            }
                        }
                        ui.separator();
                        ui.label("Send to agent");
                        // Picker stores the id, so duplicate names
                        // are unambiguous (regression); free text below
                        // still accepts a name or id.
                        let picked = self.agents.iter()
                            .find(|a| a.id == self.mail_to)
                            .map(|a| format!("{} ({})", a.name, a.id))
                            .unwrap_or_else(|| "Pick agent...".into());
                        egui::ComboBox::from_id_salt("mail-to-picker")
                            .selected_text(picked)
                            .show_ui(ui, |ui| {
                                for a in self.agents.clone() {
                                    if ui.selectable_label(self.mail_to == a.id,
                                        format!("{} ({})", a.name, a.id)).clicked() {
                                        self.mail_to = a.id.clone();
                                    }
                                }
                            });
                        ui.text_edit_singleline(&mut self.mail_to);
                        ui.label("Message");
                        ui.text_edit_singleline(&mut self.mail_text);
                        if ui.button("Deliver").clicked() {
                            let from = self.current().map(|a| a.id.clone()).unwrap_or_else(|| "owner".into());
                            let to = self.store.resolve_agent(self.mail_to.trim()).map(|a| a.id);
                            match to {
                                Err(e) => self.notice = e,
                                Ok(to) => match mailbox::deliver(&self.store, &from, &to, &self.mail_text.clone()) {
                                    Ok(_) => { self.notice = "Mail delivered. Recipient wakes while this app, serve, or background runs and is idle.".into(); self.mail_text.clear(); self.team_events_cache = None; }
                                    Err(e) => self.notice = format!("Could not deliver: {e}"),
                                },
                            }
                        }
                    }
                    1 => {
                        ui.horizontal(|ui| {
                            ui.label("Channel");
                            ui.text_edit_singleline(&mut self.channel_name);
                        });
                        let posts = mailbox::channel_read_from(
                            &events, &self.channel_name.clone());
                        if posts.len() > 100 {
                            ui.colored_label(MUTED, format!(
                                "Showing the last 100 of {} posts.",
                                posts.len()));
                        }
                        egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                            for ev in posts.iter()
                                .skip(posts.len().saturating_sub(100)) {
                                ui.label(format!("{}: {}",
                                    self.sender_label(&ev.from), ev.text));
                            }
                        });
                        ui.text_edit_singleline(&mut self.channel_text);
                        if ui.button("Post").clicked() {
                            let from = self.current().map(|a| a.id.clone()).unwrap_or_else(|| "owner".into());
                            match mailbox::channel_post_waking(&self.store, &from, &self.channel_name.clone(), &self.channel_text.clone()) {
                                Ok((_, waking)) => {
                                    self.notice = format!("Posted. Waking {} other agent(s).", waking.len());
                                    self.channel_text.clear();
                                    self.team_events_cache = None;
                                }
                                Err(e) => self.notice = format!("Could not post: {e}"),
                            }
                        }
                    }
                    2 => {
                        for r in mailbox::routines_from(&events) {
                            ui.horizontal(|ui| {
                                ui.label(format!("#{} {} every {}m: {}", r.id,
                                    self.sender_label(&r.to),
                                    r.every_minutes, r.text));
                                if ui.button("Delete").clicked() {
                                    match mailbox::routine_delete(&self.store, r.id) {
                                        Ok(()) => { self.notice = "Routine deleted.".into(); self.team_events_cache = None; }
                                        Err(e) => self.notice = format!("Could not delete routine: {e}"),
                                    }
                                }
                            });
                        }
                        ui.separator();
                        ui.label("Routine for current agent, every N minutes (auto-fires while app runs)");
                        ui.colored_label(MUTED, "Background turns never pop a permission modal: tools needing permission are declined and reported.");
                        ui.horizontal(|ui| {
                            ui.text_edit_singleline(&mut self.routine_minutes);
                            ui.text_edit_singleline(&mut self.routine_text);
                        });
                        if ui.button("Add routine").clicked() {
                            if let Some(a) = self.current().cloned() {
                                let every: u64 = match self.routine_minutes.trim().parse::<u64>() {
                                    Ok(n) if n > 0 => n,
                                    _ => { self.notice = "Routine minutes must be a number above 0.".into(); 0 }
                                };
                                if every == 0 { return; }
                                match mailbox::routine_create(&self.store, &a.id, &self.routine_text.clone(), every) {
                                    Ok(_) => { self.notice = "Routine added.".into(); self.routine_text.clear(); self.team_events_cache = None; }
                                    Err(e) => self.notice = format!("Could not add routine: {e}"),
                                }
                            }
                        }
                    }
                    _ => {
                        ui.strong("Workflows");
                        ui.colored_label(MUTED, "Steps run in order; each output feeds the next step. Permission-needing tools are declined (no modal) and reported.");
                        for wf in mailbox::workflows_from(&events) {
                            ui.horizontal(|ui| {
                                ui.strong(&wf.name);
                                ui.colored_label(MUTED, format!("{} steps", wf.steps.len()));
                                if ui.button("Delete").clicked() {
                                    match mailbox::workflow_delete(&self.store, &wf.name.clone()) {
                                        Ok(()) => { self.notice = "Workflow deleted.".into(); self.team_events_cache = None; }
                                        Err(e) => self.notice = format!("Could not delete workflow: {e}"),
                                    }
                                }
                                if ui.button("Run").clicked() {
                                    // Worker thread; background origin
                                    // declines permission, no modal.
                                    if self.bg_rx.is_some() {
                                        self.notice = "Something is already running in the background.".into();
                                    } else {
                                        let (tx, rx) = channel();
                                        self.bg_rx = Some(rx);
                                        let root = self.store.root.clone();
                                        let registry = self.bg_registry.clone();
                                        let event_tx = self.bg_event_tx.clone();
                                        let wf_name = wf.name.clone();
                                        self.notice = format!("Workflow {wf_name} running...");
                                        std::thread::spawn(move || {
                                            let msg = (|| -> String {
                                                let Ok(store) = Store::open(&root) else { return "Could not open store.".into() };
                                                let mut runner = |agent_id: &str, text: &str| -> Result<String, String> {
                                                    let agent = store.resolve_agent(agent_id)?;
                                                    let etx = event_tx.clone();
                                                    let aid = agent.id.clone();
                                                    let mut sink = move |ev: AgentEvent| {
                                                        let _ = etx.send((aid.clone(), ev));
                                                    };
                                                    let control = bg_register(&registry, &agent.id);
                                                    let result = run_turn_background(&store, &agent, text, &control, &mut sink);
                                                    bg_unregister(&registry, &agent.id, &control);
                                                    result
                                                };
                                                match mailbox::workflow_run(&store, &wf_name, &mut runner) {
                                                    Ok(out) => format!("Workflow {wf_name} ran {} steps.", out.len()),
                                                    Err(e) => e,
                                                }
                                            })();
                                            let _ = tx.send(msg);
                                        });
                                    }
                                }
                            });
                            for (i, step) in wf.steps.iter().enumerate() {
                                ui.colored_label(MUTED, format!("{}. {}: {}", i + 1,
                                    self.sender_label(&step.agent), step.prompt));
                            }
                            // Last 4 runs straight off the log,
                            // no clone of every run per frame.
                            let recent: Vec<&mailbox::Event> = events.iter()
                                .rev()
                                .filter(|e| (e.kind == "workflow_run"
                                    || e.kind == "workflow_step")
                                    && e.to == wf.name)
                                .take(4).collect();
                            for ev in recent.iter().rev() {
                                ui.colored_label(MUTED, format!("[{}] {}", ev.kind, ev.text));
                            }
                            ui.separator();
                        }
                        ui.label("New workflow name");
                        ui.add(egui::TextEdit::singleline(&mut self.wf_name).hint_text("hunt-flow").desired_width(380.0_f32.min(ui.available_width())));
                        ui.label("Steps, one per line: agent: prompt");
                        ui.add(egui::TextEdit::multiline(&mut self.wf_steps).hint_text("Recon: recon target").desired_rows(4).desired_width(380.0_f32.min(ui.available_width())));
                        if ui.button("Create workflow").clicked() {
                            // Resolve every step now (regression):
                            // typo/duplicate name fails at create,
                            // stored step is the canonical id.
                            let mut steps: Vec<mailbox::WorkflowStep> = Vec::new();
                            let mut step_err = String::new();
                            for l in self.wf_steps.lines().filter(|l| !l.trim().is_empty()) {
                                match l.split_once(':') {
                                    Some((a, t)) if !a.trim().is_empty() && !t.trim().is_empty() => {
                                        match self.store.resolve_agent(a.trim()) {
                                            Ok(agent) => steps.push(mailbox::WorkflowStep {
                                                agent: agent.id, prompt: t.trim().to_string() }),
                                            Err(e) => { step_err = e; break; }
                                        }
                                    }
                                    _ => { step_err = format!("Step must be 'agent: prompt', got '{l}'"); break; }
                                }
                            }
                            if !step_err.is_empty() {
                                self.notice = step_err;
                            } else if self.wf_name.trim().is_empty() || steps.is_empty() {
                                self.notice = "Workflow needs a name and at least one 'agent: prompt' step.".into();
                            } else {
                                match mailbox::workflow_create(&self.store, &self.wf_name.clone(), steps) {
                                    Ok(_) => { self.notice = "Workflow created.".into(); self.wf_name.clear(); self.wf_steps.clear(); self.team_events_cache = None; }
                                    Err(e) => self.notice = format!("Could not create workflow: {e}"),
                                }
                            }
                        }
                    }
                }
                    });
            });
        if modal.should_close() {
            open = false;
        }
        if !open {
            // Keep buffers bound to this agent (draft_agent_id
            // stays), so reopening for another agent swaps.
            self.show_team = false;
            self.team_agent_id = None;
        }
    }

    /// Wait-for-person modal: the agent turn is blocked behind this
    /// until Approve/Deny. Closing without a choice is impossible;
    /// Deny is always one click and timeout declines.
    /// Owner confirm for remote input: the paired viewer can only
    /// ask; Approve/Reject here (or `remote approve <id>`) decides.
    /// Execution runs on a worker (driver may block), claimed once
    /// in extras so a double click cannot fire typed text twice.
    fn remote_modal(&mut self, ctx: &egui::Context) {
        if self.remote_pending.is_empty() { return; }
        let mut decision: Option<(String, bool)> = None;
        egui::Modal::new(egui::Id::new("remote-input-modal")).show(ctx, |ui| {
            ui.set_width(modal_width(ctx.content_rect().width(), 460.0));
            ui.heading("Remote input waiting for you");
            if !self.notice.is_empty() {
                notice_label(ui, &self.notice);
            }
            ui.colored_label(MUTED,
                "The paired viewer asked for this. Nothing runs until you approve. Requests expire in 10 minutes.");
            ui.add_space(8.0);
            // Pending list scrolls (regression): up to 20 queued
            // requests overflowed the modal at any zoom, and
            // the later Approve/Reject buttons were unreachable.
            egui::ScrollArea::vertical()
                .id_salt("remote-pending")
                .max_height(modal_body_height(
                    ctx.content_rect().height(), 190.0, 480.0))
                .show(ui, |ui| {
            for p in &self.remote_pending {
                ui.label(&p.preview);
                ui.horizontal(|ui| {
                    ui.strong(&p.label);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let busy = self.remote_rx.is_some();
                        if ui.add_enabled(!busy, egui::Button::new(
                            egui::RichText::new("Reject").color(RED))).clicked() {
                            decision = Some((p.id.clone(), false));
                        }
                        if ui.add_enabled(!busy, egui::Button::new(
                            egui::RichText::new("Approve").color(egui::Color32::WHITE))
                            .fill(BLUE)).clicked() {
                            decision = Some((p.id.clone(), true));
                        }
                    });
                });
                ui.separator();
            }
                });
            if self.remote_rx.is_some() {
                ui.colored_label(MUTED, "Working...");
            }
        });
        if let Some((id, approve)) = decision {
            let (tx, rx) = channel();
            self.remote_rx = Some(rx);
            let root = self.store.root.clone();
            std::thread::spawn(move || {
                let msg = match Store::open(&root) {
                    Ok(store) => match extras::remote_input_decide(&store, &id, approve) {
                        Ok(out) => format!("Remote input: {out}"),
                        Err(e) => e,
                    },
                    Err(e) => format!("Could not open data folder: {e}"),
                };
                let _ = tx.send(msg);
            });
        }
    }

    fn permission_modal(&mut self, ctx: &egui::Context) {
        let queue = self.permission_queue();
        let Some((owner_id, req_id, req)) = queue.first().cloned() else { return };
        let control = self.control_for(&owner_id);
        let mut decision: Option<Option<String>> = None;
        egui::Modal::new(egui::Id::new("permission-modal")).show(ctx, |ui| {
            ui.set_width(modal_width(ctx.content_rect().width(), 460.0));
            let who = self.agents.iter().find(|a| a.id == owner_id)
                .map(|a| a.name.clone())
                .unwrap_or_else(|| "Agent".into());
            ui.heading(format!("{who} is waiting for you"));
            if !self.notice.is_empty() {
                notice_label(ui, &self.notice);
            }
            if queue.len() > 1 {
                ui.colored_label(RED, format!(
                    "Permission 1 of {} waiting. Behind this one: {}",
                    queue.len(),
                    queue[1..].iter().take(3).map(|(oid, _, r)| {
                        let name = self.agents.iter().find(|a| &a.id == oid)
                            .map(|a| a.name.clone()).unwrap_or_else(|| "Agent".into());
                        format!("{name}: {}", r.title)
                    }).collect::<Vec<_>>().join("  |  ")
                    + &if queue.len() > 4 { format!("  |  +{} more", queue.len() - 4) } else { String::new() }));
            }
            ui.add_space(4.0);
            ui.strong(format!("Allow {}?", req.title));
            if !req.diff.is_empty() && req.detail.lines().count() > 1 {
                // Target/kind stay visible beside the diff: a diff
                // for file A must not silently approve file B.
                let head: String = req.detail.chars().take(240).collect();
                ui.colored_label(MUTED, head);
            }
            if !req.diff.is_empty() {
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(248, 250, 252))
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        egui::ScrollArea::both().max_height(modal_body_height(ctx.content_rect().height(), 300.0, 220.0)).show(ui, |ui| {
                            for line in req.diff.lines() {
                                let color = if line.starts_with('+') && !line.starts_with("+++") {
                                    egui::Color32::from_rgb(22, 128, 57)
                                } else if line.starts_with('-') && !line.starts_with("---") {
                                    RED
                                } else { MUTED };
                                ui.add(egui::Label::new(
                                    egui::RichText::new(line).monospace().color(color))
                                    .wrap_mode(egui::TextWrapMode::Extend));
                            }
                        });
                    });
            }
            if !req.detail.is_empty() && req.diff.is_empty() {
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(241, 245, 249))
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        // Long raw input scrolls; the decision
                        // buttons below must stay on screen.
                        egui::ScrollArea::both()
                            .max_height(modal_body_height(ctx.content_rect().height(), 300.0, 220.0))
                            .show(ui, |ui| {
                                ui.monospace(&req.detail);
                            });
                    });
            }
            ui.add_space(8.0);
            ui.colored_label(MUTED, "Nothing runs until you choose. No answer in 5 minutes declines.");
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                for opt in &req.options {
                    let allow = opt.kind.starts_with("allow");
                    let btn = egui::Button::new(
                        egui::RichText::new(&opt.name)
                            .color(if opt.kind == "allow_once" { egui::Color32::WHITE } else if allow { BLUE } else { RED }),
                    )
                    .fill(if opt.kind == "allow_once" { BLUE } else if allow { egui::Color32::from_rgb(219,231,252) } else { egui::Color32::from_rgb(254, 226, 226) })
                    .corner_radius(10.0);
                    if ui.add(btn).clicked() {
                        decision = Some(Some(opt.option_id.clone()));
                    }
                }
                if req.reject_option().is_none()
                    && ui.button("Deny").clicked() {
                    decision = Some(None);
                }
                // Deny lets the agent continue other work; Stop
                // ends the whole turn from inside the modal.
                if ui.button("Stop turn").clicked() {
                    control.request_stop();
                    decision = Some(None);
                }
            });
        });
        if let Some(choice) = decision {
            let label = choice.as_ref()
                .and_then(|oid| req.options.iter().find(|o| &o.option_id == oid))
                .map(|o| o.name.clone())
                .unwrap_or_else(|| "Denied".into());
            if control.decide_permission(req_id, choice) {
                self.notice = format!("Permission decided by you: {label}");
            } else {
                self.notice = "That permission already timed out and was declined.".into();
            }
        }
    }

    fn settings(&mut self, ctx: &egui::Context) {
        let Some(mut agent) = self.current().cloned() else {
            self.show_settings = false;
            self.settings_agent_id = None;
            return;
        };
        match &self.settings_agent_id {
            // Demo-env open has no recorded target yet: adopt.
            None => self.settings_agent_id = Some(agent.id.clone()),
            Some(id) if *id != agent.id => {
                // Target moved under the modal (takeover switch,
                // external delete): close instead of editing or
                // deleting whoever is selected now.
                self.show_settings = false;
                self.settings_agent_id = None;
                self.confirm_delete = false;
                self.delete_purge = false;
                self.settings_name_draft = None;
                return;
            }
            _ => {}
        }
        // Snapshot this frame started from: saving applies
        // only the diff onto the fresh roster record, so a
        // CLI opt-out meanwhile is never resurrected by an
        // unrelated settings edit (regression).
        let original = agent.clone();
        let mut open = true;
        let mut changed = false;
        if self.settings_name_draft.as_ref().map(|(id, _)| id.as_str())
            != Some(agent.id.as_str())
        {
            self.settings_name_draft = Some((agent.id.clone(), agent.name.clone()));
        }
        let screen = ctx.content_rect();
        // Real modal, centered and height-capped: the old floating
        // Window overlapped the chat header and kept a tall empty body.
        let modal = egui::Modal::new(egui::Id::new("agent-settings-modal")).show(ctx, |ui| {
              ui.set_width(modal_width(screen.width(), 560.0));
              ui.horizontal(|ui| {
                  ui.add(egui::Label::new(egui::RichText::new(format!("Agent settings: {}", agent.name)).heading()).truncate()).on_hover_text(&agent.name);
                  ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                      if ui.button("Close").clicked() { open = false; }
                  });
              });
              if !self.notice.is_empty() {
                  notice_label(ui, &self.notice);
              }
              ui.horizontal(|ui| {
                  for (i, label) in ["Agent", "Harness & Model", "Plugins", "Danger"].iter().enumerate() {
                      if ui.selectable_label(self.settings_tab == i, *label).clicked() {
                          self.settings_tab = i;
                      }
                  }
              });
              ui.separator();
              egui::ScrollArea::vertical().id_salt(("settings", self.settings_tab)).max_height(modal_body_height(screen.height(), 160.0, 520.0)).show(ui, |ui| {
               if self.settings_tab == 0 {
                ui.label("Name");
                // Draft survives frames: clearing to retype no
                // longer snaps back to the stored name.
                let mut name_text = self.settings_name_draft
                    .as_ref().map(|(_, t)| t.clone()).unwrap_or_default();
                if ui.text_edit_singleline(&mut name_text).changed() {
                    self.settings_name_draft =
                        Some((agent.id.clone(), name_text.clone()));
                    if name_text.trim().is_empty() {
                        self.notice = "Agent name must not be empty; not saved.".into();
                    } else {
                        agent.name = name_text;
                        changed = true;
                    }
                }
                ui.label("Role");
                if ui.text_edit_singleline(&mut agent.role).changed() { changed = true; }
                ui.label("Workspace folder (empty = this agent's own folder)");
                let mut ws_text = agent.workspace.clone().unwrap_or_default();
                if ui.add(egui::TextEdit::singleline(&mut ws_text).hint_text("C:\\path\\to\\folder").desired_width(500.0_f32.min(ui.available_width()))).changed() {
                    agent.workspace = if ws_text.trim().is_empty() {
                        None
                    } else {
                        Some(ws_text)
                    };
                    changed = true;
                }
                if let Some(ws) = agent.workspace.clone() {
                    if !self.workspace_is_dir_cached(&agent.id, &ws) {
                        ui.colored_label(RED, "That folder does not exist. Fix the path or clear it; turns will fail until then.");
                    }
                }
                if ui.checkbox(&mut agent.pinned, "Pinned").changed() { changed = true; }
                ui.separator();
                ui.label("Skills for this agent");
                let agent_dir = self.store.agent_dir(&agent.id);
                for (name, scope) in
                    self.skills_cached(&agent.id, &agent_dir) {
                    ui.colored_label(MUTED, format!("{name} ({})", scope.label()));
                }
                ui.colored_label(MUTED, "A skill in this agent's own folder shadows the shared one, for this agent only.");
                if ui.button("Open this agent's skills folder").clicked() {
                    self.skills_cache = None;
                    let dir = agent_dir.join("skills");
                    let _ = std::fs::create_dir_all(&dir);
                    let opener = if cfg!(windows) { "explorer" }
                        else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
                    let mut opener_cmd = std::process::Command::new(opener);
                    ineedspace::harness::clean_env(&mut opener_cmd);
                    match ineedspace::child::no_window(
                        opener_cmd.arg(&dir)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null()))
                        .spawn() {
                        Ok(_) => self.notice = format!("Skills: {}", dir.display()),
                        Err(e) => self.notice = format!("Could not open {}: {e}", dir.display()),
                    }
                }
                ui.label("Avatar");
                ui.horizontal_wrapped(|ui| {
                    for i in 0..7u8 {
                        ui.vertical(|ui| {
                            // Image itself clickable, like the wizard.
                            if let Some(tex) = &self.avatar_tex[i as usize] {
                                let img = egui::Image::new((tex.id(), egui::vec2(48.0, 48.0)))
                                    .corner_radius(8.0)
                                    .sense(egui::Sense::click());
                                if ui.add(img).clicked() {
                                    agent.avatar = i;
                                    changed = true;
                                }
                            } else {
                                self.avatar_image(ui, i, 48.0);
                            }
                            if ui.selectable_label(agent.avatar == i, "use").clicked() {
                                agent.avatar = i;
                                changed = true;
                            }
                        });
                    }
                });
               }
               if self.settings_tab == 1 {
                ui.label("Harness (chat, memory and avatar stay)");
                for status in self.harness_statuses_cached() {
                    ui.horizontal(|ui| {
                        if ui
                            .radio_value(
                                &mut agent.harness,
                                status.def.id.to_string(),
                                status.def.label,
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        if status.resolved.is_none() && ui.button("Install").clicked() {
                            self.install_click(status.def.clone());
                        }
                    });
                }
                if let Some(e) = self.custom_harness_error_cached() {
                    ui.colored_label(RED, e);
                }
                for (ch, found) in self.custom_harnesses_cached() {
                    ui.horizontal(|ui| {
                        if ui.radio_value(&mut agent.harness, ch.id.clone(), format!("{} (custom ACP)", ch.label)).changed() {
                            changed = true;
                        }
                        if !found {
                            ui.colored_label(RED, "not found");
                        }
                    });
                }
                ui.separator();
                ui.label("Add custom ACP harness (name + command, e.g. my-cli acp)");
                ui.text_edit_singleline(&mut self.custom_label);
                ui.text_edit_singleline(&mut self.custom_cmd);
                if ui.button("Add custom harness").clicked() {
                    match harness::add_custom_harness(&self.store.root, &self.custom_label.clone(), &self.custom_cmd.clone()) {
                        Ok(h) => { self.notice = format!("Custom harness {} added.", h.label); self.custom_label.clear(); self.custom_cmd.clear(); self.harness_cache = None; }
                        Err(e) => self.notice = e,
                    }
                }
                ui.separator();
                ui.label("Model");
                if ui.text_edit_singleline(&mut agent.model).changed() {
                    changed = true;
                }
                if agent.harness == "embedded" {
                    for model in harness::free_models() {
                        if ui.selectable_label(agent.model == model, model).clicked() {
                            agent.model = model.to_string();
                            changed = true;
                        }
                    }
                } else {
                    // ACP CLIs pick their own model; offering the
                    // embedded free list here would be a fake choice.
                    ui.colored_label(MUTED, "This CLI picks its own model; change it inside that CLI. The field above is only a note for it.");
                }
                ui.separator();
                if ui.button("Mailbox / channels / routines").clicked() {
                    self.open_team();
                }
               }
               if self.settings_tab == 3 {
                // Any live turn blocks delete: routine/workflow
                // turns have no live_agent_id, so keying on it alone
                // allowed deleting an agent mid-turn.
                let control = self.control_for(&agent.id);
                if control.state() == TurnState::Running
                    || self.external_running.get(&agent.id)
                        .copied().unwrap_or(false)
                    || self.rxs.contains_key(&agent.id)
                    || control.pending_permission().is_some()
                    || control.is_paused_for(&agent.id).is_some() {
                    ui.colored_label(RED, "A turn is running or a tab is held. Wait for it to finish (or click Done on the tab) before deleting.");
                } else if ui.button("Delete agent").clicked() {
                    self.confirm_delete = true;
                }
                if self.confirm_delete {
                    ui.colored_label(
                        RED,
                        format!("Delete {} from the roster? Its data folder stays unless you tick purge.", agent.name),
                    );
                    ui.checkbox(&mut self.delete_purge, "Also delete its data folder");
                    ui.horizontal(|ui| {
                        if ui.button("Yes, delete").clicked() {
                            // Hard recheck at click time: the
                            // roster probe above is 1 s cached.
                            if turn_running_elsewhere(&self.store, &agent.id) {
                                self.notice = "That agent is running in another window. Wait for it, then delete.".into();
                                self.confirm_delete = false;
                            } else { match self.store.delete_agent(&agent.id, self.delete_purge) {
                                Ok(()) => {
                                    self.panes.remove(&agent.id);
                                    self.history_cache.remove(&agent.id);
                                    self.todo_cache.remove(&agent.id);
                                    self.voice_stash.remove(&agent.id);
                                    self.drafts.remove(&agent.id);
                                    self.team_draft_purge(&agent.id);
                                    self.pending_attach.retain(|(target, _, _)| {
                                        target.as_deref() != Some(agent.id.as_str())
                                    });
                                    self.live_texts.remove(&agent.id);
                                    self.controls.remove(&agent.id);
                                    self.settings_name_draft = None;
                                    self.refresh_agents();
                                    self.input.clear();
                                    self.attachments.clear();
                                    self.attachment_sources.clear();
                                    self.thumbs.clear();
                                    self.selected = usize::MAX;
                                    self.select_agent(0);
                                    self.confirm_delete = false;
                                    self.delete_purge = false;
                                    self.show_settings = false;
                                    self.notice = format!("{} deleted.", agent.name);
                                }
                                Err(e) => {
                                    self.notice = format!("Could not delete {}: {e}", agent.name);
                                }
                            } }
                        }
                        if ui.button("Cancel").clicked() {
                            self.confirm_delete = false;
                        }
                    });
                }
               }
               if self.settings_tab == 2 {
                // Per-agent opt-in (regression): installed is not
                // enabled. Only ticked plugins (and their env
                // secrets) reach this agent's turns.
                ui.strong(format!("Plugins for {}", agent.name));
                ui.colored_label(MUTED, "Tick only what this agent may use. The tick covers the manifest exactly as shown; editing it later turns the plugin off until you re-tick. Unticked plugins never reach its turns, secrets included.");
                if self.plugins_cache.as_ref()
                    .map(|(at, _, _)| at.elapsed() > Duration::from_secs(2))
                    .unwrap_or(true) {
                    let (ok, bad) = team::plugins(&self.store);
                    let rows = ok.into_iter()
                        .map(|pl| {
                            let hash = team::manifest_hash(&pl);
                            (pl, hash)
                        })
                        .collect();
                    self.plugins_cache =
                        Some((std::time::Instant::now(), rows, bad));
                }
                let (installed, bad_manifests) = self.plugins_cache.as_ref()
                    .map(|(_, ok, bad)| (ok.clone(), bad.clone()))
                    .unwrap_or_default();
                // Search sits above the installed list (regression
                // audit): at 1366x728 it used to start below
                // the fold. Explicit id keeps focus when rows
                // above it change after an install.
                ui.add(egui::TextEdit::singleline(&mut self.catalog_search)
                    .id(egui::Id::new("catalog-search"))
                    .hint_text("Search plugins...").desired_width(320.0_f32.min(ui.available_width())));
                if installed.is_empty() {
                    ui.colored_label(MUTED, "No plugins installed yet. Install from the catalog below; installing here enables it for this agent only.");
                }
                for (pl, hash) in &installed {
                    let consented = agent.plugin_consented(&pl.name, &hash);
                    // Ticked once, but the manifest moved (or
                    // the tick predates hash binding): shows
                    // unticked, because it grants nothing now.
                    let stale = agent.plugin_enabled(&pl.name) && !consented;
                    let mut on = consented;
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut on, &pl.name).changed() {
                            if on {
                                agent.set_plugin_consent(&pl.name, &hash);
                            } else {
                                agent.clear_plugin(&pl.name);
                            }
                            changed = true;
                        }
                        env_status_label(ui, &pl.needs_env);
                        if stale && ui.button("Forget").clicked() {
                            agent.clear_plugin(&pl.name);
                            changed = true;
                        }
                    });
                    // What the tick actually consents to run.
                    ui.colored_label(MUTED, format!(
                        "runs: {} {}", pl.command, pl.args.join(" ")));
                    if stale {
                        ui.colored_label(RED,
                            "Manifest changed since this was enabled, so it is off. Review the command above, then tick again to re-enable.");
                    }
                    if !pl.description.is_empty() {
                        ui.colored_label(MUTED, &pl.description);
                    }
                    // Every hashed field visible: a keywords/
                    // tool-only edit must not look identical.
                    if !pl.tool.is_empty() || !pl.keywords.is_empty() {
                        ui.colored_label(MUTED, format!(
                            "tool: {}  keywords: {}",
                            if pl.tool.is_empty() { "-" } else { &pl.tool },
                            pl.keywords.join(",")));
                    }
                }
                // Enabled but uninstalled names stay visible so
                // they can be unticked, not silently kept.
                let ghosts: Vec<String> = agent.plugins.iter()
                    .map(|e| ineedspace::store::plugin_entry_parts(e).0.to_string())
                    .filter(|n| !installed.iter().any(|(pl, _)| pl.name.eq_ignore_ascii_case(n)))
                    .collect();
                for name in ghosts {
                    let mut on = true;
                    if ui.checkbox(&mut on, format!("{name} (not installed)")).changed() {
                        agent.clear_plugin(&name);
                        changed = true;
                    }
                }
                for b in &bad_manifests {
                    ui.colored_label(RED, format!("Bad manifest: {b}"));
                }
                ui.separator();
                let catalog = extras::catalog_cached();
                ui.strong(format!("Plugin catalog ({} plugins)", catalog.len()));
                let nv = catalog.iter().filter(|e| e.verified).count();
                ui.colored_label(MUTED, format!("Install writes a manifest and enables it for this agent only. All {nv} packages verified on their registry 2027-01-01 (npm entries declare a runnable bin). First call downloads the package and may still need its env key."));
                let matches = extras::catalog_search(&self.catalog_search);
                ui.colored_label(MUTED, if matches.len() > 30 { format!("{} matches, showing first 30. Type to narrow.", matches.len()) } else { format!("{} match{}", matches.len(), if matches.len() == 1 { "" } else { "es" }) });
                for e in matches.iter().take(30) {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.set_max_width((ui.available_width() - 140.0).clamp(120.0, 420.0));
                            ui.strong(format!("{}  ({}){}", e.slug, e.category, if e.verified { "  verified" } else { "  unverified" }));
                            // Installed: the Enable button binds
                            // the INSTALLED manifest, so that is
                            // what this row must show (regression
                            // audit bait-and-switch), with a
                            // warning when it differs from the
                            // catalog entry above it.
                            let installed_pl = installed.iter()
                                .find(|(pl, _)| pl.name.eq_ignore_ascii_case(&e.slug));
                            match installed_pl {
                                Some((pl, pl_hash)) => {
                                    ui.colored_label(MUTED, &pl.description);
                                    env_status_label(ui, &pl.needs_env);
                                    ui.colored_label(MUTED, format!("runs: {} {}", pl.command, pl.args.join(" ")));
                                    if *pl_hash
                                        != extras::catalog_manifest_hash(e) {
                                        ui.colored_label(RED,
                                            "Installed manifest differs from the catalog entry; enabling consents to the installed one shown here.");
                                    }
                                }
                                None => {
                                    ui.colored_label(MUTED, &e.description);
                                    env_status_label(ui, &e.needs_env);
                                    ui.colored_label(MUTED, format!("runs: {} {}", e.command, e.args.join(" ")));
                                }
                            }
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let installed_pl = installed.iter()
                                .find(|(pl, _)| pl.name.eq_ignore_ascii_case(&e.slug));
                            let consented = installed_pl.map(|(pl, hash)| {
                                agent.plugin_consented(&pl.name, hash)
                            }).unwrap_or(false);
                            if consented {
                                ui.add_enabled(false, egui::Button::new("Enabled"));
                            } else if let Some((pl, pl_hash)) = installed_pl {
                                let stale = agent.plugin_enabled(&pl.name);
                                let label = if stale {
                                    format!("Re-enable for {}", agent.name)
                                } else {
                                    format!("Enable for {}", agent.name)
                                };
                                if ui.button(label).clicked() {
                                    agent.set_plugin_consent(
                                        &pl.name, pl_hash);
                                    changed = true;
                                }
                            } else if ui.button("Install").clicked() {
                                match extras::catalog_install(&self.store, &e.slug) {
                                    Ok(path) => {
                                        // Install clicked inside this
                                        // agent's settings = opt-in
                                        // for this agent only, bound
                                        // to the catalog manifest the
                                        // owner read (expected hash,
                                        // never a re-read a swapped
                                        // file could poison), saved
                                        // now so "enabled" is true
                                        // when the notice says it.
                                        self.plugins_cache = None;
                                        let hash = extras::catalog_manifest_hash(e);
                                        let (slug, agent_id) =
                                            (e.slug.clone(), agent.id.clone());
                                        match self.store.mutate_agent(&agent_id, |a| {
                                            a.set_plugin_consent(&slug, &hash);
                                        }) {
                                            Ok(_) => {
                                                agent.set_plugin_consent(&e.slug, &hash);
                                                changed = true;
                                                // Success notice only
                                                // here (regression audit):
                                                // it used to overwrite
                                                // the Err notice below,
                                                // claiming enabled when
                                                // consent never saved.
                                                self.notice = format!(
                                                "Plugin {} installed and enabled for {}: {}{}",
                                                e.slug, agent.name, path.display(),
                                                if e.needs_env.is_empty() { String::new() }
                                                else { format!(". Set {} yourself before use.", e.needs_env) }
                                                );
                                            }
                                            Err(err) => {
                                                self.notice = format!(
                                                    "Plugin {} installed but not enabled: {err}", e.slug);
                                            }
                                        }
                                    }
                                    Err(err) => self.notice = err,
                                }
                            }
                        });
                    });
                    ui.separator();
                }
               }
              });
            });
        if modal.should_close() { open = false; }
        if changed {
            if agent.name.trim().is_empty() {
                self.notice = "Agent name must not be empty; not saved.".into();
            } else {
                match self.store.apply_agent_diff(&original, &agent) {
                    Ok(_) => self.agents = self.store.agents(),
                    Err(e) => self.notice = format!("Could not save settings: {e}"),
                }
            }
        }
        if !open {
            self.show_settings = false;
            self.settings_agent_id = None;
            self.confirm_delete = false;
            self.delete_purge = false;
        }
    }
}

pub fn run_gui(store: Store) -> Result<(), String> {
    // Single instance per data root (regression): a second GUI
    // stole takeover requests, duplicated modals, and lost
    // settings updates. Second launch asks the first to come
    // forward (focus-request file it polls) and exits plainly.
    // CLI/serve/background coexist by design, no lock there.
    let instance_lock = match ineedspace::store::FileLock::try_acquire(
        &store.root.join("gui.lock")) {
        Ok(lock) => lock,
        Err(_) => {
            let _ = ineedspace::store::write_atomic_private(
                &store.root.join("focus-request"),
                format!("{}", ineedspace::store::now_ms()).as_bytes());
            // Not an error: the first window coming forward is
            // the feedback. Returning Err would now pop a
            // MessageBox on every second double-click.
            eprintln!("ineedspace is already running; asked that window to come forward.");
            return Ok(());
        }
    };
    #[cfg(windows)]
    tray::spawn(store.root.clone());
    // INEEDSPACE_WINDOW=1366x728 pins an exact size (proof shots on a
    // bare Xvfb with no window manager, where maximized is ignored).
    let pinned = std::env::var("INEEDSPACE_WINDOW").ok().and_then(|v| {
        let (w, h) = v.split_once('x')?;
        Some([w.trim().parse::<f32>().ok()?, h.trim().parse::<f32>().ok()?])
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(pinned.unwrap_or([1280.0, 700.0]))
            .with_maximized(pinned.is_none())
            .with_min_inner_size([760.0, 520.0])
            .with_icon(window_icon())
            .with_title("ineedspace"),
        ..Default::default()
    };
    eframe::run_native(
        "ineedspace",
        options,
        Box::new(move |_cc| {
            let mut app = App::new(store);
            app._instance_lock = Some(instance_lock);
            app.focus_stamp = file_stamp(&app.store.root.join("focus-request"));
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("Could not open the window: {e}. Try `ineedspace doctor`."))
}

/// Window/taskbar icon (regression): same red/blue mark as the
/// installer and exe resource, embedded so no file is needed.
fn window_icon() -> egui::IconData {
    let bytes = include_bytes!("../assets/icon.png");
    match image::load_from_memory(bytes) {
        Ok(img) => {
            let rgba = img.to_rgba8();
            let (width, height) = rgba.dimensions();
            egui::IconData { rgba: rgba.into_raw(), width, height }
        }
        Err(_) => egui::IconData { rgba: vec![37, 99, 235, 255], width: 1, height: 1 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_draft_defaults_and_md_seed_stability() {
        // regression: per-agent team buffers start from the same
        // defaults the global buffers had, and bubble widget
        // seeds are stable per message, distinct across agents.
        let d = TeamDraft::default();
        assert_eq!(d.channel_name, "hunt");
        assert_eq!(d.routine_minutes, "60");
        assert!(d.mail_text.is_empty() && d.routine_text.is_empty());
        let a = md_seed(&["scout-1", "42", "agent", "table here"]);
        assert_eq!(a, md_seed(&["scout-1", "42", "agent", "table here"]));
        assert_ne!(a, md_seed(&["hunter-1", "42", "agent", "table here"]));
        assert_ne!(a, md_seed(&["scout-1", "43", "agent", "table here"]));
    }

    #[test]
    fn attach_display_name_strips_storage_prefix_only() {
        assert_eq!(attach_display_name(
            "1798827187961-52298-0-report.pdf"), "report.pdf");
        assert_eq!(attach_display_name(
            "1798827187961-0-notes.txt"), "notes.txt");
        // User's own dated names survive.
        assert_eq!(attach_display_name("2026-01-report.pdf"),
            "2026-01-report.pdf");
        assert_eq!(attach_display_name("report.pdf"), "report.pdf");
        assert_eq!(attach_display_name(
            "1798827187961-52298-0-my-file-v2.md"), "my-file-v2.md");
    }

    #[test]
    fn prompt_counter_includes_attachment_overhead() {
        let atts = vec!["/tmp/a.txt".to_string()];
        // Attachment-only send still delivers a full prompt.
        let p = prompt_for("", &atts);
        assert!(p.starts_with("Look at the attached file(s)."));
        assert!(p.contains("[attached files]\n/tmp/a.txt"));
        // Counter text is exactly what send validates.
        let p2 = prompt_for("  hi  ", &atts);
        assert_eq!(p2, "hi\n[attached files]\n/tmp/a.txt");
        assert_eq!(prompt_for("  hi  ", &[]), "hi");
        assert_eq!(prompt_for("   ", &[]), "");
    }

    #[test]
    fn history_blocks_merge_reasoning_and_repeat_tools() {
        let m = |kind: &str, text: &str, ts: u128| ineedspace::store::Message {
            role: "agent".into(), kind: kind.into(), text: text.into(), ts_ms: ts,
        };
        let history = vec![
            m("text", "hi", 1),
            m("reasoning", "think ", 2),
            m("reasoning", "more", 3),
            m("tool", "read file running", 4),
            m("tool", "read file running", 5),
            m("tool", "read file done", 6),
            m("reasoning", "again", 7),
            m("text", "answer", 8),
        ];
        let blocks = group_history(&history);
        assert_eq!(blocks.len(), 6);
        match &blocks[1] {
            ChatBlock::Reasoning { text, .. } => assert_eq!(text, "think more"),
            _ => panic!("reasoning chunks must merge"),
        }
        match &blocks[2] {
            ChatBlock::Tool { count, .. } => assert_eq!(*count, 2),
            _ => panic!("identical tools must collapse"),
        }
        assert_eq!(reasoning_preview("  a\n b  "), "a b");
        assert!(reasoning_preview(&"x ".repeat(40)).ends_with("..."));
    }

    #[test]
    fn window_icon_decodes_embedded_png() {
        let icon = window_icon();
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn preview_worker_slot_caps_and_poll_due_throttles() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = AtomicUsize::new(0);
        assert!(preview_worker_slot(&active));
        assert!(preview_worker_slot(&active));
        assert!(preview_worker_slot(&active));
        assert!(!preview_worker_slot(&active), "4th worker refused");
        active.fetch_sub(1, Ordering::SeqCst);
        assert!(preview_worker_slot(&active), "freed slot reusable");
        let mut last = None;
        assert!(poll_due(&mut last, 300));
        assert!(!poll_due(&mut last, 300), "inside interval");
        assert!(poll_due(&mut last, 0), "zero interval always due");
    }

    #[test]
    fn preview_collapses_newlines_and_truncates() {
        assert_eq!(preview_text("line one\nline\ttwo"), "line one line two");
        let long = "word ".repeat(20);
        let p = preview_text(&long);
        assert!(p.ends_with("..."));
        assert_eq!(p.chars().count(), 37);
        assert_eq!(preview_text("short"), "short");
        assert_eq!(preview_text("Valid.\n```bash\nls\n```"), "Valid. ls");
    }

    #[test]
    fn highlight_segments_marks_every_match() {
        let segs = highlight_segments("IDOR dan idor lagi", "idor");
        assert_eq!(segs.iter().filter(|(_, hit)| *hit).count(), 2);
        assert_eq!(segs.iter().map(|(t, _)| t.as_str()).collect::<String>(),
                   "IDOR dan idor lagi");
        // Lowercase-expanding chars must not panic or shift.
        let tricky = format!("{} needle", "\u{130}".repeat(100));
        let segs = highlight_segments(&tricky, "needle");
        assert_eq!(segs.iter().map(|(t, _)| t.as_str()).collect::<String>(), tricky);
        assert_eq!(highlight_segments("polos", ""),
                   vec![("polos".to_string(), false)]);
    }

    #[test]
    fn status_never_fakes_ready_or_paused() {
        // Partial reply kept after error: live id set, no channel.
        assert_eq!(status_label(true, false, false, false, false, false).0, "idle");
        // Turn starting: channel live, not yet running.
        assert_eq!(status_label(true, false, false, false, true, false).0, "ready");
        assert_eq!(status_label(true, false, false, true, true, false).0, "running");
        assert_eq!(status_label(true, false, true, true, true, false).0, "waiting for you");
        // Held tab with no turn is not a paused turn.
        assert_eq!(status_label(false, true, false, false, false, false).0, "tab held by you");
        assert_eq!(status_label(true, true, false, true, true, false).0, "paused, waiting for you");
        assert_eq!(status_label(false, false, false, true, true, false).0, "idle");
        // Background/other-window turn is visible, never idle.
        assert_eq!(status_label(false, false, false, false, false, true).0,
            "running (other window)");
    }


    #[test]
    fn bg_registry_register_stop_unregister() {
        let registry: BgRegistry = Default::default();
        let control = bg_register(&registry, "agent-1");
        assert!(registry.lock().unwrap().contains_key("agent-1"));
        // Stop reaches the registered background control.
        control.seed_demo_running("agent-1");
        assert!(control.request_stop());
        assert!(control.stop_requested());
        // A stale unregister must not evict a newer turn.
        let newer = bg_register(&registry, "agent-1");
        bg_unregister(&registry, "agent-1", &control);
        assert!(registry.lock().unwrap().contains_key("agent-1"));
        bg_unregister(&registry, "agent-1", &newer);
        assert!(!registry.lock().unwrap().contains_key("agent-1"));
    }

    #[test]
    fn right_split_keeps_both_slices_visible() {
        // 1366x728 window: panel under the top bar ~660 tall.
        // 3 tasks: adaptive, no void, Browser grows.
        let (todo, browser) = right_split_heights(660.0, todo_desired_height(3));
        assert!((todo - 164.0).abs() < 0.1 && browser > 440.0, "{todo} {browser}");
        assert!((todo + browser - 646.0).abs() < 0.1);
        // 0 tasks shrinks; 10 tasks hit the old cap + scroll.
        let (todo0, _) = right_split_heights(660.0, todo_desired_height(0));
        assert!((todo0 - 96.0).abs() < 0.1, "{todo0}");
        let (todo10, browser10) = right_split_heights(660.0, todo_desired_height(10));
        assert!(todo10 >= 260.0 && browser10 >= 300.0, "{todo10} {browser10}");
        // Short window: neither slice starves to zero.
        let (todo, browser) = right_split_heights(320.0, todo_desired_height(3));
        assert!(todo >= 120.0 && browser >= 120.0, "{todo} {browser}");
        assert_eq!(right_split_heights(0.0, todo_desired_height(3)), (0.0, 0.0));
    }

    #[test]
    fn panel_toggle_below_min_keeps_preference() {
        // Auto-hidden panel: click must not flip preference off.
        let (show, note) = panel_toggle(true, 760.0);
        assert!(show);
        assert!(note.is_some());
        let (show, note) = panel_toggle(false, 760.0);
        assert!(show);
        assert!(note.is_some());
        // 1366 physical at 150% DPI = 911 logical: panel fits.
        assert_eq!(panel_toggle(true, 911.0), (false, None));
        assert!(panel_toggle(true, 871.0).1.is_some());
        assert_eq!(panel_toggle(true, 872.0), (false, None));
        assert_eq!(panel_toggle(true, 1366.0), (false, None));
        assert_eq!(panel_toggle(false, 1366.0), (true, None));
    }

    #[test]
    fn ui_prefs_roundtrip_and_clamp() {
        let dir = std::env::temp_dir().join(format!("ineedspace-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(load_ui_prefs(&dir), (1.0, true));
        save_ui_prefs(&dir, 1.25, false);
        assert_eq!(load_ui_prefs(&dir), (1.25, false));
        std::fs::write(dir.join("ui.json"), "{\"zoom\":9,\"show_side\":true}").unwrap();
        assert_eq!(load_ui_prefs(&dir), (1.5, true));
        std::fs::write(dir.join("ui.json"), "garbage").unwrap();
        assert_eq!(load_ui_prefs(&dir), (1.0, true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn takeover_banner_is_honest_when_idle() {
        let b = takeover_banner("manual", 42);
        assert!(b.contains("pauses at its next step"));
        assert!(b.contains("Expires in 42s"));
        assert!(!b.contains("Agent paused"));
    }

    #[test]
    fn keyboard_forwarding_maps_special_and_chords_not_plain_text() {
        let none = egui::Modifiers::default();
        // Arrows/Tab/Escape/Enter dispatch as real keys.
        for (key, code, vk) in [
            (egui::Key::ArrowDown, "ArrowDown", 40),
            (egui::Key::ArrowLeft, "ArrowLeft", 37),
            (egui::Key::Tab, "Tab", 9),
            (egui::Key::Escape, "Escape", 27),
            (egui::Key::Backspace, "Backspace", 8),
            (egui::Key::Enter, "Enter", 13),
            (egui::Key::F5, "F5", 116),
        ] {
            let k = cdp_key_for(key, none).expect("special key dispatches");
            assert_eq!(k.code, code);
            assert_eq!(k.vk, Some(vk));
            assert_eq!(k.modifiers, 0);
        }
        assert_eq!(cdp_key_for(egui::Key::Enter, none).unwrap()
            .text.as_deref(), Some("\r"));
        // Shift+Tab keeps the Shift bit (focus backwards).
        let shift = egui::Modifiers { shift: true, ..Default::default() };
        assert_eq!(cdp_key_for(egui::Key::Tab, shift).unwrap().modifiers, 8);
        // Ctrl+A / Ctrl+Arrow / Alt+Arrow: chord, no text.
        let ctrl = egui::Modifiers { ctrl: true, command: true,
            ..Default::default() };
        let a = cdp_key_for(egui::Key::A, ctrl).unwrap();
        assert_eq!((a.key.as_str(), a.code.as_str(), a.modifiers),
            ("a", "KeyA", 2));
        assert!(a.text.is_none());
        assert_eq!(cdp_key_for(egui::Key::ArrowRight, ctrl).unwrap()
            .modifiers, 2);
        let alt = egui::Modifiers { alt: true, ..Default::default() };
        assert_eq!(cdp_key_for(egui::Key::ArrowLeft, alt).unwrap()
            .modifiers, 1);
        let ctrl_shift = egui::Modifiers { ctrl: true, shift: true,
            command: true, ..Default::default() };
        assert_eq!(cdp_key_for(egui::Key::T, ctrl_shift).unwrap()
            .modifiers, 10);
        // Plain letters/digits/punctuation/space type via the
        // Text event (right layout character), never double.
        for key in [egui::Key::A, egui::Key::Num1, egui::Key::Space,
                    egui::Key::Period, egui::Key::Slash] {
            assert!(cdp_key_for(key, none).is_none(), "{key:?}");
            assert!(cdp_key_for(key, shift).is_none(), "shift {key:?}");
        }
        // Ctrl+digit and Ctrl+punctuation still chord.
        assert_eq!(cdp_key_for(egui::Key::Num1, ctrl).unwrap().code,
            "Digit1");
        assert_eq!(cdp_key_for(egui::Key::Minus, ctrl).unwrap().code,
            "Minus");
    }

    #[test]
    fn io_cache_recheck_is_throttled_and_stamp_tracks_content() {
        assert!(!should_recheck(Duration::from_millis(100),
            Duration::from_millis(250)));
        assert!(should_recheck(Duration::from_millis(250),
            Duration::from_millis(250)));
        assert!(should_recheck(Duration::from_secs(2),
            Duration::from_secs(1)));
        // Stamp: missing file is (0, None); writing changes it.
        let dir = std::env::temp_dir()
            .join(format!("ineedspace-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("todo.json");
        assert_eq!(file_stamp(&path), (0, None));
        std::fs::write(&path, "[]").unwrap();
        let a = file_stamp(&path);
        assert_eq!(a.0, 2);
        std::fs::write(&path, "[1,2,3]").unwrap();
        assert_ne!(file_stamp(&path), a);
        let _ = std::fs::remove_dir_all(&dir);
        // Viewport sizes are the documented slice/overlay pair.
        assert_eq!(PANE_VIEWPORT, (480, 720));
        assert_eq!(EXPANDED_VIEWPORT, (1280, 800));
    }

    #[test]
    fn modal_layer_draws_exactly_one_dialog() {
        assert_eq!(modal_layer(false, false, false), ModalLayer::None);
        assert_eq!(modal_layer(false, false, true), ModalLayer::Settings);
        // Settings opens Team: team on top, settings kept under.
        assert_eq!(modal_layer(false, true, true), ModalLayer::Team);
        assert_eq!(modal_layer(true, true, true), ModalLayer::Wizard);
        assert_eq!(modal_layer(true, false, false), ModalLayer::Wizard);
        // Max-age cap is a real bound, not a no-op.
        assert!(CACHE_MAX_AGE >= Duration::from_secs(5));
        assert!(CACHE_MAX_AGE <= Duration::from_secs(120));
    }

    #[test]
    fn file_rows_precompute_and_filter_by_cached_lowercase() {
        let dir = std::path::Path::new("/data/agent");
        let now = std::time::SystemTime::now();
        let rows = vec![
            file_row(dir, dir.join("Recon/Notes.TXT"), 512, now, now),
            file_row(dir, dir.join("evidence/big.bin"), 2 * 1024 * 1024,
                now - Duration::from_secs(3 * 3600), now),
            file_row(dir, dir.join("readme.md"), 2048,
                now - Duration::from_secs(2 * 86400), now),
        ];
        assert_eq!(rows[0].rel, "Recon/Notes.TXT");
        assert_eq!(rows[0].rel_lower, "recon/notes.txt");
        assert_eq!(rows[0].size_label, "512 B");
        assert_eq!(rows[1].size_label, "2.0 MB");
        assert_eq!(rows[2].size_label, "2.0 KB");
        assert_eq!(rows[0].badge, "TXT");
        assert_eq!(rows[1].badge, "BIN");
        assert_eq!(rows[2].badge, "MD");
        assert_eq!(rows[0].date_label, "just now");
        assert_eq!(rows[1].date_label, "3h ago");
        assert_eq!(rows[2].date_label, "2d ago");
        assert_eq!(file_filter(&rows, ""), vec![0, 1, 2]);
        assert_eq!(file_filter(&rows, "notes"), vec![0]);
        assert_eq!(file_filter(&rows, "evidence/"), vec![1]);
        assert!(file_filter(&rows, "zzz").is_empty());
    }

    #[test]
    fn files_backoff_only_after_slow_scans() {
        assert_eq!(files_refresh_backoff(Duration::from_millis(500)), None);
        assert_eq!(files_refresh_backoff(Duration::from_secs(2)), None);
        assert_eq!(files_refresh_backoff(Duration::from_secs(5)),
            Some(Duration::from_secs(10)));
        assert_eq!(files_refresh_backoff(Duration::from_secs(60)),
            Some(Duration::from_secs(30)));
    }

    #[test]
    fn files_scan_never_shows_wrong_listing_or_double_walks() {
        use FilesAction::*;
        // Fresh matching cache: show, no walk.
        assert_eq!(files_action(true, false, false, false, false), Show);
        // Stale matching cache: keep showing, refresh behind.
        assert_eq!(files_action(true, true, false, false, false), ShowAndScan);
        // Refresh already running for this view: show, wait.
        assert_eq!(files_action(true, true, true, true, false), Show);
        // No cache for this view: scan, show nothing yet.
        assert_eq!(files_action(false, true, false, false, false), ScanAndWait);
        // Scan for this view running, no cache: wait, no 2nd walk.
        assert_eq!(files_action(false, true, true, true, false), WaitScan);
        // Worker busy on another view, no cache here: wait it
        // out; the other listing never renders here.
        assert_eq!(files_action(false, true, false, true, false), WaitOtherScan);
        // Worker busy elsewhere but this cache is usable.
        assert_eq!(files_action(true, true, false, true, false), Show);
        // Dead worker backoff: no respawn, error stays visible.
        assert_eq!(files_action(false, true, false, false, true), WaitScan);
        assert_eq!(files_action(true, true, false, false, true), Show);
    }

    #[test]
    fn short_title_ellipsizes_and_inline_cache_hits() {
        assert_eq!(short_title("pendek"), "pendek");
        let long = "Cek scope target ini, cari IDOR di billing";
        let short = short_title(long);
        assert!(short.ends_with('…'), "{short}");
        assert_eq!(short.chars().count(), 24);
        // Cached inline parse returns the same Rc, spans equal
        // a fresh parse (nested marks included).
        let text = "**bold *italic*** dan `code`";
        let one = parse_inline_cached(text);
        let two = parse_inline_cached(text);
        assert!(std::rc::Rc::ptr_eq(&one, &two), "second render hits cache");
        assert_eq!(&*one, &ineedspace::markdown::parse_inline(text));
    }

    #[test]
    fn copy_label_flips_then_reverts() {
        assert_eq!(copy_label(10.0, None), "Copy");
        assert_eq!(copy_label(10.0, Some(10.0)), "Copied");
        assert_eq!(copy_label(11.5, Some(10.0)), "Copied");
        assert_eq!(copy_label(11.7, Some(10.0)), "Copy");
    }

    #[test]
    fn code_job_preserves_code_and_marks_hits() {
        let code = "fn main() {\n    let IDOR = 1; // idor here\n}";
        let job = code_job(code, "rust", "idor");
        let joined: String = job.sections.iter()
            .map(|sec| &job.text[sec.byte_range.clone()]).collect();
        assert_eq!(joined, code, "segments rebuild exact code");
        let hits = job.sections.iter()
            .filter(|sec| sec.format.background
                == egui::Color32::from_rgb(254, 240, 138)).count();
        assert_eq!(hits, 2, "both cases highlighted");
        // No query: one plain section, still exact.
        let plain = code_job(code, "rust", "");
        assert_eq!(plain.text, code);
    }

    #[test]
    fn syntax_segments_color_and_preserve_exact_code() {
        let code = "fn main() { let s = \"hi // not comment\"; // real\n    let n = 42; println!(\"{}\", s); }";
        let segs = syntax_segments(code, "rust");
        let joined: String = segs.iter().map(|(t, _, _)| t.as_str()).collect();
        assert_eq!(joined, code, "segments rebuild exact code");
        let colors: std::collections::HashSet<_> =
            segs.iter().map(|(_, c, _)| *c).collect();
        assert!(colors.len() >= 4, "keyword/string/comment/number differ: {colors:?}");
        // Hash comments only in hash languages; Rust attribute
        // and a URL in a string stay intact.
        let py = syntax_segments("# note\nx = 'a#b'", "python");
        assert_eq!(py.iter().map(|(t, _, _)| t.as_str()).collect::<String>(),
            "# note\nx = 'a#b'");
        assert!(py[0].2, "comment italic");
        // Unknown lang + unterminated string never panic/lose text.
        let odd = "let s = \"unterminated";
        assert_eq!(syntax_segments(odd, "zzz").iter()
            .map(|(t, _, _)| t.as_str()).collect::<String>(), odd);
        // Audit repros: triple-quote unicode must not panic,
        // bash URL is not a comment, Rust lifetime not string,
        // 1.to_string() is not a number.
        let py2 = "\'\'\'café\'\'\'";
        assert_eq!(syntax_segments(py2, "python").iter()
            .map(|(t, _, _)| t.as_str()).collect::<String>(), py2);
        let bash = syntax_segments("curl https://host/x", "bash");
        assert!(bash.iter().all(|(_, _, italic)| !italic),
            "URL slashes are not a comment: {bash:?}");
        let life = syntax_segments("fn f(x: &'static str) {}", "rust");
        assert_eq!(life.iter().map(|(t, _, _)| t.as_str())
            .collect::<String>(), "fn f(x: &'static str) {}");
        assert!(life.iter().all(|(t, c, _)| !(t.contains("static")
            && *c == egui::Color32::from_rgb(22, 163, 74))));
        let num = syntax_segments("1.to_string()", "rust");
        assert_eq!(num[0].0, "1");
        // Phrase query across syntax segments still hits.
        let job2 = code_job("let IDOR = 1;", "rust", "let idor");
        let hits: String = job2.sections.iter()
            .filter(|sec| sec.format.background
                == egui::Color32::from_rgb(254, 240, 138))
            .map(|sec| &job2.text[sec.byte_range.clone()]).collect();
        assert_eq!(hits, "let IDOR");
        // Date fallback: 2027-01-02 UTC.
        let t = std::time::UNIX_EPOCH
            + Duration::from_secs(1798848000);
        assert_eq!(date_label(t, t + Duration::from_secs(60 * 86400)),
            "2027-01-02");
    }

    #[test]
    fn file_preview_text_bounds_and_rejects_binary() {
        let dir = std::env::temp_dir()
            .join(format!("ineedspace-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let txt = dir.join("a.rs");
        std::fs::write(&txt, "fn main() {}\n").unwrap();
        assert_eq!(file_preview_text(&txt),
            Some(("fn main() {}\n".to_string(), false)));
        // Long first line truncates, never "binary".
        let long = dir.join("min.js");
        std::fs::write(&long, "x".repeat(30000)).unwrap();
        let (text, truncated) = file_preview_text(&long).unwrap();
        assert!(truncated && text.len() <= 12001);
        let bin = dir.join("b.bin");
        std::fs::write(&bin, [0u8, 1, 2, 0, 3]).unwrap();
        assert_eq!(file_preview_text(&bin), None);
        assert_eq!(file_preview_text(&dir.join("missing")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modal_sizes_fit_zoomed_and_tiny_screens() {
        // 1366x728 at zoom 1.5 = 911x485 pt: design caps bind.
        assert_eq!(modal_width(911.0, 560.0), 560.0);
        assert_eq!(modal_body_height(485.0, 160.0, 520.0), 325.0);
        // Narrow/short screens: never wider/taller than fits,
        // no 320/240 floors pushing buttons off-screen.
        assert!(modal_width(400.0, 560.0) <= 368.0);
        assert!(modal_width(300.0, 460.0) <= 268.0);
        assert!(modal_body_height(347.0, 180.0, 540.0) <= 167.0);
        assert!(modal_body_height(200.0, 180.0, 540.0) >= 0.0);
        assert!(modal_width(150.0, 460.0) <= 150.0);
        // Invariant: chrome + body fits the screen height.
        for h in [485.0, 400.0, 347.0, 300.0] {
            assert!(180.0 + modal_body_height(h, 180.0, 540.0) <= h + 0.01,
                "h={h}");
        }
    }

    #[test]
    fn seven_bundled_avatars_decode_and_differ() {
        let mut seen = std::collections::HashSet::new();
        for bytes in AVATAR_BYTES {
            let img = image::load_from_memory(bytes).expect("avatar decodes");
            assert!(img.width() > 0 && img.height() > 0);
            assert!(seen.insert(bytes), "avatars must differ");
        }
        assert_eq!(seen.len(), 7);
    }
}

/// Windows tray icon (regression): hidden message window +
/// Shell_NotifyIcon on its own thread; click writes the same
/// focus-request file a second launch writes, GUI polls it and
/// un-minimizes. Compile-proven under mingw; runtime behaviour
/// unproven until the Windows laptop test. Other platforms keep
/// minimize-to-taskbar, said plainly in the close dialog.
#[cfg(windows)]
mod tray {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    const WM_TRAY: u32 = 0x0400 + 1; // WM_APP + 1
    const WM_LBUTTONUP: usize = 0x0202;
    const WM_RBUTTONUP: usize = 0x0205;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        wnd_proc: Option<unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize>,
        cls_extra: i32,
        wnd_extra: i32,
        instance: *mut c_void,
        icon: *mut c_void,
        cursor: *mut c_void,
        background: *mut c_void,
        menu_name: *const u16,
        class_name: *const u16,
    }
    #[repr(C)]
    struct Msg {
        hwnd: *mut c_void,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: [i32; 2],
    }
    #[repr(C)]
    struct NotifyIconDataW {
        size: u32,
        hwnd: *mut c_void,
        id: u32,
        flags: u32,
        callback: u32,
        icon: *mut c_void,
        tip: [u16; 128],
        state: u32,
        state_mask: u32,
        info: [u16; 256],
        timeout_or_version: u32,
        info_title: [u16; 64],
        info_flags: u32,
        guid: [u8; 16],
        balloon_icon: *mut c_void,
    }
    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(cls: *const WndClassW) -> u16;
        fn CreateWindowExW(ex: u32, class: *const u16, name: *const u16,
            style: u32, x: i32, y: i32, w: i32, h: i32,
            parent: *mut c_void, menu: *mut c_void,
            instance: *mut c_void, param: *mut c_void) -> *mut c_void;
        fn DefWindowProcW(hwnd: *mut c_void, msg: u32, w: usize, l: isize) -> isize;
        fn GetMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn LoadIconW(instance: *mut c_void, name: *const u16) -> *mut c_void;
    }
    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(action: u32, data: *mut NotifyIconDataW) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: *mut c_void, msg: u32, w: usize, l: isize) -> isize {
        if msg == WM_TRAY && (l as usize == WM_LBUTTONUP || l as usize == WM_RBUTTONUP) {
            if let Some(root) = ROOT.get() {
                let _ = ineedspace::store::write_atomic_private(
                    &root.join("focus-request"),
                    format!("{}", ineedspace::store::now_ms()).as_bytes());
            }
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }

    pub fn spawn(root: PathBuf) {
        let _ = ROOT.set(root);
        std::thread::spawn(|| unsafe {
            let class: Vec<u16> = "ineedspace-tray\0".encode_utf16().collect();
            let instance = GetModuleHandleW(std::ptr::null());
            let cls = WndClassW {
                style: 0,
                wnd_proc: Some(wnd_proc),
                cls_extra: 0,
                wnd_extra: 0,
                instance,
                icon: std::ptr::null_mut(),
                cursor: std::ptr::null_mut(),
                background: std::ptr::null_mut(),
                menu_name: std::ptr::null(),
                class_name: class.as_ptr(),
            };
            if RegisterClassW(&cls) == 0 { return; }
            let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(),
                0, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(),
                instance, std::ptr::null_mut());
            if hwnd.is_null() { return; }
            let mut data: NotifyIconDataW = std::mem::zeroed();
            data.size = std::mem::size_of::<NotifyIconDataW>() as u32;
            data.hwnd = hwnd;
            data.id = 1;
            data.flags = 0x1 | 0x2 | 0x4; // message | icon | tip
            data.callback = WM_TRAY;
            // Our exe icon resource (id 1, regression); generic
            // IDI_APPLICATION only if the resource is missing.
            data.icon = LoadIconW(instance, 1usize as *const u16);
            if data.icon.is_null() {
                data.icon = LoadIconW(std::ptr::null_mut(), 32512usize as *const u16);
            }
            for (i, c) in "ineedspace".encode_utf16().enumerate() {
                data.tip[i] = c;
            }
            // NIM_ADD = 0
            if Shell_NotifyIconW(0, &mut data) == 0 { return; }
            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // NIM_DELETE = 2
            Shell_NotifyIconW(2, &mut data);
        });
    }
}
