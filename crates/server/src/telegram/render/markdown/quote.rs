//! Blockquotes and custom containers, plus the "flat line renderer" they share.
//!
//! Telegram blockquotes cannot nest and cannot contain `<pre>`, so everything inside is
//! flattened to single-level text: headings become `<b>`, rules become `──────`, list items
//! keep a light indentation and fenced code lines become `<code>` lines.

use super::super::escape_html;
use super::super::markdown_inline::{InlineCtx, render_inline};
use super::list::{bullet_glyph, parse_list_marker};
use super::{
    ContainerOpen, collapse_triple_newlines, container_open, fence_open, is_closing_fence,
    is_container_close, is_horizontal_rule, parse_heading,
};

/// Quotes / containers with more rendered lines than this become `<blockquote expandable>`.
const EXPANDABLE_LINES: usize = 12;
/// Maximum number of `│ ` nesting prefixes per quote line.
const MAX_QUOTE_PREFIX: usize = 8;

/// Line-by-line renderer for text that lives inside a quote/container.
#[derive(Default)]
struct Flat {
    /// Open fence (`char`, run length) while inside fenced code.
    fence: Option<(u8, usize)>,
}

impl Flat {
    /// Renders one inner line; `None` means the line produces no output (fence markers).
    fn line(&mut self, raw: &str, ctx: &mut InlineCtx) -> Option<String> {
        if let Some((ch, len)) = self.fence {
            if is_closing_fence(raw, ch, len) {
                self.fence = None;
                return None;
            }
            let t = raw.trim_end();
            return Some(if t.is_empty() {
                String::new()
            } else {
                format!("<code>{}</code>", escape_html(t))
            });
        }
        if let Some(open) = fence_open(raw) {
            self.fence = Some((open.ch, open.len));
            return None;
        }
        if raw.trim().is_empty() {
            return Some(String::new());
        }
        if let Some(heading) = parse_heading(raw) {
            return Some(format!("<b>{}</b>", render_inline(heading, ctx)));
        }
        if is_horizontal_rule(raw) {
            return Some(String::from("──────"));
        }
        if let Some(m) = parse_list_marker(raw) {
            let depth = (m.marker_col / 2).min(8);
            let shown = if m.ordered {
                format!("{}{}", m.number, m.delim)
            } else {
                bullet_glyph(depth).to_string()
            };
            let line = format!(
                "{}{} {}",
                "  ".repeat(depth),
                shown,
                render_inline(m.text, ctx)
            );
            return Some(line.trim_end().to_string());
        }
        Some(render_inline(raw.trim(), ctx))
    }
}

fn open_tag(body: &str) -> &'static str {
    if body.split('\n').count() > EXPANDABLE_LINES {
        "<blockquote expandable>"
    } else {
        "<blockquote>"
    }
}

/// Renders the flattened quote lines `(depth, inner text)` into one `<blockquote>`.
/// Returns `None` when the quote has no visible content.
pub(super) fn render_quote(inner: &[(usize, &str)], ctx: &mut InlineCtx) -> Option<String> {
    let mut flat = Flat::default();
    let mut rendered: Vec<String> = Vec::with_capacity(inner.len());
    for &(depth, text) in inner {
        let Some(line) = flat.line(text, ctx) else {
            continue;
        };
        if line.is_empty() {
            rendered.push(line);
        } else {
            let prefix = "│ ".repeat(depth.saturating_sub(1).min(MAX_QUOTE_PREFIX));
            rendered.push(format!("{prefix}{line}"));
        }
    }
    let collapsed = collapse_triple_newlines(&rendered.join("\n"));
    let body = collapsed.trim_matches('\n');
    if body.trim().is_empty() {
        return None;
    }
    Some(format!("{}{body}</blockquote>", open_tag(body)))
}

/// Renders the custom container opened at `lines[start]`; returns the block and the index of
/// the first line after the closing `:::` (or the end of input when unclosed).
pub(super) fn render_container(
    lines: &[&str],
    start: usize,
    open: &ContainerOpen<'_>,
    ctx: &mut InlineCtx,
) -> (String, usize) {
    let n = lines.len();
    let mut depth = 1usize;
    let mut i = start + 1;
    let mut inner: Vec<&str> = Vec::new();
    let mut fence: Option<(u8, usize)> = None;

    while i < n {
        let l = lines[i];
        i += 1;
        if let Some((ch, len)) = fence {
            if is_closing_fence(l, ch, len) {
                fence = None;
            }
            inner.push(l);
            continue;
        }
        if let Some(f) = fence_open(l) {
            fence = Some((f.ch, f.len));
            inner.push(l);
            continue;
        }
        if is_container_close(l) {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                break;
            }
            continue;
        }
        if container_open(l).is_some() {
            // Nested containers are flattened: their markers are dropped.
            depth += 1;
            continue;
        }
        inner.push(l);
    }

    let mut flat = Flat::default();
    let mut rendered: Vec<String> = Vec::with_capacity(inner.len());
    for l in &inner {
        if let Some(line) = flat.line(l, ctx) {
            rendered.push(line);
        }
    }
    let collapsed = collapse_triple_newlines(&rendered.join("\n"));
    let body = collapsed.trim_matches('\n');

    let (icon, default_title) = container_style(open.name);
    let title_html = if open.title.is_empty() {
        escape_html(&default_title)
    } else {
        render_inline(open.title, ctx)
    };
    let mut html = format!("{icon} <b>{title_html}</b>");
    if !body.is_empty() {
        html.push('\n');
        html.push_str(body);
    }
    let tag = open_tag(&html);
    (format!("{tag}{html}</blockquote>"), i)
}

/// Icon and default title of a container name.
fn container_style(name: &str) -> (&'static str, String) {
    const WARN: &str = "\u{26A0}\u{FE0F}";
    const INFO: &str = "\u{2139}\u{FE0F}";
    const TIP: &str = "\u{1F4A1}";
    const STOP: &str = "\u{26D4}";
    const PIN: &str = "\u{1F4CC}";
    match name.to_ascii_lowercase().as_str() {
        "warning" => (WARN, "Warning".to_string()),
        "info" => (INFO, "Info".to_string()),
        "note" => (INFO, "Note".to_string()),
        "tip" => (TIP, "Tip".to_string()),
        "danger" => (STOP, "Danger".to_string()),
        "error" => (STOP, "Error".to_string()),
        _ => {
            let mut chars = name.chars();
            let title = match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            };
            (PIN, title)
        }
    }
}
