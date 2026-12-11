//! Secret redaction, Markdown-to-HTML rendering, and safe chunking/document fallback for Telegram.
//!
//! Security & formatting invariants:
//! 1. Secret redaction (`redact_secrets_with_extra`) ALWAYS runs BEFORE Markdown/HTML rendering.
//! 2. Uses `parse_mode=HTML` (escaping raw `&`, `<`, `>` and HTML-escaping `href` attributes).
//! 3. Only `http://` and `https://` links are converted to `<a href="...">`; all other schemes
//!    remain escaped plain text.
//! 4. Splits safely on UTF-8 char boundaries and HTML entity boundaries into `<= 3900` char chunks
//!    (safely below Telegram's 4096 limit).
//! 5. Balances active Telegram HTML tags (`b`, `i`, `s`, `u`, `code`, `pre`, `a`, `blockquote`)
//!    across chunk boundaries.
//! 6. Above 5 chunks, falls back to [`RenderedOutput::Document`] (`.txt` attachment, capped at 5 MiB).

use std::borrow::Cow;

use harness_core::fleet::redact::redact_secrets_with_extra;

use crate::telegram::client::{MAX_DOCUMENT_BYTES, sanitize_filename};

pub const MAX_CHUNK_CHARS: usize = 3900;
pub const MAX_CHUNKS_BEFORE_DOCUMENT: usize = 5;

/// Rendered output ready to send to Telegram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderedOutput {
    /// 1..=5 HTML-formatted chunks, each strictly `<= 3900` characters.
    Chunks(Vec<String>),
    /// Fallback `.txt` attachment when content exceeds 5 chunks.
    Document {
        caption: String,
        filename: String,
        bytes: Vec<u8>,
    },
}

/// Redacts secrets (including `bot_token` if provided) from `text`.
pub fn redact_for_telegram(text: &str, bot_token: Option<&str>) -> String {
    match bot_token.filter(|t| !t.is_empty()) {
        Some(tok) => redact_secrets_with_extra(text, &[tok]),
        None => redact_secrets_with_extra(text, &[]),
    }
}

/// Escapes `&`, `<`, and `>` for Telegram `parse_mode=HTML`.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Convenience helper: redacts secrets FIRST, then HTML-escapes `text`.
pub fn safe_html(text: &str, bot_token: Option<&str>) -> String {
    escape_html(&redact_for_telegram(text, bot_token))
}

fn escaped_char_len(ch: char) -> usize {
    match ch {
        '&' => 5,       // &amp;
        '<' | '>' => 4, // &lt; / &gt;
        _ => 1,
    }
}

fn escaped_str_char_len(s: &str) -> usize {
    s.chars().map(escaped_char_len).sum()
}

/// Splits raw text into raw segments whose HTML-escaped length is each `<= budget_chars`.
///
/// Prefers paragraph (`\n\n`) boundaries, then line (`\n`) boundaries, then hard UTF-8 char
/// boundaries so emojis/multi-byte characters are never split.
fn split_raw_for_html_budget(raw: &str, budget_chars: usize) -> Vec<String> {
    let budget = budget_chars.max(16);
    if raw.is_empty() {
        return vec![String::new()];
    }
    if escaped_str_char_len(raw) <= budget {
        return vec![raw.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_escaped = 0usize;

    let flush = |chunks: &mut Vec<String>, current: &mut String, current_escaped: &mut usize| {
        if !current.is_empty() {
            chunks.push(std::mem::take(current));
            *current_escaped = 0;
        }
    };

    let push_hard = |piece: &str,
                     chunks: &mut Vec<String>,
                     current: &mut String,
                     current_escaped: &mut usize| {
        for ch in piece.chars() {
            let w = escaped_char_len(ch);
            if *current_escaped + w > budget && !current.is_empty() {
                chunks.push(std::mem::take(current));
                *current_escaped = 0;
            }
            current.push(ch);
            *current_escaped += w;
        }
    };

    for (p_idx, para) in raw.split("\n\n").enumerate() {
        let sep = if p_idx == 0 { "" } else { "\n\n" };
        let sep_len = sep.len();
        let para_escaped = escaped_str_char_len(para);

        if !current.is_empty() && current_escaped + sep_len + para_escaped <= budget {
            current.push_str(sep);
            current.push_str(para);
            current_escaped += sep_len + para_escaped;
            continue;
        }

        if para_escaped <= budget {
            flush(&mut chunks, &mut current, &mut current_escaped);
            current.push_str(para);
            current_escaped = para_escaped;
            continue;
        }

        // Paragraph itself exceeds budget: split by lines.
        if !current.is_empty() {
            flush(&mut chunks, &mut current, &mut current_escaped);
        }
        for (l_idx, line) in para.split('\n').enumerate() {
            let l_sep = if l_idx == 0 { "" } else { "\n" };
            let line_escaped = escaped_str_char_len(line);
            if !current.is_empty() && current_escaped + l_sep.len() + line_escaped <= budget {
                current.push_str(l_sep);
                current.push_str(line);
                current_escaped += l_sep.len() + line_escaped;
            } else if line_escaped <= budget {
                flush(&mut chunks, &mut current, &mut current_escaped);
                current.push_str(line);
                current_escaped = line_escaped;
            } else {
                if !current.is_empty() {
                    flush(&mut chunks, &mut current, &mut current_escaped);
                }
                push_hard(line, &mut chunks, &mut current, &mut current_escaped);
            }
        }
    }

    flush(&mut chunks, &mut current, &mut current_escaped);
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

/// Renders plain/preformatted text or Markdown into safe Telegram HTML chunks, or falls back to
/// a `.txt` document when exceeding 5 chunks.
///
/// Always redacts secrets first!
pub fn render_text(
    raw: &str,
    bot_token: Option<&str>,
    preformatted: bool,
    doc_filename: &str,
) -> RenderedOutput {
    let redacted = redact_for_telegram(raw, bot_token);
    let chunks = if preformatted {
        let overhead = "<pre></pre>".len();
        let budget = MAX_CHUNK_CHARS.saturating_sub(overhead);
        split_raw_for_html_budget(&redacted, budget)
            .into_iter()
            .map(|seg| format!("<pre>{}</pre>", escape_html(&seg)))
            .collect::<Vec<_>>()
    } else {
        let html = markdown_to_telegram_html(&redacted);
        split_html_preserving_pre(&html, MAX_CHUNK_CHARS)
    };

    if chunks.len() > MAX_CHUNKS_BEFORE_DOCUMENT {
        let mut bytes = redacted.into_bytes();
        let truncated = if bytes.len() > MAX_DOCUMENT_BYTES {
            bytes.truncate(MAX_DOCUMENT_BYTES);
            // Keep UTF-8 valid when truncating.
            while !bytes.is_empty() && std::str::from_utf8(&bytes).is_err() {
                bytes.pop();
            }
            true
        } else {
            false
        };
        let filename = sanitize_filename(doc_filename);
        let caption = if truncated {
            format!(
                "Output attached as <code>{}</code> (truncated to 5 MiB).",
                escape_html(&filename)
            )
        } else {
            format!(
                "Output attached as <code>{}</code>.",
                escape_html(&filename)
            )
        };
        RenderedOutput::Document {
            caption,
            filename,
            bytes,
        }
    } else {
        RenderedOutput::Chunks(chunks)
    }
}

/// Escapes `&`, `<`, `>`, `"`, and `'` for HTML attribute values (e.g. `href`).
fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    CodeFence,
    Table,
    Blockquote,
    List,
    Heading,
    HorizontalRule,
    ParagraphLine,
}

enum Item {
    Blank,
    Block { kind: BlockKind, html: String },
}

fn needs_blank_line_around(kind: BlockKind) -> bool {
    matches!(
        kind,
        BlockKind::List | BlockKind::Blockquote | BlockKind::CodeFence | BlockKind::Table
    )
}

/// Converts already-redacted Markdown text into safe Telegram HTML (`parse_mode=HTML`).
///
/// Precondition: `redacted` MUST already have passed through [`redact_for_telegram`] (or an
/// equivalent secret redactor) before calling this function.
pub fn markdown_to_telegram_html(redacted: &str) -> String {
    if redacted.is_empty() {
        return String::new();
    }
    let normalized = if redacted.contains("\r\n") {
        Cow::Owned(redacted.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(redacted)
    };

    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut items: Vec<Item> = Vec::with_capacity(lines.len());
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];

        // 1. Fenced code block (``` ... ```).
        if let Some((open_ticks, after_ticks)) = is_opening_fence(line) {
            let lang = after_ticks.split_whitespace().next().unwrap_or("").trim();
            let valid_lang = !lang.is_empty()
                && lang.len() <= 32
                && lang
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'));
            let mut block = if valid_lang {
                format!("<pre><code class=\"language-{lang}\">")
            } else {
                String::from("<pre><code>")
            };
            i += 1;
            let mut code_lines: Vec<&str> = Vec::new();
            while i < lines.len() {
                if is_closing_fence(lines[i], open_ticks) {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            block.push_str(&escape_html(&code_lines.join("\n")));
            block.push_str("</code></pre>");
            items.push(Item::Block {
                kind: BlockKind::CodeFence,
                html: block,
            });
            continue;
        }

        // 2. Blank line outside fenced code blocks.
        if line.trim().is_empty() {
            items.push(Item::Blank);
            i += 1;
            continue;
        }

        // 3. Blockquote (> ...).
        if strip_blockquote_prefix(line).is_some() {
            let mut quote_lines: Vec<String> = Vec::new();
            while i < lines.len() {
                if let Some(inner) = strip_blockquote_prefix(lines[i]) {
                    if inner.trim().is_empty() {
                        quote_lines.push(String::new());
                    } else {
                        quote_lines.push(render_inline(inner, 0, false));
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            let body = collapse_triple_newlines(&quote_lines.join("\n"));
            items.push(Item::Block {
                kind: BlockKind::Blockquote,
                html: format!("<blockquote>{body}</blockquote>"),
            });
            continue;
        }

        // 4. Markdown pipe table -> aligned monospace <pre>...</pre>.
        if let Some((table_html, next_i)) = parse_table_at(&lines, i) {
            items.push(Item::Block {
                kind: BlockKind::Table,
                html: table_html,
            });
            i = next_i;
            continue;
        }

        // 5. Horizontal rule (--- / ***).
        if is_horizontal_rule(line) {
            items.push(Item::Block {
                kind: BlockKind::HorizontalRule,
                html: String::from("──────"),
            });
            i += 1;
            continue;
        }

        // 6. Heading (# .. ######).
        if let Some(heading) = parse_heading(line) {
            items.push(Item::Block {
                kind: BlockKind::Heading,
                html: format!("<b>{}</b>", render_inline(heading, 0, false)),
            });
            i += 1;
            continue;
        }

        // 7. Contiguous list items (unordered - / * / + and ordered \d+. / \d+) ).
        if let Some(first_item) = render_list_line(line) {
            let mut list_lines = vec![first_item];
            i += 1;
            while i < lines.len() {
                if let Some(next_item) = render_list_line(lines[i]) {
                    list_lines.push(next_item);
                    i += 1;
                } else if let Some(cont) = render_list_continuation(&lines, i) {
                    list_lines.push(cont);
                    i += 1;
                } else {
                    break;
                }
            }
            items.push(Item::Block {
                kind: BlockKind::List,
                html: list_lines.join("\n"),
            });
            continue;
        }

        // 8. Normal paragraph line.
        items.push(Item::Block {
            kind: BlockKind::ParagraphLine,
            html: render_inline(line, 0, false),
        });
        i += 1;
    }

    let mut out = String::with_capacity(normalized.len());
    let mut prev_kind: Option<BlockKind> = None;
    let mut saw_blank = false;

    for item in items {
        match item {
            Item::Blank => {
                if prev_kind.is_some() {
                    saw_blank = true;
                }
            }
            Item::Block { kind, html } => {
                if let Some(prev) = prev_kind {
                    if saw_blank || needs_blank_line_around(prev) || needs_blank_line_around(kind) {
                        out.push_str("\n\n");
                    } else {
                        out.push('\n');
                    }
                }
                out.push_str(&html);
                prev_kind = Some(kind);
                saw_blank = false;
            }
        }
    }

    out
}

fn is_opening_fence(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let open_ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    if open_ticks >= 3 && !trimmed[open_ticks..].contains('`') {
        Some((open_ticks, &trimmed[open_ticks..]))
    } else {
        None
    }
}

fn is_closing_fence(line: &str, open_ticks: usize) -> bool {
    let trimmed = line.trim_start();
    let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    ticks >= open_ticks && trimmed[ticks..].trim().is_empty()
}

fn strip_blockquote_prefix(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("> ") {
        Some(rest)
    } else if trimmed == ">" {
        Some("")
    } else {
        None
    }
}

fn collapse_triple_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut newline_run = 0usize;
    for ch in s.chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                out.push('\n');
            }
        } else {
            newline_run = 0;
            out.push(ch);
        }
    }
    out
}

fn parse_table_row(line: &str) -> Option<Vec<String>> {
    if !line.contains('|') {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut raw_cells: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = trimmed.chars().peekable();
    let mut saw_unescaped_pipe = false;
    let mut ended_with_unescaped_pipe = false;

    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            current.push('|');
            ended_with_unescaped_pipe = false;
        } else if ch == '|' {
            raw_cells.push(std::mem::take(&mut current));
            saw_unescaped_pipe = true;
            ended_with_unescaped_pipe = true;
        } else {
            current.push(ch);
            ended_with_unescaped_pipe = false;
        }
    }
    raw_cells.push(current);

    if !saw_unescaped_pipe {
        return None;
    }

    let has_leading_pipe = trimmed.starts_with('|');
    let has_trailing_pipe = ended_with_unescaped_pipe;

    let start = usize::from(has_leading_pipe);
    let end = if has_trailing_pipe && raw_cells.len() > start {
        raw_cells.len() - 1
    } else {
        raw_cells.len()
    };

    let cells: Vec<String> = raw_cells[start..end]
        .iter()
        .map(|c| c.trim().to_string())
        .collect();

    if cells.is_empty() {
        return None;
    }
    if !has_leading_pipe && !has_trailing_pipe && cells.len() < 2 {
        return None;
    }
    Some(cells)
}

fn is_table_sep_cell(cell: &str) -> bool {
    if cell.is_empty() {
        return false;
    }
    let s = cell.strip_prefix(':').unwrap_or(cell);
    let s = s.strip_suffix(':').unwrap_or(s);
    !s.is_empty() && s.bytes().all(|b| b == b'-')
}

fn parse_table_at(lines: &[&str], start: usize) -> Option<(String, usize)> {
    if start + 1 >= lines.len() {
        return None;
    }
    let header_line = lines[start];
    if !header_line.contains('|') {
        return None;
    }
    let header_cells = parse_table_row(header_line)?;

    let sep_line = lines[start + 1];
    if !sep_line.contains('|') {
        return None;
    }
    let sep_cells = parse_table_row(sep_line)?;
    if !sep_cells.iter().all(|c| is_table_sep_cell(c)) {
        return None;
    }
    let has_three_dashes = sep_cells
        .iter()
        .any(|c| c.bytes().filter(|&b| b == b'-').count() >= 3);
    let sep_ok = sep_cells.len() == header_cells.len()
        || (sep_line.trim().starts_with('|') && has_three_dashes);
    if !sep_ok {
        return None;
    }

    let mut body_rows: Vec<Vec<String>> = Vec::new();
    let mut idx = start + 2;
    while idx < lines.len() {
        let line = lines[idx];
        if line.trim().is_empty()
            || !line.contains('|')
            || is_opening_fence(line).is_some()
            || parse_heading(line).is_some()
            || strip_blockquote_prefix(line).is_some()
            || is_horizontal_rule(line)
        {
            break;
        }
        let Some(row) = parse_table_row(line) else {
            break;
        };
        body_rows.push(row);
        idx += 1;
    }

    let ncols = std::iter::once(&header_cells)
        .chain(body_rows.iter())
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    if ncols == 0 {
        return None;
    }

    let mut rows: Vec<Vec<String>> = Vec::with_capacity(1 + body_rows.len());
    let mut header = header_cells;
    header.resize(ncols, String::new());
    rows.push(header);
    for mut row in body_rows {
        row.resize(ncols, String::new());
        rows.push(row);
    }

    let mut widths = vec![3usize; ncols];
    for row in &rows {
        for (col, cell) in row.iter().enumerate() {
            widths[col] = widths[col].max(cell.chars().count());
        }
    }

    let format_row = |row: &[String]| -> String {
        let mut line = String::new();
        for (col, cell) in row.iter().enumerate() {
            if col > 0 {
                line.push_str(" | ");
            }
            line.push_str(&escape_html(cell));
            if col + 1 < ncols {
                let pad = widths[col].saturating_sub(cell.chars().count());
                for _ in 0..pad {
                    line.push(' ');
                }
            }
        }
        line
    };

    let sep_row = widths
        .iter()
        .map(|&w| "-".repeat(w))
        .collect::<Vec<_>>()
        .join("-+-");

    let mut table_lines = Vec::with_capacity(rows.len() + 1);
    table_lines.push(format_row(&rows[0]));
    table_lines.push(sep_row);
    for row in &rows[1..] {
        table_lines.push(format_row(row));
    }

    let html = format!("<pre>{}</pre>", table_lines.join("\n"));
    Some((html, idx))
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut dash_count = 0usize;
    let mut star_count = 0usize;
    for ch in trimmed.chars() {
        match ch {
            '-' => dash_count += 1,
            '*' => star_count += 1,
            c if c.is_whitespace() => {}
            _ => return false,
        }
    }
    (dash_count >= 3 && star_count == 0) || (star_count >= 3 && dash_count == 0)
}

fn parse_heading(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.starts_with(' ') || rest.starts_with('\t') {
        let title = rest.trim();
        (!title.is_empty()).then_some(title)
    } else {
        None
    }
}

fn render_list_line(line: &str) -> Option<String> {
    if is_horizontal_rule(line) {
        return None;
    }
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let raw_indent = &line[..indent_len];
    let rest = &line[indent_len..];

    let indent: Cow<'_, str> = if raw_indent.contains('\t') {
        Cow::Owned(raw_indent.replace('\t', "  "))
    } else {
        Cow::Borrowed(raw_indent)
    };

    if let Some(item) = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
    {
        return Some(format!("{indent}• {}", render_inline(item, 0, false)));
    }

    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digits) {
        let after_digits = &rest[digits..];
        if after_digits.starts_with('.') || after_digits.starts_with(')') {
            let after_delim = &after_digits[1..];
            if after_delim.starts_with([' ', '\t']) {
                let marker = &rest[..digits + 1];
                let item = &after_delim[1..];
                return Some(format!(
                    "{indent}{marker} {}",
                    render_inline(item, 0, false)
                ));
            }
        }
    }

    None
}

/// Renders `lines[idx]` as a continuation of the current list item when it is an indented
/// (>= 2 spaces or a tab) non-blank line that is not itself a list item, fence, blockquote,
/// heading, table or horizontal rule. Indentation is preserved (tabs -> 2 spaces).
fn render_list_continuation(lines: &[&str], idx: usize) -> Option<String> {
    let line = lines[idx];
    if line.trim().is_empty() {
        return None;
    }
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let raw_indent = &line[..indent_len];
    if !(raw_indent.contains('\t') || indent_len >= 2) {
        return None;
    }
    if render_list_line(line).is_some()
        || is_opening_fence(line).is_some()
        || strip_blockquote_prefix(line).is_some()
        || parse_heading(line).is_some()
        || is_horizontal_rule(line)
        || parse_table_at(lines, idx).is_some()
    {
        return None;
    }
    let indent = raw_indent.replace('\t', "  ");
    Some(format!(
        "{indent}{}",
        render_inline(&line[indent_len..], 0, false)
    ))
}

fn render_inline(s: &str, depth: usize, in_link: bool) -> String {
    if depth >= 8 {
        return escape_html(s);
    }

    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;

    while i < s.len() {
        // 1. Inline code span (`...`).
        if bytes[i] == b'`' {
            let n = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_closing_backticks(s, i + n, n) {
                let mut inner = &s[i + n..close];
                if n >= 2
                    && inner.starts_with(' ')
                    && inner.ends_with(' ')
                    && inner.len() >= 2
                    && inner.bytes().any(|b| b != b' ')
                {
                    inner = &inner[1..inner.len() - 1];
                }
                if !inner.is_empty() {
                    out.push_str("<code>");
                    out.push_str(&escape_html(inner));
                    out.push_str("</code>");
                    i = close + n;
                    continue;
                }
            }
            out.push_str(&s[i..i + n]);
            i += n;
            continue;
        }

        // 2. Link ([text](url)).
        if !in_link && bytes[i] == b'[' {
            if let Some((close_bracket, close_paren)) = find_markdown_link(s, i) {
                let text = &s[i + 1..close_bracket];
                let url = s[close_bracket + 2..close_paren].trim();
                if !text.is_empty() && is_safe_http_url(url) {
                    out.push_str("<a href=\"");
                    out.push_str(&escape_html_attr(url));
                    out.push_str("\">");
                    out.push_str(&render_inline(text, depth + 1, true));
                    out.push_str("</a>");
                } else {
                    out.push_str(&escape_html(&s[i..=close_paren]));
                }
                i = close_paren + 1;
                continue;
            }
            out.push('[');
            i += 1;
            continue;
        }

        // 3. Strikethrough (~~...~~).
        if s[i..].starts_with("~~") {
            if s[i + 2..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
            {
                if let Some(close) = find_closing_fixed(s, i + 2, "~~") {
                    out.push_str("<s>");
                    out.push_str(&render_inline(&s[i + 2..close], depth + 1, in_link));
                    out.push_str("</s>");
                    i = close + 2;
                    continue;
                }
            }
            out.push_str("~~");
            i += 2;
            continue;
        }

        // 4. Bold + Italic (***...***); falls through to `**` if unclosed.
        if s[i..].starts_with("***") {
            if s[i + 3..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
            {
                if let Some(close) = find_closing_fixed(s, i + 3, "***") {
                    out.push_str("<b><i>");
                    out.push_str(&render_inline(&s[i + 3..close], depth + 1, in_link));
                    out.push_str("</i></b>");
                    i = close + 3;
                    continue;
                }
            }
        }

        // 5. Bold (**...**).
        if s[i..].starts_with("**") {
            if s[i + 2..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
            {
                if let Some(close) = find_closing_fixed(s, i + 2, "**") {
                    out.push_str("<b>");
                    out.push_str(&render_inline(&s[i + 2..close], depth + 1, in_link));
                    out.push_str("</b>");
                    i = close + 2;
                    continue;
                }
            }
            out.push_str("**");
            i += 2;
            continue;
        }

        // 6. Bold (__...__).
        if s[i..].starts_with("__") {
            let prev_ok = !s[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
            let next_ok = s[i + 2..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace());
            if prev_ok && next_ok {
                if let Some(close) = find_closing_double_underscore(s, i + 2) {
                    out.push_str("<b>");
                    out.push_str(&render_inline(&s[i + 2..close], depth + 1, in_link));
                    out.push_str("</b>");
                    i = close + 2;
                    continue;
                }
            }
            out.push_str("__");
            i += 2;
            continue;
        }

        // 7. Italic (*...*).
        if bytes[i] == b'*' {
            let next_ok = s[i + 1..]
                .chars()
                .next()
                .is_some_and(|c| c != '*' && !c.is_whitespace());
            if next_ok {
                if let Some(close) = find_closing_single_star(s, i + 1) {
                    out.push_str("<i>");
                    out.push_str(&render_inline(&s[i + 1..close], depth + 1, in_link));
                    out.push_str("</i>");
                    i = close + 1;
                    continue;
                }
            }
            out.push('*');
            i += 1;
            continue;
        }

        // 8. Italic (_..._), preserving snake_case identifiers.
        if bytes[i] == b'_' {
            let prev_ok = !s[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let next_ok = s[i + 1..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace() && c != '_');
            if prev_ok && next_ok {
                if let Some(close) = find_closing_single_underscore(s, i + 1) {
                    out.push_str("<i>");
                    out.push_str(&render_inline(&s[i + 1..close], depth + 1, in_link));
                    out.push_str("</i>");
                    i = close + 1;
                    continue;
                }
            }
            out.push('_');
            i += 1;
            continue;
        }

        // 9. Plain character (HTML-escaped).
        if let Some(ch) = s[i..].chars().next() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(ch),
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn find_closing_backticks(s: &str, start: usize, n: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut j = start;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let m = bytes[j..].iter().take_while(|&&b| b == b'`').count();
            if m == n {
                return Some(j);
            }
            j += m;
        } else {
            j += 1;
        }
    }
    None
}

fn find_markdown_link(s: &str, open_bracket: usize) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut j = open_bracket + 1;
    let mut bracket_depth = 1usize;
    let mut close_bracket = None;

    while j < s.len() {
        if bytes[j] == b'`' {
            let m = bytes[j..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_closing_backticks(s, j + m, m) {
                j = close + m;
            } else {
                j += m;
            }
            continue;
        }
        if bytes[j] == b'[' {
            bracket_depth += 1;
        } else if bytes[j] == b']' {
            bracket_depth -= 1;
            if bracket_depth == 0 {
                close_bracket = Some(j);
                break;
            }
        }
        if let Some(ch) = s[j..].chars().next() {
            j += ch.len_utf8();
        } else {
            break;
        }
    }

    let cb = close_bracket?;
    if bytes.get(cb + 1) != Some(&b'(') {
        return None;
    }

    let mut k = cb + 2;
    let mut paren_depth = 1usize;
    while k < s.len() {
        if bytes[k] == b'(' {
            paren_depth += 1;
        } else if bytes[k] == b')' {
            paren_depth -= 1;
            if paren_depth == 0 {
                return Some((cb, k));
            }
        }
        if let Some(ch) = s[k..].chars().next() {
            k += ch.len_utf8();
        } else {
            break;
        }
    }

    None
}

fn is_safe_http_url(url: &str) -> bool {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let bytes = url.as_bytes();
    let scheme_len = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        8
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        7
    } else {
        return false;
    };
    !url[scheme_len..].is_empty()
}

fn skip_inline_code_at(s: &str, j: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(j) != Some(&b'`') {
        return None;
    }
    let m = bytes[j..].iter().take_while(|&&b| b == b'`').count();
    Some(match find_closing_backticks(s, j + m, m) {
        Some(close) => close + m,
        None => j + m,
    })
}

fn find_closing_fixed(s: &str, start: usize, delim: &str) -> Option<usize> {
    let mut j = start;
    while j < s.len() {
        if let Some(next_j) = skip_inline_code_at(s, j) {
            j = next_j;
            continue;
        }
        if j > start && s[j..].starts_with(delim) {
            let end = if delim == "**" {
                let run = s[j..].bytes().take_while(|&b| b == b'*').count();
                if run >= 3 { j + run - 2 } else { j }
            } else {
                j
            };
            if end > start
                && s[..end]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_whitespace())
            {
                return Some(end);
            }
        }
        if let Some(ch) = s[j..].chars().next() {
            j += ch.len_utf8();
        } else {
            break;
        }
    }
    None
}

fn find_closing_double_underscore(s: &str, start: usize) -> Option<usize> {
    let mut j = start;
    while j < s.len() {
        if let Some(next_j) = skip_inline_code_at(s, j) {
            j = next_j;
            continue;
        }
        if j > start && s[j..].starts_with("__") {
            let prev_ok = s[..j]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace());
            let after_ok = !s[j + 2..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric());
            if prev_ok && after_ok {
                return Some(j);
            }
        }
        if let Some(ch) = s[j..].chars().next() {
            j += ch.len_utf8();
        } else {
            break;
        }
    }
    None
}

fn find_closing_single_star(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut j = start;
    while j < s.len() {
        if let Some(next_j) = skip_inline_code_at(s, j) {
            j = next_j;
            continue;
        }
        if s[j..].starts_with("**") {
            let run = s[j..].bytes().take_while(|&b| b == b'*').count();
            if run >= 3
                && j > start
                && s[..j]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_whitespace())
            {
                return Some(j + run - 1);
            }
            j += run;
            continue;
        }
        if j > start && bytes[j] == b'*' {
            let prev_ok = s[..j]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace() && c != '*');
            let after_ok = !s[j + 1..].chars().next().is_some_and(|c| c == '*');
            if prev_ok && after_ok {
                return Some(j);
            }
        }
        if let Some(ch) = s[j..].chars().next() {
            j += ch.len_utf8();
        } else {
            break;
        }
    }
    None
}

fn find_closing_single_underscore(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut j = start;
    while j < s.len() {
        if let Some(next_j) = skip_inline_code_at(s, j) {
            j = next_j;
            continue;
        }
        if s[j..].starts_with("__") {
            j += 2;
            continue;
        }
        if j > start && bytes[j] == b'_' {
            let prev_ok = s[..j]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace() && c != '_');
            let after_ok = !s[j + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            if prev_ok && after_ok {
                return Some(j);
            }
        }
        if let Some(ch) = s[j..].chars().next() {
            j += ch.len_utf8();
        } else {
            break;
        }
    }
    None
}

#[derive(Debug, Clone)]
struct OpenTag {
    name: &'static str,
    open_html: String,
}

fn supported_tag_name(raw_name: &str) -> Option<&'static str> {
    match raw_name {
        "b" => Some("b"),
        "i" => Some("i"),
        "s" => Some("s"),
        "u" => Some("u"),
        "code" => Some("code"),
        "pre" => Some("pre"),
        "a" => Some("a"),
        "blockquote" => Some("blockquote"),
        _ => None,
    }
}

fn parse_open_tag(token: &str) -> Option<OpenTag> {
    let inner = token.strip_prefix('<')?.strip_suffix('>')?;
    if inner.starts_with('/') || inner.ends_with('/') {
        return None;
    }
    let name_part = inner.split(|c: char| c.is_whitespace()).next()?;
    let name = supported_tag_name(name_part)?;
    Some(OpenTag {
        name,
        open_html: token.to_string(),
    })
}

fn parse_close_tag(token: &str) -> Option<&'static str> {
    let inner = token.strip_prefix("</")?.strip_suffix('>')?.trim();
    supported_tag_name(inner)
}

/// Splits an already-redacted HTML string containing Telegram HTML tags (`b`, `i`, `s`, `u`,
/// `code`, `pre`, `a`, `blockquote`) into chunks `<= max_chars` while closing and reopening
/// active tags cleanly across boundaries.
pub fn split_html_preserving_pre(html: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(1);
    if html.chars().count() <= limit {
        return vec![html.to_string()];
    }

    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    let mut has_content = false;
    let mut open_tags: Vec<OpenTag> = Vec::new();

    let flush_chunk = |chunks: &mut Vec<String>,
                       cur: &mut String,
                       cur_len: &mut usize,
                       has_content: &mut bool,
                       open_tags: &[OpenTag]| {
        append_closing(cur, open_tags);
        chunks.push(std::mem::take(cur));
        append_opening(cur, open_tags);
        *cur_len = cur.chars().count();
        *has_content = false;
    };

    // Tokenize into HTML tags (`<...>`) and text runs so tags/entities are never torn mid-token.
    let mut rest = html;
    while !rest.is_empty() {
        let token = if rest.starts_with('<') {
            if let Some(end) = rest.find('>') {
                let t = &rest[..=end];
                rest = &rest[end + 1..];
                t
            } else {
                let t = rest;
                rest = "";
                t
            }
        } else {
            let next_tag = rest.find('<').unwrap_or(rest.len());
            let t = &rest[..next_tag];
            rest = &rest[next_tag..];
            t
        };

        if token.starts_with('<') && token.ends_with('>') {
            let tlen = token.chars().count();
            if let Some(open_tag) = parse_open_tag(token) {
                let next_closing = closing_tags_len(&open_tags) + open_tag.name.len() + 3;
                if cur_len + tlen + next_closing > limit && has_content {
                    flush_chunk(
                        &mut chunks,
                        &mut cur,
                        &mut cur_len,
                        &mut has_content,
                        &open_tags,
                    );
                }
                cur.push_str(token);
                cur_len += tlen;
                open_tags.push(open_tag);
                continue;
            }
            if let Some(close_name) = parse_close_tag(token) {
                let close_pos = open_tags.iter().rposition(|t| t.name == close_name);
                let next_closing = match close_pos {
                    Some(pos) => {
                        closing_tags_len(&open_tags).saturating_sub(open_tags[pos].name.len() + 3)
                    }
                    None => closing_tags_len(&open_tags),
                };
                if cur_len + tlen + next_closing > limit && has_content {
                    flush_chunk(
                        &mut chunks,
                        &mut cur,
                        &mut cur_len,
                        &mut has_content,
                        &open_tags,
                    );
                }
                cur.push_str(token);
                cur_len += tlen;
                has_content = true;
                if let Some(pos) = open_tags.iter().rposition(|t| t.name == close_name) {
                    open_tags.remove(pos);
                }
                continue;
            }
            let closing_overhead = closing_tags_len(&open_tags);
            if cur_len + tlen + closing_overhead > limit && has_content {
                flush_chunk(
                    &mut chunks,
                    &mut cur,
                    &mut cur_len,
                    &mut has_content,
                    &open_tags,
                );
            }
            cur.push_str(token);
            cur_len += tlen;
            has_content = true;
            continue;
        }

        // Plain HTML text (may contain `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&#x27;`).
        // Keep entities intact.
        let mut idx = 0usize;
        while idx < token.len() {
            let slice = &token[idx..];
            let unit = if slice.starts_with("&amp;") {
                "&amp;"
            } else if slice.starts_with("&lt;") {
                "&lt;"
            } else if slice.starts_with("&gt;") {
                "&gt;"
            } else if slice.starts_with("&quot;") {
                "&quot;"
            } else if slice.starts_with("&#x27;") {
                "&#x27;"
            } else if let Some(ch) = slice.chars().next() {
                &slice[..ch.len_utf8()]
            } else {
                break;
            };
            let ulen = unit.chars().count();
            let closing_overhead = closing_tags_len(&open_tags);
            if cur_len + ulen + closing_overhead > limit && has_content {
                flush_chunk(
                    &mut chunks,
                    &mut cur,
                    &mut cur_len,
                    &mut has_content,
                    &open_tags,
                );
            }
            cur.push_str(unit);
            cur_len += ulen;
            has_content = true;
            idx += unit.len();
        }
    }

    if !cur.is_empty() {
        append_closing(&mut cur, &open_tags);
        chunks.push(cur);
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn closing_tags_len(open_tags: &[OpenTag]) -> usize {
    open_tags.iter().map(|t| t.name.len() + 3).sum()
}

fn append_closing(out: &mut String, open_tags: &[OpenTag]) {
    for tag in open_tags.iter().rev() {
        out.push_str("</");
        out.push_str(tag.name);
        out.push('>');
    }
}

fn append_opening(out: &mut String, open_tags: &[OpenTag]) {
    for tag in open_tags {
        out.push_str(&tag.open_html);
    }
}

/// Formats a short preview suitable for streaming `editMessageText` progress updates.
pub fn render_progress_html(raw: &str, bot_token: Option<&str>) -> String {
    let redacted = redact_for_telegram(raw, bot_token);
    let mut clipped = String::new();
    let mut count = 0usize;
    let budget = MAX_CHUNK_CHARS.saturating_sub(256);
    for ch in redacted.chars() {
        let w = escaped_char_len(ch);
        if count + w > budget {
            clipped.push_str("\n… (streaming)");
            break;
        }
        clipped.push(ch);
        count += w;
    }
    let html = markdown_to_telegram_html(&clipped);
    if html.chars().count() > MAX_CHUNK_CHARS {
        split_html_preserving_pre(&html, MAX_CHUNK_CHARS)
            .into_iter()
            .next()
            .unwrap_or_default()
    } else {
        html
    }
}

/// Decodes the entities produced by [`escape_html`] in a single left-to-right pass, so
/// `&amp;lt;` becomes the literal text `&lt;` (not `<`).
fn decode_html_entities(s: &str) -> String {
    const ENTITIES: [(&str, char); 6] = [
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&#x27;", '\''),
        ("&#39;", '\''),
    ];
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if let Some((ent, ch)) = ENTITIES.iter().find(|(ent, _)| rest.starts_with(ent)) {
            out.push(*ch);
            rest = &rest[ent.len()..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Converts Telegram HTML back into readable plain text.
///
/// Removes every `<...>` tag, turns `<a href="URL">TEXT</a>` into `TEXT (URL)` (just `TEXT`
/// when it equals the URL) and decodes `&amp; &lt; &gt; &quot; &#x27; &#39;`. An unterminated
/// `<` is kept literally. Never panics on arbitrary input.
pub fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    // (decoded href, byte offset in `out` where the link text starts)
    let mut links: Vec<(String, usize)> = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find('<') {
        out.push_str(&decode_html_entities(&rest[..pos]));
        let after = &rest[pos + 1..];
        let Some(end) = after.find('>') else {
            out.push('<');
            rest = after;
            break;
        };
        let tag = after[..end].trim();
        rest = &after[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            if name.trim().eq_ignore_ascii_case("a")
                && let Some((url, start)) = links.pop()
            {
                let text = out.get(start..).unwrap_or_default();
                if url.is_empty() || text == url {
                    // Nothing to append: link text already is the URL (or there is no URL).
                } else if text.trim().is_empty() {
                    out.push_str(&url);
                } else {
                    out.push_str(" (");
                    out.push_str(&url);
                    out.push(')');
                }
            }
        } else {
            let name = tag
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("");
            if name.eq_ignore_ascii_case("a") {
                let url = tag
                    .split_once("href=\"")
                    .and_then(|(_, v)| v.split_once('"'))
                    .map(|(v, _)| decode_html_entities(v))
                    .unwrap_or_default();
                links.push((url, out.len()));
            }
        }
    }
    out.push_str(&decode_html_entities(rest));
    out
}

/// Converts failed/malformed Telegram HTML into readable plain text, then escapes and splits it
/// safely for `parse_mode=HTML`.
///
/// Used when Telegram rejects a message with 400 "can't parse entities": tags are stripped
/// (links become `TEXT (URL)`) so the user never sees literal `&lt;b&gt;` markup. The input was
/// already redacted before Markdown conversion, so the plain text stays redacted too.
pub fn fallback_plain_html_chunks(failed_html: &str, max_chars: usize) -> Vec<String> {
    let escaped = escape_html(&html_to_plain_text(failed_html));
    split_html_preserving_pre(&escaped, max_chars)
}

/// Formats an interactive human-input (`Ask`) prompt for Telegram `parse_mode=HTML`.
///
/// Always redacts secrets first!
pub fn format_ask_html(question: &str, bot_token: Option<&str>) -> String {
    let redacted = redact_for_telegram(question, bot_token);
    let body = markdown_to_telegram_html(&redacted);
    let html = if body.is_empty() {
        String::from("❓ <b>Human Input Requested</b>")
    } else {
        format!("❓ <b>Human Input Requested</b>\n\n{body}")
    };
    if html.chars().count() > MAX_CHUNK_CHARS {
        split_html_preserving_pre(&html, MAX_CHUNK_CHARS)
            .into_iter()
            .next()
            .unwrap_or_default()
    } else {
        html
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_blocks_headings_lists_quotes_hr_and_fences() {
        let md = "# Title\r\n## Sub **bold**\r\n#hashtag\r\n- item 1\r\n  * nested *em*\r\n+ plus\r\n---\r\n***\r\n> q1\r\n>\r\n> q2 **ok**\r\n>5 not quote\r\n```rust\nlet x = 1 < 2;\n</pre></code>\n```";
        let html = markdown_to_telegram_html(md);
        assert!(html.contains("<b>Title</b>"));
        assert!(html.contains("<b>Sub <b>bold</b></b>"));
        assert!(html.contains("\n#hashtag\n"));
        assert!(html.contains("• item 1\n  • nested <i>em</i>\n• plus"));
        assert!(html.contains("──────\n──────"));
        assert!(html.contains("<blockquote>q1\n\nq2 <b>ok</b></blockquote>"));
        assert!(html.contains("&gt;5 not quote"));
        assert!(html.contains(
            "<pre><code class=\"language-rust\">let x = 1 &lt; 2;\n&lt;/pre&gt;&lt;/code&gt;</code></pre>"
        ));
    }

    #[test]
    fn markdown_unclosed_fence_and_unsafe_lang() {
        let html = markdown_to_telegram_html("```<script>\n*literal*\n");
        assert_eq!(html, "<pre><code>*literal*\n</code></pre>");
    }

    #[test]
    fn markdown_inline_formatting_and_snake_case() {
        let md = "my_snake_case_var _italic_ __bold__ **b *i* ~~s~~** ***bi*** `a**b` `` `x` ``";
        let html = markdown_to_telegram_html(md);
        assert_eq!(
            html,
            "my_snake_case_var <i>italic</i> <b>bold</b> <b>b <i>i</i> <s>s</s></b> <b><i>bi</i></b> <code>a**b</code> <code>`x`</code>"
        );
    }

    #[test]
    fn markdown_links_safe_and_unsafe_schemes() {
        let md = "[ok](https://example.com/a_(b)?x=1&y=\"2\") [bad](javascript:alert(1)) [data](data:text/html,hi) [rel](/etc/passwd) [nested [x](https://evil.com)](HTTPS://OK.COM)";
        let html = markdown_to_telegram_html(md);
        assert!(
            html.contains("<a href=\"https://example.com/a_(b)?x=1&amp;y=&quot;2&quot;\">ok</a>")
        );
        assert!(html.contains("[bad](javascript:alert(1))"));
        assert!(html.contains("[data](data:text/html,hi)"));
        assert!(html.contains("[rel](/etc/passwd)"));
        assert!(!html.contains("href=\"javascript:"));
        assert!(!html.contains("href=\"data:"));
        assert!(html.contains("<a href=\"HTTPS://OK.COM\">nested [x](https://evil.com)</a>"));
    }

    #[test]
    fn split_html_preserves_all_tags_attributes_and_entities() {
        let html = "<blockquote ><a href=\"https://example.com/path\"><b>hello &amp; world &lt;test&gt;</b></a></blockquote>";
        // Re-opened + closing tag overhead is ~73 chars, so the budget must leave room for text.
        let chunks = split_html_preserving_pre(html, 90);
        assert!(chunks.len() >= 2);
        for c in &chunks {
            assert!(c.chars().count() <= 90, "chunk too long: {c}");
            assert!(!c.ends_with("&am"));
            assert!(!c.ends_with("&amp"));
        }
        assert!(chunks[0].contains("<a href=\"https://example.com/path\"><b>"));
        assert!(chunks[0].ends_with("</b></a></blockquote>"));
        assert!(chunks[1].starts_with("<blockquote ><a href=\"https://example.com/path\"><b>"));
    }

    #[test]
    fn split_html_no_infinite_loop_when_open_tag_exceeds_limit() {
        let html = "<a href=\"https://example.com/very/long/url/exceeding/limit\">abc</a>";
        let chunks = split_html_preserving_pre(html, 25);
        assert!(!chunks.is_empty());
        assert!(chunks.concat().contains('a'));
    }

    #[test]
    fn render_progress_html_clips_before_rendering_and_closes_tags() {
        let raw = format!("```rust\n{}", "a".repeat(MAX_CHUNK_CHARS));
        let out = render_progress_html(&raw, None);
        assert!(out.chars().count() <= MAX_CHUNK_CHARS);
        assert!(out.starts_with("<pre><code class=\"language-rust\">"));
        assert!(out.contains("… (streaming)"));
        assert!(out.ends_with("</code></pre>"));
    }

    #[test]
    fn markdown_fences_nested_bold_italic_and_empty_heading() {
        let inline = markdown_to_telegram_html("```inline```");
        assert_eq!(inline, "<code>inline</code>");

        let fenced = markdown_to_telegram_html("````md\n```\ncode\n```\n````");
        assert_eq!(
            fenced,
            "<pre><code class=\"language-md\">```\ncode\n```</code></pre>"
        );

        let nested = markdown_to_telegram_html("**bold *italic***");
        assert_eq!(nested, "<b>bold <i>italic</i></b>");

        assert_eq!(markdown_to_telegram_html("#   "), "#   ");
    }

    /// Real agent reply that looked cluttered in Telegram before the converter (2026-12-11).
    const REAL_AGENT_REPLY: &str = "Tekrar okudum — bu gönderdiğin Telegram kaydı kök sebebi tamamen açığa çıkardı:\n\n1. **Onay mesajları tur bitene kadar bloke olup cevaptan SONRA toplu düşüyor:**\n   - Önce `[22:51]`'de benim cevabım gitmiş, **ardından** `apr_6` ve `[22:52]`'de `apr_7` toplu/gecikmeli düşmüş.\n   - 35s (`35001ms`) dolup zaman aşımına düştü. (`knowledge` ve `fleet exec` olaylarının sebebi bu!)\n2. **Geçersiz argümanlı çağrılar bile doğrulamadan önce onay üretmiş:**\n   - `apr_6` (`fleet {\"action\":\"exec\"}`) ve `apr_7` (`fleet {\"action\":\"exec\",\"selector\":\"efeserver-efeserver-fed0ce\"}`) eksik parametreli çağrılardı.\n\nBunu da 5. **kritik** bug olarak `bug_report`'a ekledim:\n\n- **`bug_52ff2c25848e`** (`critical` · `telegram / approvals / message-queue`) — *Telegram approval prompts arrive delayed/batched AFTER assistant reply* (`bug/005-telegram-approvals-delayed-after-reply-and-batched.md`)\n";

    #[test]
    fn real_agent_reply_renders_without_raw_markdown_markers() {
        let RenderedOutput::Chunks(chunks) =
            render_text(REAL_AGENT_REPLY, None, false, "reply.txt")
        else {
            panic!("expected chunks");
        };
        assert_eq!(chunks.len(), 1);
        let html = &chunks[0];
        if std::env::var_os("MH_DUMP_TG_SAMPLE").is_some() {
            println!("<<<TG_SAMPLE\n{html}\nTG_SAMPLE>>>");
        }
        // No raw Markdown markers survive outside of code spans.
        let outside_code: String = html
            .split("<code>")
            .enumerate()
            .map(|(i, part)| {
                if i == 0 {
                    part
                } else {
                    part.split_once("</code>")
                        .map(|(_, rest)| rest)
                        .unwrap_or("")
                }
            })
            .collect();
        assert!(!outside_code.contains("**"), "raw bold markers: {html}");
        assert!(!outside_code.contains('`'), "raw backticks: {html}");
        assert!(html.contains(
            "<b>Onay mesajları tur bitene kadar bloke olup cevaptan SONRA toplu düşüyor:</b>"
        ));
        assert!(html.contains("<b><code>bug_52ff2c25848e</code></b>"));
        assert!(html.contains("<code>fleet {\"action\":\"exec\"}</code>"));
        assert!(html.contains(
            "<i>Telegram approval prompts arrive delayed/batched AFTER assistant reply</i>"
        ));
        assert!(html.contains("• "));
        assert!(
            html.contains("çıkardı:\n\n1. <b>Onay"),
            "missing paragraph break before list: {html}"
        );
        assert!(
            html.contains("\n   • Önce "),
            "missing nested list indentation: {html}"
        );
        assert!(
            html.contains("\n\n• <b><code>bug_52ff2c25848e</code></b>"),
            "missing blank line before final bullet list: {html}"
        );
        assert!(!html.contains("\n\n\n"), "triple newline in output: {html}");
    }

    #[test]
    fn markdown_block_spacing_collapses_blanks_and_preserves_fences() {
        let md =
            "\n\n\nFirst para\n\n\n\nSecond para\n```txt\nline1\n\n\nline2\n```\nAfter\n\n   \n";
        let html = markdown_to_telegram_html(md);
        assert_eq!(
            html,
            "First para\n\nSecond para\n\n<pre><code class=\"language-txt\">line1\n\n\nline2</code></pre>\n\nAfter"
        );
        assert_eq!(markdown_to_telegram_html("   \n\n\t\n"), "");
    }

    #[test]
    fn markdown_mixed_ordered_and_unordered_lists_with_nesting_and_tabs() {
        let md = "Intro:\n1. First\n   - Nested space\n\t2) Nested tab\n* Bullet\n1234567890. Not a list\n\n- Next list\n* * *\n+ After hr";
        let html = markdown_to_telegram_html(md);
        assert_eq!(
            html,
            "Intro:\n\n1. First\n   • Nested space\n  2) Nested tab\n• Bullet\n\n1234567890. Not a list\n\n• Next list\n\n──────\n\n• After hr"
        );
    }

    #[test]
    fn markdown_blockquote_collapses_triple_newlines() {
        let md = "Before\n> line 1\n>\n>\n>   \n> line 2\nAfter";
        let html = markdown_to_telegram_html(md);
        assert_eq!(
            html,
            "Before\n\n<blockquote>line 1\n\nline 2</blockquote>\n\nAfter"
        );
    }

    #[test]
    fn markdown_pipe_tables_render_as_aligned_pre() {
        let md = "Summary:\n| Ad | Durum & Not |\n| :--- | ---: |\n| ağ | <ok> \\| iyi |\n| api | ok |\nDone";
        let html = markdown_to_telegram_html(md);
        assert_eq!(
            html,
            "Summary:\n\n<pre>Ad  | Durum &amp; Not\n----+------------\nağ  | &lt;ok&gt; | iyi\napi | ok</pre>\n\nDone"
        );

        let no_outer = "A | B\n--- | ---\n1 | 2\n# Heading";
        assert_eq!(
            markdown_to_telegram_html(no_outer),
            "<pre>A   | B\n----+----\n1   | 2</pre>\n\n<b>Heading</b>"
        );

        let not_a_table = "Not | table\n---";
        assert_eq!(
            markdown_to_telegram_html(not_a_table),
            "Not | table\n──────"
        );
    }

    #[test]
    fn fallback_plain_html_chunks_escapes_and_splits_safely() {
        let broken = "<b>unclosed & <script>x</script> ".repeat(4);
        let chunks = fallback_plain_html_chunks(&broken, 25);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 25, "chunk too long: {chunk}");
            assert!(!chunk.contains('<'));
            assert!(!chunk.contains('>'));
            assert!(!chunk.ends_with("&am"));
            assert!(!chunk.ends_with("&amp"));
            assert!(!chunk.ends_with("&l"));
            assert!(!chunk.ends_with("&lt"));
            assert!(!chunk.ends_with("&g"));
            assert!(!chunk.ends_with("&gt"));
        }
        let joined = chunks.concat();
        assert!(joined.contains("unclosed &amp; x"), "got: {joined}");
        assert!(!joined.contains("&lt;b&gt;"), "got: {joined}");
        assert!(!joined.contains("script"), "got: {joined}");
    }

    #[test]
    fn html_to_plain_text_strips_tags_and_decodes_entities() {
        assert_eq!(
            html_to_plain_text("<b>bold <i>it &amp; <code>c</code></i></b>"),
            "bold it & c"
        );
        assert_eq!(
            html_to_plain_text("see <a href=\"https://e.com/a?x=1&amp;y=2\">docs</a>!"),
            "see docs (https://e.com/a?x=1&y=2)!"
        );
        assert_eq!(
            html_to_plain_text("<a href=\"https://e.com\">https://e.com</a>"),
            "https://e.com"
        );
        assert_eq!(
            html_to_plain_text("&lt;b&gt; &quot;q&quot; &#x27;s&#39; &amp;lt;"),
            "<b> \"q\" 's' &lt;"
        );
        assert_eq!(html_to_plain_text("a < b ç"), "a < b ç");
        assert_eq!(html_to_plain_text("x <b>y</b> <"), "x y <");
        let pre = "<pre><code class=\"language-rust\">fn a() {\n    1 &lt; 2\n}</code></pre>";
        assert_eq!(html_to_plain_text(pre), "fn a() {\n    1 < 2\n}");
        assert_eq!(html_to_plain_text(""), "");
        assert_eq!(html_to_plain_text("<>çş&"), "çş&");
    }

    #[test]
    fn fallback_plain_html_chunks_renders_readable_text_from_converted_markdown() {
        let md = "**Başlık** ve `kod` bkz. [doc](https://example.com/x)\n- bir\n- iki";
        let html = markdown_to_telegram_html(md);
        let chunks = fallback_plain_html_chunks(&html, 30);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 30, "chunk too long: {chunk}");
            assert!(!chunk.contains('<') && !chunk.contains('>'));
        }
        let joined = chunks.concat();
        assert!(!joined.contains("&lt;b&gt;"), "got: {joined}");
        for word in [
            "Başlık",
            "kod",
            "doc",
            "https://example.com/x",
            "• bir",
            "• iki",
        ] {
            assert!(joined.contains(word), "missing {word}: {joined}");
        }

        let single = fallback_plain_html_chunks(&html, MAX_CHUNK_CHARS);
        assert_eq!(single.len(), 1);
        assert!(single[0].contains("doc (https://example.com/x)"));
    }

    #[test]
    fn markdown_list_continuation_lines_stay_inside_list() {
        assert_eq!(
            markdown_to_telegram_html("1. **Başlık**\n   açıklama satırı\n2. İkinci\n\nSonra"),
            "1. <b>Başlık</b>\n   açıklama satırı\n2. İkinci\n\nSonra"
        );
        assert_eq!(
            markdown_to_telegram_html("- a\n\tdevam *x*\n- b"),
            "• a\n  devam <i>x</i>\n• b"
        );
        assert_eq!(
            markdown_to_telegram_html("- a\nparagraf"),
            "• a\n\nparagraf"
        );
        assert_eq!(
            markdown_to_telegram_html("- a\n  > q"),
            "• a\n\n<blockquote>q</blockquote>"
        );
    }

    #[test]
    fn format_ask_html_redacts_renders_and_clips() {
        assert_eq!(
            format_ask_html("   \n\t ", None),
            "❓ <b>Human Input Requested</b>"
        );

        let ask = format_ask_html(
            "Approve token `tok_secret_value_123` for **deploy**?",
            Some("tok_secret_value_123"),
        );
        assert!(ask.starts_with("❓ <b>Human Input Requested</b>\n\n"));
        assert!(!ask.contains("tok_secret_value_123"));
        assert!(ask.contains("<b>deploy</b>"));

        let long_q = format!("**{}**", "x".repeat(MAX_CHUNK_CHARS + 500));
        let clipped = format_ask_html(&long_q, None);
        assert!(clipped.chars().count() <= MAX_CHUNK_CHARS);
        assert!(clipped.starts_with("❓ <b>Human Input Requested</b>\n\n<b>"));
        assert!(clipped.ends_with("</b>"));
    }
}
