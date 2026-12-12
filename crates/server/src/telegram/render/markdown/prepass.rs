//! Pre-pass of the block layer: removes (and registers) link reference definitions,
//! footnote definitions and abbreviation definitions before any block is rendered, because
//! definitions may appear anywhere in the document (typically after their first use).
//!
//! Fenced code blocks are skipped verbatim.

use super::super::markdown_inline::InlineCtx;
use super::{fence_open, is_closing_fence, leading_indent};

/// Result of the pre-pass: the remaining lines plus definition bookkeeping.
pub(super) struct PrePass<'a> {
    /// Document lines with every definition line removed.
    pub(super) lines: Vec<&'a str>,
    /// Footnote labels in definition order (may contain duplicates; the first definition wins).
    pub(super) footnote_order: Vec<String>,
    /// `(abbreviation, expansion)` pairs in definition order.
    pub(super) abbreviations: Vec<(String, String)>,
}

pub(super) fn run<'a>(text: &'a str, ctx: &mut InlineCtx) -> PrePass<'a> {
    let src: Vec<&'a str> = text.split('\n').collect();
    let n = src.len();
    let mut lines: Vec<&'a str> = Vec::with_capacity(n);
    let mut footnote_order: Vec<String> = Vec::new();
    let mut abbreviations: Vec<(String, String)> = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut i = 0usize;

    while i < n {
        let line = src[i];

        if let Some((ch, len)) = fence {
            if is_closing_fence(line, ch, len) {
                fence = None;
            }
            lines.push(line);
            i += 1;
            continue;
        }
        if let Some(open) = fence_open(line) {
            fence = Some((open.ch, open.len));
            lines.push(line);
            i += 1;
            continue;
        }

        if let Some((label, url)) = parse_ref_def(line) {
            ctx.add_ref(label, url);
            i += 1;
            continue;
        }
        if let Some((abbr, expansion)) = parse_abbreviation(line) {
            abbreviations.push((abbr.to_string(), expansion.to_string()));
            i += 1;
            continue;
        }
        if let Some((label, first_text)) = parse_footnote_def(line) {
            let (body, next) = collect_footnote_body(&src, i, first_text);
            ctx.add_footnote_def(label, body);
            footnote_order.push(label.to_string());
            i = next;
            continue;
        }

        lines.push(line);
        i += 1;
    }

    PrePass {
        lines,
        footnote_order,
        abbreviations,
    }
}

/// Collects the body of the footnote definition starting at `src[start]`.
///
/// Continuation rules: following non-blank lines (lazy) belong to the current paragraph; after
/// blank lines, lines indented by >= 4 columns start a new paragraph. A new footnote definition
/// or a fence opener ends the definition. Paragraphs are joined with `"\n\n"`.
fn collect_footnote_body(src: &[&str], start: usize, first_text: &str) -> (String, usize) {
    let n = src.len();
    let mut paras: Vec<String> = Vec::new();
    let mut cur = first_text.trim().to_string();
    let mut j = start + 1;

    loop {
        while j < n
            && !src[j].trim().is_empty()
            && parse_footnote_def(src[j]).is_none()
            && fence_open(src[j]).is_none()
        {
            if !cur.is_empty() {
                cur.push('\n');
            }
            cur.push_str(src[j].trim());
            j += 1;
        }
        // Only a blank line can be followed by an indented continuation paragraph.
        if j >= n || !src[j].trim().is_empty() {
            break;
        }
        let mut k = j;
        while k < n && src[k].trim().is_empty() {
            k += 1;
        }
        if k >= n || leading_indent(src[k]).0 < 4 {
            break;
        }
        if !cur.is_empty() {
            paras.push(std::mem::take(&mut cur));
        }
        j = k;
    }
    if !cur.is_empty() {
        paras.push(cur);
    }
    (paras.join("\n\n"), j)
}

/// `^ {0,3}[label]: url ["title"]` (label must not start with `^`).
fn parse_ref_def(line: &str) -> Option<(&str, &str)> {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return None;
    }
    let rest = line[bytes..].strip_prefix('[')?;
    let close = rest.find(']')?;
    let label = &rest[..close];
    if label.trim().is_empty() || label.starts_with('^') || label.contains('[') {
        return None;
    }
    let after = rest[close + 1..].strip_prefix(':')?;
    let after = after.trim_start_matches([' ', '\t']);
    let (url, tail) = if let Some(inner) = after.strip_prefix('<') {
        let end = inner.find('>')?;
        (&inner[..end], &inner[end + 1..])
    } else {
        let end = after.find([' ', '\t']).unwrap_or(after.len());
        (&after[..end], &after[end..])
    };
    if url.is_empty() || url.contains([' ', '\t']) {
        return None;
    }
    let tail = tail.trim();
    if !tail.is_empty() && !is_ref_title(tail) {
        return None;
    }
    Some((label, url))
}

fn is_ref_title(t: &str) -> bool {
    let b = t.as_bytes();
    if b.len() < 2 {
        return false;
    }
    matches!(
        (b[0], b[b.len() - 1]),
        (b'"', b'"') | (b'\'', b'\'') | (b'(', b')')
    )
}

/// `^ {0,3}*[ABBR]: expansion`.
fn parse_abbreviation(line: &str) -> Option<(&str, &str)> {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return None;
    }
    let rest = line[bytes..].strip_prefix("*[")?;
    let close = rest.find(']')?;
    let abbr = rest[..close].trim();
    let expansion = rest[close + 1..].strip_prefix(':')?.trim();
    if abbr.is_empty() || expansion.is_empty() {
        return None;
    }
    Some((abbr, expansion))
}

/// `^ {0,3}[^label]: text`; returns `(label, text-after-colon)`.
fn parse_footnote_def(line: &str) -> Option<(&str, &str)> {
    let (col, bytes) = leading_indent(line);
    if col > 3 {
        return None;
    }
    let rest = line[bytes..].strip_prefix("[^")?;
    let close = rest.find(']')?;
    let label = &rest[..close];
    if label.is_empty() || label.contains(char::is_whitespace) || label.contains('[') {
        return None;
    }
    let after = rest[close + 1..].strip_prefix(':')?;
    Some((label, after.trim()))
}
