//! List blocks: marker parsing, nesting via a stack of frames, glyphs and continuation lines.
//!
//! Nesting model: every open list level is a [`Frame`] `(marker_col, content_col, ordered,
//! delimiter, next_number)`. A new item at column `c` is a *child* of the top frame iff
//! `c >= min(top.content_col, top.marker_col + 2)`; otherwise frames whose marker column is
//! greater than `c` are popped and the item becomes a *sibling* of the remaining top frame
//! (or starts a fresh frame when the kind of list differs). Tabs advance to the next multiple
//! of four columns.

use super::super::markdown_inline::{InlineCtx, render_inline};
use super::{interrupts_item, is_horizontal_rule, leading_indent};

/// Maximum visual nesting depth (deeper levels keep the depth-8 indentation).
const MAX_DEPTH: usize = 8;

/// A parsed list marker line.
pub(super) struct Marker<'a> {
    /// Column of the marker character.
    pub(super) marker_col: usize,
    /// Column where the item content starts.
    pub(super) content_col: usize,
    pub(super) ordered: bool,
    /// Author-written number (ordered lists only, otherwise 0).
    pub(super) number: u64,
    /// `.`/`)` for ordered markers, the bullet character otherwise.
    pub(super) delim: char,
    /// Item text after the marker (trailing whitespace removed).
    pub(super) text: &'a str,
}

struct Frame {
    marker_col: usize,
    content_col: usize,
    ordered: bool,
    delim: char,
    next_number: u64,
}

enum Place {
    New,
    Child,
    Sibling,
    Replace,
}

/// Parses `-`/`*`/`+` and `\d{1,9}[.)]` markers followed by a space or tab.
pub(super) fn parse_list_marker(line: &str) -> Option<Marker<'_>> {
    let (marker_col, bytes) = leading_indent(line);
    let rest = &line[bytes..];
    let first = *rest.as_bytes().first()?;
    let (ordered, number, delim, marker_len) = match first {
        b'-' | b'*' | b'+' => (false, 0u64, first as char, 1usize),
        b'0'..=b'9' => {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 9 {
                return None;
            }
            let d = *rest.as_bytes().get(digits)?;
            if d != b'.' && d != b')' {
                return None;
            }
            let number = rest[..digits].parse::<u64>().ok()?;
            (true, number, d as char, digits + 1)
        }
        _ => return None,
    };
    let after = &rest[marker_len..];
    let ws = after
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if ws == 0 {
        return None;
    }
    let after_marker_col = marker_col + marker_len;
    let mut col = after_marker_col;
    for b in after.bytes().take(ws) {
        if b == b'\t' {
            col += 4 - col % 4;
        } else {
            col += 1;
        }
    }
    let content_col = if col - after_marker_col > 4 {
        after_marker_col + 1
    } else {
        col
    };
    Some(Marker {
        marker_col,
        content_col,
        ordered,
        number,
        delim,
        text: after[ws..].trim_end(),
    })
}

/// A list item line (horizontal rules such as `* * *` / `- - -` are not items).
pub(super) fn item_at(line: &str) -> Option<Marker<'_>> {
    if is_horizontal_rule(line) {
        None
    } else {
        parse_list_marker(line)
    }
}

/// True when `line` starts a list item.
pub(super) fn is_list_start(line: &str) -> bool {
    item_at(line).is_some()
}

/// `\d+[.)]` followed by a space/tab with *any* digit count. Lines like this never continue a
/// list item lazily, even when they are too long to be a real marker (`1234567890. x`).
pub(super) fn looks_like_ordered_marker(line: &str) -> bool {
    let (_, bytes) = leading_indent(line);
    let rest = &line[bytes..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let after = &rest.as_bytes()[digits..];
    matches!(after.first(), Some(b'.') | Some(b')'))
        && matches!(after.get(1), Some(b' ') | Some(b'\t'))
}

/// Bullet glyph by nesting depth (`•`, `◦`, `▪`, repeating).
pub(super) fn bullet_glyph(depth: usize) -> &'static str {
    match depth % 3 {
        0 => "•",
        1 => "◦",
        _ => "▪",
    }
}

fn new_frame(m: &Marker<'_>) -> Frame {
    Frame {
        marker_col: m.marker_col,
        content_col: m.content_col,
        ordered: m.ordered,
        delim: m.delim,
        next_number: m.number.saturating_add(1),
    }
}

/// Updates the frame stack for item `m`; returns `(depth, number)` where `number` is the
/// number to display for ordered items.
fn place_item(stack: &mut Vec<Frame>, m: &Marker<'_>) -> (usize, u64) {
    while stack
        .last()
        .is_some_and(|top| top.marker_col > m.marker_col)
    {
        stack.pop();
    }
    let action = match stack.last() {
        None => Place::New,
        Some(top) => {
            let threshold = top.content_col.min(top.marker_col + 2);
            if m.marker_col >= threshold {
                Place::Child
            } else if top.ordered == m.ordered && (!m.ordered || top.delim == m.delim) {
                Place::Sibling
            } else {
                Place::Replace
            }
        }
    };
    let number = match action {
        Place::New | Place::Child => {
            stack.push(new_frame(m));
            m.number
        }
        Place::Replace => {
            stack.pop();
            stack.push(new_frame(m));
            m.number
        }
        Place::Sibling => match stack.last_mut() {
            Some(top) => {
                let shown = top.next_number;
                top.next_number = shown.saturating_add(1);
                top.marker_col = m.marker_col;
                top.content_col = m.content_col;
                shown
            }
            None => m.number,
        },
    };
    (stack.len().saturating_sub(1), number)
}

/// Parses the list starting at `lines[start]` (which must be a list item) and returns the
/// rendered block plus the index of the first line that is not part of it.
pub(super) fn parse_list(lines: &[&str], start: usize, ctx: &mut InlineCtx) -> (String, usize) {
    let n = lines.len();
    let mut stack: Vec<Frame> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    // Indentation (in spaces) of continuation lines of the most recent item.
    let mut cont_indent = 0usize;
    let mut last_content_col = 0usize;
    let mut i = start;

    while i < n {
        let line = lines[i];

        if line.trim().is_empty() {
            let mut k = i + 1;
            while k < n && lines[k].trim().is_empty() {
                k += 1;
            }
            if k >= n {
                break;
            }
            let next = lines[k];
            let (col, _) = leading_indent(next);
            if col == 0 {
                break;
            }
            if let Some(m) = item_at(next) {
                render_item(&mut stack, &mut out, &m, ctx, &mut cont_indent);
                last_content_col = m.content_col;
                i = k + 1;
                continue;
            }
            if col >= last_content_col && !interrupts_item(lines, k) {
                out.push(String::new());
                out.push(format!(
                    "{}{}",
                    " ".repeat(cont_indent),
                    render_inline(next.trim(), ctx)
                ));
                i = k + 1;
                continue;
            }
            break;
        }

        if let Some(m) = item_at(line) {
            render_item(&mut stack, &mut out, &m, ctx, &mut cont_indent);
            last_content_col = m.content_col;
            i += 1;
            continue;
        }
        if interrupts_item(lines, i) {
            break;
        }
        out.push(format!(
            "{}{}",
            " ".repeat(cont_indent),
            render_inline(line.trim(), ctx)
        ));
        i += 1;
    }

    (out.join("\n"), i.max(start + 1))
}

fn render_item(
    stack: &mut Vec<Frame>,
    out: &mut Vec<String>,
    m: &Marker<'_>,
    ctx: &mut InlineCtx,
    cont_indent: &mut usize,
) {
    let (depth, number) = place_item(stack, m);
    let d = depth.min(MAX_DEPTH);
    let shown = if m.ordered {
        format!("{number}{}", m.delim)
    } else {
        bullet_glyph(d).to_string()
    };
    let line = format!("{}{} {}", "  ".repeat(d), shown, render_inline(m.text, ctx));
    out.push(line.trim_end().to_string());
    *cont_indent = 2 * d + shown.chars().count() + 1;
}
