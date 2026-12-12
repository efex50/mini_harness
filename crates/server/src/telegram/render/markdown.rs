//! Markdown -> Telegram-HTML converter (`parse_mode=HTML`), block layer.
//!
//! Split out of `render.rs`; the public entry point is re-exported as
//! `crate::telegram::render::markdown_to_telegram_html`. Inline syntax (emphasis, links,
//! footnote references, typography, ...) lives in `markdown_inline.rs`; this module decides
//! the block structure and joins the blocks.
//!
//! Pipeline:
//! 1. [`prepass`] removes link/footnote/abbreviation definitions (they may appear anywhere).
//! 2. A line-driven loop turns the remaining lines into [`Item`]s (fenced/indented code,
//!    quotes, containers, definition lists, tables, rules, headings, lists, paragraph lines).
//! 3. The items are joined: blank line around multi-line blocks, single `\n` between
//!    consecutive paragraph lines / headings / rules, never `\n\n\n`.
//! 4. An appendix with footnotes and abbreviations is appended when any exist.
//!
//! Telegram HTML limits honoured here: only `b i u s tg-spoiler a code pre blockquote` tags,
//! no nested blockquotes, no `<pre>` inside blockquotes, every tag balanced.

use std::borrow::Cow;

use super::escape_html;
use super::markdown_inline::{Footnote, InlineCtx, render_inline, superscript_number};

mod deflist;
mod list;
mod prepass;
mod quote;
mod table;

#[cfg(test)]
mod tests_block;
#[cfg(test)]
mod tests_inline;

/// Footnote bodies rendered at most this many times (guards against runaway inline footnotes).
const MAX_FOOTNOTES: usize = 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    CodeFence,
    Table,
    Blockquote,
    List,
    DefList,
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
        BlockKind::List
            | BlockKind::DefList
            | BlockKind::Blockquote
            | BlockKind::CodeFence
            | BlockKind::Table
    )
}

/// What precedes the current line (decides whether a 4-space indent means code).
enum Prev {
    /// Directly after a paragraph line: the indented line continues the paragraph.
    Adjacent,
    /// Document start, after a blank line or after a non-paragraph block: indented code.
    CodeAllowed,
    /// After a list / definition list: never code.
    AfterList,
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

    let mut ctx = InlineCtx::new();
    let pre = prepass::run(&normalized, &mut ctx);
    let lines: &[&str] = &pre.lines;
    let n = lines.len();
    let mut items: Vec<Item> = Vec::with_capacity(n);
    let mut i = 0usize;

    while i < n {
        let line = lines[i];

        // 1. Fenced code block (``` or ~~~).
        if let Some(fence) = fence_open(line) {
            let (html, next) = render_fence(lines, i, &fence);
            push_block(&mut items, BlockKind::CodeFence, html);
            i = next.max(i + 1);
            continue;
        }

        // 2. Blank line outside fenced code blocks.
        if line.trim().is_empty() {
            items.push(Item::Blank);
            i += 1;
            continue;
        }

        // 3. Custom container (::: name ... :::).
        if let Some(open) = container_open(line) {
            let (html, next) = quote::render_container(lines, i, &open, &mut ctx);
            push_block(&mut items, BlockKind::Blockquote, html);
            i = next.max(i + 1);
            continue;
        }

        // 4. Lines indented by >= 4 columns: paragraph continuation or indented code.
        if leading_indent(line).0 >= 4 {
            match prev_state(&items) {
                Prev::Adjacent => {
                    let html = render_paragraph_line(line, &mut ctx);
                    push_block(&mut items, BlockKind::ParagraphLine, html);
                    i += 1;
                    continue;
                }
                Prev::CodeAllowed => {
                    let (html, next) = render_indented_code(lines, i);
                    push_block(&mut items, BlockKind::CodeFence, html);
                    i = next.max(i + 1);
                    continue;
                }
                Prev::AfterList => {}
            }
        }

        // 5. Blockquote (> ..., >> ..., > > ...), flattened into a single <blockquote>.
        if parse_quote_line(line).is_some() {
            let mut inner: Vec<(usize, &str)> = Vec::new();
            while i < n {
                let Some(parsed) = parse_quote_line(lines[i]) else {
                    break;
                };
                inner.push(parsed);
                i += 1;
            }
            match quote::render_quote(&inner, &mut ctx) {
                Some(html) => push_block(&mut items, BlockKind::Blockquote, html),
                None => items.push(Item::Blank),
            }
            continue;
        }

        // 6. Definition list: `: definition` after a paragraph line (the term).
        if deflist_marker_text(line).is_some()
            && let Some(term_html) = take_deflist_term(&mut items)
        {
            let (html, next) = deflist::parse_deflist(lines, i, &term_html, &mut ctx);
            push_block(&mut items, BlockKind::DefList, html);
            i = next.max(i + 1);
            continue;
        }

        // 7. Markdown pipe table -> aligned monospace <pre>...</pre>.
        if let Some((html, next)) = table::parse_table_at(lines, i) {
            push_block(&mut items, BlockKind::Table, html);
            i = next.max(i + 1);
            continue;
        }

        // 8. Horizontal rule (---, ***, ___, also with spaces).
        if is_horizontal_rule(line) {
            push_block(
                &mut items,
                BlockKind::HorizontalRule,
                String::from("──────"),
            );
            i += 1;
            continue;
        }

        // 9. ATX heading (# .. ######).
        if let Some(heading) = parse_heading(line) {
            let html = format!("<b>{}</b>", render_inline(heading, &mut ctx));
            push_block(&mut items, BlockKind::Heading, html);
            i += 1;
            continue;
        }

        // 10. Setext underline (===) directly under a paragraph line.
        if is_setext_underline(line)
            && let Some(Item::Block { kind, html }) = items.last_mut()
            && *kind == BlockKind::ParagraphLine
        {
            *html = format!("<b>{html}</b>");
            *kind = BlockKind::Heading;
            i += 1;
            continue;
        }

        // 11. Lists (unordered - / * / + and ordered \d{1,9}[.)]), nested by indentation.
        if list::is_list_start(line) {
            let (html, next) = list::parse_list(lines, i, &mut ctx);
            push_block(&mut items, BlockKind::List, html);
            i = next.max(i + 1);
            continue;
        }

        // 12. Normal paragraph line.
        let html = render_paragraph_line(line, &mut ctx);
        push_block(&mut items, BlockKind::ParagraphLine, html);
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

    if let Some(appendix) = render_appendix(&mut ctx, &pre.footnote_order, &pre.abbreviations) {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&appendix);
    }

    out
}

fn push_block(items: &mut Vec<Item>, kind: BlockKind, html: String) {
    items.push(Item::Block { kind, html });
}

// ---------------------------------------------------------------------------------------
// Line helpers
// ---------------------------------------------------------------------------------------

/// Leading whitespace of `line`: `(columns, byte_len)`. A tab advances to the next multiple
/// of four columns.
fn leading_indent(line: &str) -> (usize, usize) {
    let mut col = 0usize;
    let mut bytes = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => col += 1,
            b'\t' => col += 4 - col % 4,
            _ => break,
        }
        bytes += 1;
    }
    (col, bytes)
}

/// Removes up to `cols` columns of leading whitespace (a tab may overshoot).
fn dedent_cols(line: &str, cols: usize) -> &str {
    let mut col = 0usize;
    let mut cut = 0usize;
    for b in line.bytes() {
        if col >= cols {
            break;
        }
        match b {
            b' ' => col += 1,
            b'\t' => col += 4 - col % 4,
            _ => break,
        }
        cut += 1;
    }
    &line[cut..]
}

/// Removes up to `n` leading space/tab bytes.
fn strip_indent(line: &str, n: usize) -> &str {
    let cut = line
        .bytes()
        .take(n)
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &line[cut..]
}

fn prev_state(items: &[Item]) -> Prev {
    let mut blank = false;
    for item in items.iter().rev() {
        match item {
            Item::Blank => blank = true,
            Item::Block { kind, .. } => {
                return match kind {
                    BlockKind::ParagraphLine if !blank => Prev::Adjacent,
                    BlockKind::List | BlockKind::DefList => Prev::AfterList,
                    _ => Prev::CodeAllowed,
                };
            }
        }
    }
    Prev::CodeAllowed
}

fn render_paragraph_line(line: &str, ctx: &mut InlineCtx) -> String {
    if is_empty_heading(line) {
        // An empty ATX heading (`#   `) stays literal text, trailing blanks included.
        return render_inline(line.trim_start(), ctx);
    }
    render_inline(line.trim(), ctx)
}

fn is_empty_heading(line: &str) -> bool {
    let t = line.trim_start();
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && !t[hashes..].is_empty() && t[hashes..].trim().is_empty()
}

// ---------------------------------------------------------------------------------------
// Fenced / indented code
// ---------------------------------------------------------------------------------------

/// An opening code fence (``` or ~~~, 3+ characters).
struct FenceOpen<'a> {
    /// Leading whitespace in bytes (content lines are dedented by this much).
    indent_bytes: usize,
    ch: u8,
    len: usize,
    /// Text after the fence run (info string).
    info: &'a str,
}

/// A fence opener. The info string must not contain the fence character, so `inline` code
/// spans such as "```x```" and strikethrough such as "~~~x~~~" are not fences.
fn fence_open(line: &str) -> Option<FenceOpen<'_>> {
    let (_, bytes) = leading_indent(line);
    let rest = &line[bytes..];
    let ch = *rest.as_bytes().first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == ch).count();
    if len < 3 {
        return None;
    }
    let info = &rest[len..];
    if info.contains(ch as char) {
        return None;
    }
    Some(FenceOpen {
        indent_bytes: bytes,
        ch,
        len,
        info,
    })
}

fn is_closing_fence(line: &str, ch: u8, len: usize) -> bool {
    let (_, bytes) = leading_indent(line);
    let rest = &line[bytes..];
    let run = rest.bytes().take_while(|&b| b == ch).count();
    run >= len && rest[run..].trim().is_empty()
}

/// Renders the fence opened at `lines[start]`; unclosed fences run to the end of input.
fn render_fence(lines: &[&str], start: usize, fence: &FenceOpen<'_>) -> (String, usize) {
    let lang = fence.info.split_whitespace().next().unwrap_or("");
    let valid_lang = !lang.is_empty()
        && lang.len() <= 32
        && lang
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'));
    let mut html = if valid_lang {
        format!("<pre><code class=\"language-{lang}\">")
    } else {
        String::from("<pre><code>")
    };
    let mut i = start + 1;
    let mut code = String::new();
    let mut first = true;
    while i < lines.len() {
        if is_closing_fence(lines[i], fence.ch, fence.len) {
            i += 1;
            break;
        }
        if !first {
            code.push('\n');
        }
        first = false;
        code.push_str(strip_indent(lines[i], fence.indent_bytes));
        i += 1;
    }
    html.push_str(&escape_html(&code));
    html.push_str("</code></pre>");
    (html, i)
}

/// Indented code: consecutive lines indented by >= 4 columns (blank lines in between are
/// kept, trailing blank lines are not consumed). Rendered as `<pre>`.
fn render_indented_code(lines: &[&str], start: usize) -> (String, usize) {
    let n = lines.len();
    let mut last = start;
    let mut j = start;
    while j < n {
        let l = lines[j];
        if l.trim().is_empty() {
            j += 1;
        } else if leading_indent(l).0 >= 4 {
            last = j;
            j += 1;
        } else {
            break;
        }
    }
    let code: Vec<&str> = lines[start..=last]
        .iter()
        .map(|&l| {
            if l.trim().is_empty() {
                ""
            } else {
                dedent_cols(l, 4)
            }
        })
        .collect();
    (
        format!("<pre>{}</pre>", escape_html(&code.join("\n"))),
        last + 1,
    )
}

// ---------------------------------------------------------------------------------------
// Headings, rules, quotes, containers, definition lists
// ---------------------------------------------------------------------------------------

/// `# .. ######` followed by space/tab; the optional closing `#` run is removed. An empty
/// heading yields `None` (it stays literal text).
fn parse_heading(line: &str) -> Option<&str> {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return None;
    }
    let trimmed = &line[bytes..];
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !(rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    let title = rest.trim();
    let stripped = title.trim_end_matches('#');
    let title = if stripped.len() == title.len() {
        title
    } else if stripped.is_empty() {
        ""
    } else if stripped.ends_with([' ', '\t']) {
        stripped.trim_end()
    } else {
        title
    };
    (!title.is_empty()).then_some(title)
}

/// Three or more `-`, `*` or `_` (one kind only), spaces/tabs allowed in between.
fn is_horizontal_rule(line: &str) -> bool {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return false;
    }
    let rest = line[bytes..].trim_end();
    let Some(&first) = rest.as_bytes().first() else {
        return false;
    };
    if !matches!(first, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for b in rest.bytes() {
        if b == first {
            count += 1;
        } else if b != b' ' && b != b'\t' {
            return false;
        }
    }
    count >= 3
}

/// A line of only `=` (3+) used as setext heading underline.
fn is_setext_underline(line: &str) -> bool {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return false;
    }
    let rest = line[bytes..].trim_end();
    rest.len() >= 3 && rest.bytes().all(|b| b == b'=')
}

/// Parses a quote line: up to 3 spaces of indent, then one or more `>` markers optionally
/// separated by a single space/tab, followed by space/tab or end of line. Returns the quote
/// depth and the inner text (`>5` is not a quote).
fn parse_quote_line(line: &str) -> Option<(usize, &str)> {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return None;
    }
    let mut rest = &line[bytes..];
    let mut depth = 0usize;
    loop {
        rest = rest.strip_prefix('>')?;
        depth += 1;
        match rest.as_bytes().first() {
            None => return Some((depth, "")),
            Some(b'>') => continue,
            Some(b' ') | Some(b'\t') => {
                let after = &rest[1..];
                if after.starts_with('>') {
                    rest = after;
                    continue;
                }
                return Some((depth, after));
            }
            Some(_) => return None,
        }
    }
}

/// An opening `::: name [title]` container line.
struct ContainerOpen<'a> {
    name: &'a str,
    title: &'a str,
}

fn container_open(line: &str) -> Option<ContainerOpen<'_>> {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return None;
    }
    let rest = &line[bytes..];
    let colons = rest.bytes().take_while(|&b| b == b':').count();
    if colons < 3 {
        return None;
    }
    let after = rest[colons..].trim_start_matches([' ', '\t']);
    let name_len = after
        .bytes()
        .take_while(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        .count();
    if name_len == 0 {
        return None;
    }
    Some(ContainerOpen {
        name: &after[..name_len],
        title: after[name_len..].trim(),
    })
}

/// A line of only `:::` (3+ colons).
fn is_container_close(line: &str) -> bool {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return false;
    }
    let rest = line[bytes..].trim_end();
    rest.len() >= 3 && rest.bytes().all(|b| b == b':')
}

/// `^ {0,3}[:~][ \t]+\S`: returns the definition text after the marker.
fn deflist_marker_text(line: &str) -> Option<&str> {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return None;
    }
    let rest = &line[bytes..];
    let rest = rest.strip_prefix(':').or_else(|| rest.strip_prefix('~'))?;
    let text = rest.trim_start_matches([' ', '\t']);
    if text.len() == rest.len() || text.trim().is_empty() {
        return None;
    }
    Some(text.trim_end())
}

/// Removes and returns the rendered paragraph line that serves as definition-list term:
/// the last item, optionally separated from the marker by at most one blank line.
fn take_deflist_term(items: &mut Vec<Item>) -> Option<String> {
    let blanks = items
        .iter()
        .rev()
        .take(2)
        .take_while(|it| matches!(it, Item::Blank))
        .count();
    if blanks > 1 {
        return None;
    }
    let idx = items.len().checked_sub(blanks)?;
    if idx == 0 {
        return None;
    }
    if !matches!(
        items.get(idx - 1),
        Some(Item::Block {
            kind: BlockKind::ParagraphLine,
            ..
        })
    ) {
        return None;
    }
    items.truncate(idx);
    match items.pop() {
        Some(Item::Block { html, .. }) => Some(html),
        _ => None,
    }
}

/// True when `lines[idx]` starts a block that ends a list item / definition continuation
/// (fence, quote, heading, rule, container, table, or an ordered-marker-looking line).
fn interrupts_item(lines: &[&str], idx: usize) -> bool {
    let Some(&line) = lines.get(idx) else {
        return true;
    };
    fence_open(line).is_some()
        || parse_quote_line(line).is_some()
        || parse_heading(line).is_some()
        || is_horizontal_rule(line)
        || container_open(line).is_some()
        || list::looks_like_ordered_marker(line)
        || table::is_table_start(lines, idx)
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

// ---------------------------------------------------------------------------------------
// Appendix (footnotes + abbreviations)
// ---------------------------------------------------------------------------------------

/// Builds the trailing `──────` block with footnotes (in order of first use, unreferenced
/// definitions last) and abbreviations; `None` when there is nothing to show.
fn render_appendix(
    ctx: &mut InlineCtx,
    footnote_order: &[String],
    abbreviations: &[(String, String)],
) -> Option<String> {
    // Unreferenced definitions are still shown, numbered after the referenced ones.
    for label in footnote_order {
        let _ = ctx.footnote_number(label);
    }

    let mut foot_lines: Vec<String> = Vec::new();
    let mut idx = 0usize;
    // Rendering a body may register further (inline) footnotes, so re-check the length.
    while idx < ctx.footnotes.len() && idx < MAX_FOOTNOTES {
        let raw = match &ctx.footnotes[idx] {
            Footnote::Defined(label) => ctx.footnote_defs.get(label).cloned().unwrap_or_default(),
            Footnote::Inline(raw) => raw.clone(),
        };
        let body = render_footnote_body(&raw, ctx);
        let line = format!("{} {body}", superscript_number(idx + 1));
        foot_lines.push(line.trim_end().to_string());
        idx += 1;
    }

    let mut abbr_lines: Vec<String> = Vec::with_capacity(abbreviations.len());
    for (abbr, expansion) in abbreviations {
        abbr_lines.push(format!(
            "{} — {}",
            escape_html(abbr),
            render_inline(expansion, ctx)
        ));
    }

    if foot_lines.is_empty() && abbr_lines.is_empty() {
        return None;
    }
    let mut tail = String::from("──────");
    if !foot_lines.is_empty() {
        tail.push('\n');
        tail.push_str(&foot_lines.join("\n"));
    }
    if !abbr_lines.is_empty() {
        if !foot_lines.is_empty() {
            tail.push('\n');
        }
        tail.push('\n');
        tail.push_str(&abbr_lines.join("\n"));
    }
    Some(tail)
}

/// Renders a footnote body (raw Markdown, paragraphs split on a blank line): every line goes
/// through the inline renderer, paragraphs after the first are indented by two spaces.
fn render_footnote_body(raw: &str, ctx: &mut InlineCtx) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut first = true;
    for para in raw.split("\n\n") {
        if para.trim().is_empty() {
            continue;
        }
        let indent = if first { "" } else { "  " };
        for line in para.split('\n') {
            if line.trim().is_empty() {
                continue;
            }
            out.push(format!("{indent}{}", render_inline(line.trim(), ctx)));
        }
        first = false;
    }
    out.join("\n")
}
