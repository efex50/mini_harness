//! Secret redaction, Markdown-to-HTML rendering, and safe chunking/document fallback for Telegram.
//!
//! Security & formatting invariants:
//! 1. Secret redaction (`redact_secrets_with_extra`) ALWAYS runs BEFORE Markdown/HTML rendering.
//! 2. Uses `parse_mode=HTML` (escaping raw `&`, `<`, `>` and HTML-escaping `href` attributes).
//! 3. Only `http://` and `https://` links are converted to `<a href="...">`; all other schemes
//!    remain escaped plain text.
//! 4. Splits safely on UTF-8 char boundaries and HTML entity boundaries into `<= 3900` char chunks
//!    (safely below Telegram's 4096 limit).
//! 5. Balances active Telegram HTML tags (`b`, `i`, `s`, `u`, `tg-spoiler`, `code`, `pre`, `a`,
//!    `blockquote` incl. `<blockquote expandable>`) across chunk boundaries, re-opening them with
//!    their full attributes.
//! 6. Above 5 chunks, falls back to [`RenderedOutput::Document`] (`.txt` attachment, capped at 5 MiB).
//!
//! The Markdown parser lives in `render/markdown.rs` (block level) and
//! `render/markdown_inline.rs` (inline level, typography, emoji).

use harness_core::fleet::redact::redact_secrets_with_extra;

use crate::telegram::client::sanitize_filename;

mod markdown;
mod markdown_inline;

pub use markdown::markdown_to_telegram_html;

pub const MAX_CHUNK_CHARS: usize = 3900;
pub const MAX_CHUNKS_BEFORE_DOCUMENT: usize = 5;
pub const MAX_RENDER_DOCUMENT_BYTES: usize = 5 * 1024 * 1024;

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
        let truncated = if bytes.len() > MAX_RENDER_DOCUMENT_BYTES {
            bytes.truncate(MAX_RENDER_DOCUMENT_BYTES);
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
        "tg-spoiler" => Some("tg-spoiler"),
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
/// `tg-spoiler`, `code`, `pre`, `a`, `blockquote`/`blockquote expandable`) into chunks
/// `<= max_chars` while closing and reopening active tags (with their original attributes)
/// cleanly across boundaries.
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

/// Joins streamed agent text into one Markdown document. The agent's text arrives in
/// segments split by tool calls, and a segment starts a new paragraph after a tool event:
/// otherwise `Bakıyorum:` + `## Sonuç` would glue into `Bakıyorum:## Sonuç` and block
/// Markdown (headings, lists, fences, tables) would lose its line start and render raw.
#[derive(Debug, Default)]
pub(crate) struct AgentTextJoiner {
    text: String,
    pending_break: bool,
}

impl AgentTextJoiner {
    /// Feeds one streamed event (`kind` or `type` field): agent text is appended, a tool
    /// event marks a paragraph boundary, anything else (thoughts, usage) is ignored.
    pub(crate) fn feed_event(&mut self, ev: &serde_json::Value) {
        let ty = ev
            .get("kind")
            .or_else(|| ev.get("type"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if ty == "agent" {
            if let Some(txt) = ev.get("text").and_then(serde_json::Value::as_str) {
                self.push_text(txt);
            }
        } else if ty.starts_with("tool") {
            self.boundary();
        }
    }

    pub(crate) fn push_text(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if self.pending_break && !self.text.trim().is_empty() {
            let trailing_newlines = self.text.len() - self.text.trim_end_matches('\n').len();
            if !chunk.starts_with('\n') || trailing_newlines + leading_newlines(chunk) < 2 {
                for _ in trailing_newlines..2 {
                    self.text.push('\n');
                }
            }
        }
        self.pending_break = false;
        self.text.push_str(chunk);
    }

    /// Marks a segment boundary (a tool call happened): the next text starts a paragraph.
    pub(crate) fn boundary(&mut self) {
        self.pending_break = true;
    }

    /// Appends a separate line (e.g. an error notice) after the current text.
    pub(crate) fn push_line(&mut self, line: &str) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
        self.pending_break = false;
        self.text.push_str(line);
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(crate) fn into_string(self) -> String {
        self.text
    }
}

fn leading_newlines(s: &str) -> usize {
    s.len() - s.trim_start_matches('\n').len()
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
pub fn format_ask_html(question: &str, bot_token: Option<&str>, allow_text: bool) -> String {
    let redacted = redact_for_telegram(question, bot_token);
    let body = markdown_to_telegram_html(&redacted);
    let html = if body.is_empty() {
        String::from("❓ <b>Human Input Requested</b>")
    } else {
        format!("❓ <b>Human Input Requested</b>\n\n{body}")
    };
    let hint = if allow_text {
        "\n\nBu mesaja metinle de yanıt verebilirsiniz."
    } else {
        ""
    };
    let budget = MAX_CHUNK_CHARS - hint.chars().count();
    let clipped = if html.chars().count() > budget {
        split_html_preserving_pre(&html, budget)
            .into_iter()
            .next()
            .unwrap_or_default()
    } else {
        html
    };
    format!("{clipped}{hint}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joiner_starts_a_paragraph_after_tool_events_so_block_markdown_renders() {
        let mut j = AgentTextJoiner::default();
        j.feed_event(&serde_json::json!({ "kind": "agent", "text": "Bakıyorum" }));
        j.feed_event(&serde_json::json!({ "kind": "agent", "text": ":" }));
        j.feed_event(&serde_json::json!({ "kind": "tool", "title": "read" }));
        j.feed_event(&serde_json::json!({ "kind": "thought", "text": "hmm" }));
        j.feed_event(&serde_json::json!({ "kind": "agent", "text": "## Sonuç\n- **a**" }));
        j.feed_event(&serde_json::json!({ "type": "tool_call", "title": "ls" }));
        j.feed_event(
            &serde_json::json!({ "type": "agent", "text": "\n\n```rust\nfn x() {}\n```" }),
        );
        assert_eq!(
            j.as_str(),
            "Bakıyorum:\n\n## Sonuç\n- **a**\n\n```rust\nfn x() {}\n```"
        );
        let html = markdown_to_telegram_html(j.as_str());
        assert!(html.contains("<b>Sonuç</b>"), "{html}");
        assert!(!html.contains("##"), "{html}");
        assert!(
            html.contains("<pre><code class=\"language-rust\">"),
            "{html}"
        );

        // No boundary: chunks of one message keep gluing without separators.
        let mut k = AgentTextJoiner::default();
        k.push_text("mer");
        k.push_text("haba");
        k.boundary();
        assert_eq!(k.as_str(), "merhaba");
        k.push_line("❌ hata");
        assert_eq!(k.into_string(), "merhaba\n❌ hata");
    }

    #[test]
    fn markdown_blocks_headings_lists_quotes_hr_and_fences() {
        let md = "# Title\r\n## Sub **bold**\r\n#hashtag\r\n- item 1\r\n  * nested *em*\r\n+ plus\r\n---\r\n***\r\n> q1\r\n>\r\n> q2 **ok**\r\n>5 not quote\r\n```rust\nlet x = 1 < 2;\n</pre></code>\n```";
        let html = markdown_to_telegram_html(md);
        assert!(html.contains("<b>Title</b>"));
        assert!(html.contains("<b>Sub <b>bold</b></b>"));
        assert!(html.contains("\n#hashtag\n"));
        // Nested items get a depth glyph (• ◦ ▪) and 2 spaces of indent per level.
        assert!(html.contains("• item 1\n  ◦ nested <i>em</i>\n• plus"));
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
            html.contains("\n  ◦ Önce "),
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
            "Intro:\n\n1. First\n  ◦ Nested space\n  2) Nested tab\n• Bullet\n\n1234567890. Not a list\n\n• Next list\n\n──────\n\n• After hr"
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
            // `---:` right-aligns the second column (header fills the width already).
            "Summary:\n\n<pre>Ad  | Durum &amp; Not\n----+------------\nağ  |  &lt;ok&gt; | iyi\napi |          ok</pre>\n\nDone"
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
        // Lazy continuation (CommonMark): an unindented line right after an item stays in it.
        assert_eq!(
            markdown_to_telegram_html("- a\nparagraf"),
            "• a\n  paragraf"
        );
        assert_eq!(
            markdown_to_telegram_html("- a\n  > q"),
            "• a\n\n<blockquote>q</blockquote>"
        );
    }

    #[test]
    fn format_ask_html_redacts_renders_and_clips() {
        assert_eq!(
            format_ask_html("   \n\t ", None, false),
            "❓ <b>Human Input Requested</b>"
        );

        let ask = format_ask_html(
            "Approve token `tok_secret_value_123` for **deploy**?",
            Some("tok_secret_value_123"),
            true,
        );
        assert!(ask.ends_with("Bu mesaja metinle de yanıt verebilirsiniz."));
        assert!(ask.starts_with("❓ <b>Human Input Requested</b>\n\n"));
        assert!(!ask.contains("tok_secret_value_123"));
        assert!(ask.contains("<b>deploy</b>"));

        let long_q = format!("**{}**", "x".repeat(MAX_CHUNK_CHARS + 500));
        let clipped = format_ask_html(&long_q, None, false);
        assert!(clipped.chars().count() <= MAX_CHUNK_CHARS);
        assert!(clipped.starts_with("❓ <b>Human Input Requested</b>\n\n<b>"));
        assert!(clipped.ends_with("</b>"));
    }

    /// Asserts every supported Telegram tag (`b`, `i`, `s`, `u`, `tg-spoiler`, `code`, `pre`,
    /// `a`, `blockquote`) is properly nested and closed; any stray `<` must be a known tag.
    fn assert_tags_balanced(html: &str) {
        const KNOWN: [&str; 9] = [
            "b",
            "i",
            "s",
            "u",
            "tg-spoiler",
            "code",
            "pre",
            "a",
            "blockquote",
        ];
        let mut stack: Vec<String> = Vec::new();
        let mut rest = html;
        while let Some(start) = rest.find('<') {
            let after = &rest[start + 1..];
            let end = after
                .find('>')
                .unwrap_or_else(|| panic!("unterminated tag in: {html}"));
            let inner = &after[..end];
            if let Some(name) = inner.strip_prefix('/') {
                let top = stack
                    .pop()
                    .unwrap_or_else(|| panic!("closing </{name}> without opener in: {html}"));
                assert_eq!(top, name, "mismatched closing tag in: {html}");
            } else {
                let name = inner.split_whitespace().next().unwrap_or("");
                assert!(KNOWN.contains(&name), "unknown tag <{inner}> in: {html}");
                stack.push(name.to_string());
            }
            rest = &after[end + 1..];
        }
        assert!(stack.is_empty(), "unclosed tags {stack:?} in: {html}");
    }

    /// Removes every `open ... close` region (inclusive) from `s`.
    fn strip_between(s: &str, open: &str, close: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(a) = rest.find(open) {
            out.push_str(&rest[..a]);
            let after = &rest[a..];
            let b = after
                .find(close)
                .unwrap_or_else(|| panic!("missing {close} in: {s}"))
                + close.len();
            rest = &after[b..];
        }
        out.push_str(rest);
        out
    }

    /// Realistic agent report that exercises every Markdown construct the converter supports.
    fn full_markdown_document() -> String {
        [
            "# Günlük Rapor — Sprint 42",
            "## Özet / Summary",
            "### Detaylar",
            "",
            "Bu **kalın** ve *eğik* ile ***kalın eğik*** ve ~~üstü çizili~~ metin; `inline_code()` ve `{\"action\":\"exec\",\"n\":1}` yanında snake_case_name, file_name.rs ve my_var_2 biçimsiz kalmalı.",
            "",
            "Kullanılan kimlik: **mht_AbCdEf0123456789XyZqwe** sızdırılmamalı.",
            "",
            "1. **Derleme** tamamlandı:",
            "   - `cargo check` temiz",
            "   - alt madde: file_name.rs güncellendi",
            "   devam satırı burada",
            "2. İkinci adım ***önemli***",
            "",
            "* Yıldız maddesi",
            "+ Artı maddesi *vurgu* ile",
            "",
            "> **Önemli:** ilk satır",
            "> ikinci satır",
            "> *son* satır",
            "",
            "| Servis | Durum | Not |",
            "|---|:---:|---|",
            "| api | ✅ | `ok` |",
            "| ağ | 🚀 | gecikme ö ş |",
            "| kimlik | 🔒 | mht_Tbl0123456789abcdefXYZ |",
            "",
            "```rust",
            "fn main() {",
            "    let a = 1 < 2 && 3 > 2;",
            "    println!(\"**not bold** </pre>\");",
            "}",
            "```",
            "",
            "```",
            "düz <b>blok</b> & devam",
            "```",
            "",
            "---",
            "",
            "Doküman: [Rehber](https://example.com/docs?a=1&b=2) ve [kötü](javascript:alert(1)) ve https://example.org/raw/path adresi.",
            "",
            "Son satır: **unterminated",
        ]
        .join("\n")
    }

    #[test]
    fn full_markdown_document_renders_every_construct() {
        let md = full_markdown_document();
        let RenderedOutput::Chunks(chunks) = render_text(&md, None, false, "report.txt") else {
            panic!("expected chunks");
        };
        assert_eq!(chunks.len(), 1, "expected a single chunk");
        for chunk in &chunks {
            assert_tags_balanced(chunk);
        }
        let html = &chunks[0];
        if std::env::var_os("MH_DUMP_TG_SAMPLE").is_some() {
            println!("<<<TG_SAMPLE\n{html}\nTG_SAMPLE>>>");
        }
        // A single chunk is exactly the converter output of the redacted Markdown.
        assert_eq!(
            html,
            &markdown_to_telegram_html(&redact_for_telegram(&md, None))
        );

        // --- Secrets: redacted before rendering, in bold and in a table cell. ---
        assert!(!html.contains("mht_"), "secret prefix leaked: {html}");
        assert!(!html.contains("AbCdEf0123456789"), "secret leaked: {html}");
        assert!(
            !html.contains("Tbl0123456789"),
            "table secret leaked: {html}"
        );
        assert!(html.contains("Kullanılan kimlik: <b>[REDACTED]</b> sızdırılmamalı."));
        // The `:---:` column is centred.
        assert!(html.contains("🔒   | [REDACTED]</pre>"));
        assert_eq!(html.matches("[REDACTED]").count(), 2);

        // --- No raw Markdown markers outside <pre>/<code>. ---
        let outside = strip_between(&strip_between(html, "<pre>", "</pre>"), "<code>", "</code>");
        // The deliberately unterminated marker must survive as escaped literal text.
        assert!(html.ends_with("Son satır: **unterminated"), "tail: {html}");
        let outside = outside.replacen("**unterminated", "", 1);
        assert!(!outside.contains("**"), "raw bold markers: {html}");
        assert!(!outside.contains("~~"), "raw strike markers: {html}");
        assert!(!outside.contains('`'), "raw backticks: {html}");
        assert!(
            !outside.contains('|'),
            "table pipes leaked outside <pre>: {html}"
        );
        for line in outside.lines() {
            let t = line.trim_start();
            assert!(!t.starts_with('#'), "raw heading marker: {line:?}");
            assert!(
                !t.starts_with("- ") && !t.starts_with("* ") && !t.starts_with("+ "),
                "raw bullet marker: {line:?}"
            );
            assert!(!t.starts_with("> "), "raw quote marker: {line:?}");
        }

        // --- Headings -> <b>, kept tight, then a blank line before the paragraph. ---
        assert!(
            html.starts_with(
                "<b>Günlük Rapor — Sprint 42</b>\n<b>Özet / Summary</b>\n<b>Detaylar</b>\n\nBu "
            ),
            "headings: {html}"
        );

        // --- Inline formatting, inline code/JSON, snake_case and file names. ---
        assert!(
            html.contains(
                "Bu <b>kalın</b> ve <i>eğik</i> ile <b><i>kalın eğik</i></b> ve <s>üstü çizili</s> metin; <code>inline_code()</code> ve <code>{\"action\":\"exec\",\"n\":1}</code> yanında snake_case_name, file_name.rs ve my_var_2 biçimsiz kalmalı."
            ),
            "paragraph: {html}"
        );
        assert!(
            !html.contains("<i>case"),
            "snake_case became italic: {html}"
        );
        assert!(!html.contains("<i>name"), "file_name became italic: {html}");

        // --- Lists: numbered with nested bullets + continuation, then `*` / `+` bullets. ---
        assert!(
            html.contains(
                "\n\n1. <b>Derleme</b> tamamlandı:\n  ◦ <code>cargo check</code> temiz\n  ◦ alt madde: file_name.rs güncellendi\n    devam satırı burada\n2. İkinci adım <b><i>önemli</i></b>\n\n• Yıldız maddesi\n• Artı maddesi <i>vurgu</i> ile\n\n"
            ),
            "lists: {html}"
        );
        assert_eq!(html.matches("• ").count(), 2, "bullets: {html}");
        assert_eq!(html.matches("◦ ").count(), 2, "nested bullets: {html}");

        // --- Blockquote. ---
        assert!(
            html.contains(
                "<blockquote><b>Önemli:</b> ilk satır\nikinci satır\n<i>son</i> satır</blockquote>"
            ),
            "blockquote: {html}"
        );

        // --- Table: aligned monospace <pre>, header + body rows, no raw separator row. ---
        let table_start = html.find("<pre>Servis").expect("table <pre> block");
        let table_end = table_start + html[table_start..].find("</pre>").expect("table end");
        let table = &html[table_start + "<pre>".len()..table_end];
        let table_lines: Vec<&str> = table.lines().collect();
        assert_eq!(table_lines.len(), 5, "table lines: {table}");
        assert_eq!(table_lines[0], "Servis | Durum | Not");
        assert!(
            table_lines[1].chars().all(|c| c == '-' || c == '+')
                && table_lines[1].matches('+').count() == 2,
            "separator row: {:?}",
            table_lines[1]
        );
        assert_eq!(table_lines[2], "api    |   ✅   | `ok`");
        assert_eq!(table_lines[3], "ağ     |   🚀   | gecikme ö ş");
        assert_eq!(table_lines[4], "kimlik |   🔒   | [REDACTED]");
        assert!(!html.contains("|---"), "raw separator row leaked: {html}");
        assert!(!html.contains(":---:"), "raw alignment row leaked: {html}");

        // --- Fenced code: escaped, never formatted. ---
        assert!(
            html.contains(
                "<pre><code class=\"language-rust\">fn main() {\n    let a = 1 &lt; 2 &amp;&amp; 3 &gt; 2;\n    println!(\"**not bold** &lt;/pre&gt;\");\n}</code></pre>"
            ),
            "rust fence: {html}"
        );
        assert!(
            html.contains("<pre><code>düz &lt;b&gt;blok&lt;/b&gt; &amp; devam</code></pre>"),
            "plain fence: {html}"
        );
        assert!(!html.contains("<b>blok</b>"));

        // --- Horizontal rule. ---
        assert!(
            html.contains("</code></pre>\n\n──────\n\nDoküman:"),
            "hr: {html}"
        );

        // --- Links: https becomes <a>, javascript: stays plain text, bare URL untouched. ---
        assert_eq!(html.matches("<a href=").count(), 1, "links: {html}");
        assert!(html.contains("<a href=\"https://example.com/docs?a=1&amp;b=2\">Rehber</a>"));
        assert!(!html.contains("href=\"javascript:"));
        assert!(html.contains("[kötü](javascript:alert(1))"));
        assert!(html.contains(" ve https://example.org/raw/path adresi."));

        // --- Paragraph spacing: 11 blank-line block boundaries, never a triple newline. ---
        assert!(!html.contains("\n\n\n"), "triple newline: {html}");
        assert_eq!(html.matches("\n\n").count(), 11, "block spacing: {html}");
        assert!(
            html.contains("kalmalı.\n\nKullanılan kimlik:"),
            "missing blank line between paragraphs: {html}"
        );
        assert!(
            html.ends_with("adresi.\n\nSon satır: **unterminated"),
            "missing blank line before trailing paragraph: {html}"
        );
    }

    #[test]
    fn split_html_reopens_spoiler_underline_and_expandable_blockquote() {
        let html = format!(
            "<blockquote expandable><u><tg-spoiler>{}</tg-spoiler></u></blockquote>",
            "gizli kelime ".repeat(20)
        );
        let chunks = split_html_preserving_pre(&html, 90);
        assert!(chunks.len() > 1);
        for c in &chunks {
            assert!(c.chars().count() <= 90, "chunk too long: {c}");
            assert_tags_balanced(c);
            assert!(
                c.starts_with("<blockquote expandable><u><tg-spoiler>"),
                "reopen: {c}"
            );
            assert!(c.ends_with("</tg-spoiler></u></blockquote>"), "close: {c}");
        }
        assert_eq!(
            html_to_plain_text(
                "<blockquote expandable>a <tg-spoiler>b</tg-spoiler> <u>c</u></blockquote>"
            ),
            "a b c"
        );
    }

    /// The full markdown-it demo document (acceptance fixture).
    const MARKDOWN_IT_DEMO: &str = include_str!("testdata/markdown_it_demo.md");

    #[test]
    fn markdown_it_demo_renders_with_telegram_html() {
        let RenderedOutput::Chunks(chunks) = render_text(MARKDOWN_IT_DEMO, None, false, "demo.txt")
        else {
            panic!("expected chunks");
        };
        for chunk in &chunks {
            assert!(chunk.chars().count() <= MAX_CHUNK_CHARS);
            assert_tags_balanced(chunk);
        }
        // Content checks run on the unsplit conversion (chunking may cut between constructs).
        let html = markdown_to_telegram_html(&redact_for_telegram(MARKDOWN_IT_DEMO, None));
        assert_tags_balanced(&html);
        if std::env::var_os("MH_DUMP_TG_SAMPLE").is_some() {
            println!("<<<TG_SAMPLE\n{html}\nTG_SAMPLE>>>");
        }
        let has = |needle: &str| {
            assert!(html.contains(needle), "missing {needle:?} in:\n{html}");
        };

        // --- Leading `---` is a rule; emphasis + emoticon; list with continuation lines. ---
        assert!(
            html.starts_with("──────\n<b>Advertisement 😃</b>"),
            "head: {html}"
        );
        has(
            "• <b><a href=\"https://nodeca.github.io/pica/demo/\">pica</a></b> - high quality and fast image\n  resize in browser.",
        );
        has(
            "• <b><a href=\"https://github.com/nodeca/babelfish/\">babelfish</a></b> - developer friendly\n  i18n with plurals support and easy syntax.",
        );

        // --- Headings h1..h6 -> <b>, emoticon inside the heading text. ---
        has(
            "<b>h1 Heading 😎</b>\n<b>h2 Heading</b>\n<b>h3 Heading</b>\n<b>h4 Heading</b>\n<b>h5 Heading</b>\n<b>h6 Heading</b>",
        );

        // --- Horizontal rules ___ / --- / ***. ---
        has("<b>Horizontal Rules</b>\n\n──────\n\n──────\n\n──────");

        // --- Typographic replacements. ---
        has("© © ® ® ™ ™ ±");
        has("test.. test… test… test?.. test!..");
        has("!!! ??? ,  – —");
        has("“Smartypants, double quotes” and ‘single quotes’");

        // --- Emphasis; `~Strikethrough~~` follows markdown-it-sub (unmappable -> plain). ---
        assert_eq!(html.matches("<b>This is bold text</b>").count(), 2);
        assert_eq!(html.matches("<i>This is italic text</i>").count(), 2);
        has("\n\nStrikethrough~\n\n");

        // --- Nested blockquotes flattened into one <blockquote> with depth prefixes. ---
        has(
            "<blockquote>Blockquotes can also be nested…\n│ …by using additional greater-than signs right next to each other…\n│ │ …or with spaces between arrows.</blockquote>",
        );

        // --- Lists: glyph by depth, 2 spaces per level, numbering. ---
        has(
            "• Create a list by starting a line with <code>+</code>, <code>-</code>, or <code>*</code>\n• Sub-lists are made by indenting 2 spaces:\n  ◦ Marker character change forces new list start:\n    ▪ Ac tristique libero volutpat at\n    ▪ Facilisis in pretium nisl aliquet\n    ▪ Nulla volutpat aliquam velit\n• Very easy!",
        );
        has(
            "1. Lorem ipsum dolor sit amet\n2. Consectetur adipiscing elit\n3. Integer molestie lorem at massa",
        );
        has("1. You can use sequential numbers…\n2. …or keep all the numbers as <code>1.</code>");
        has("57. foo\n58. bar");

        // --- Code: inline, indented, plain fence, "``` js" fence. ---
        has("Inline <code>code</code>");
        has("<pre>// Some comments\nline 1 of code\nline 2 of code\nline 3 of code</pre>");
        has("Block code “fences”");
        has("<pre><code>Sample text here...</code></pre>");
        has(
            "<pre><code class=\"language-js\">const foo = function (bar) {\n  return bar++;\n};\n\nconsole.log(foo(5));</code></pre>",
        );

        // --- Tables: aligned monospace <pre>, wrapped at a sane width, right alignment. ---
        let pres: Vec<&str> = html
            .split("<pre>")
            .skip(1)
            .filter_map(|p| p.split_once("</pre>").map(|(body, _)| body))
            .filter(|body| body.starts_with("Option") || body.trim_start().starts_with("Option"))
            .collect();
        assert_eq!(pres.len(), 2, "expected two table blocks: {html}");
        for table in &pres {
            for line in table.lines() {
                assert!(line.chars().count() <= 60, "table line too wide: {line:?}");
                assert!(!line.ends_with(' '), "trailing spaces: {line:?}");
            }
            assert!(table.contains("-+-"), "separator row: {table}");
            assert!(!table.contains(":--") && !table.contains("--:"), "{table}");
        }
        assert!(pres[0].starts_with("Option | Description"), "{}", pres[0]);
        assert!(
            pres[0].contains("\ndata   | path to data files"),
            "{}",
            pres[0]
        );
        assert!(
            pres[1].contains("\n  data | "),
            "right aligned: {}",
            pres[1]
        );
        assert!(
            pres[1].contains("\n   ext | "),
            "right aligned: {}",
            pres[1]
        );

        // --- Links: title dropped; bare URL left for Telegram auto-linking. ---
        has("<a href=\"http://dev.nodeca.com\">link text</a>");
        has("<a href=\"http://nodeca.github.io/pica/demo/\">link with title</a>");
        has("Autoconverted link https://github.com/nodeca/pica (enable linkify to see)");
        has(
            "The killer feature of <code>markdown-it</code> is very effective support of\n<a href=\"https://www.npmjs.org/browse/keyword/markdown-it-plugin\">syntax plugins</a>.",
        );

        // --- Images (inline + reference) -> 🖼 link; definition line removed. ---
        has(
            "🖼 <a href=\"https://octodex.github.com/images/minion.png\">Minion</a>\n🖼 <a href=\"https://octodex.github.com/images/stormtroopocat.jpg\">Stormtroopocat</a>",
        );
        has("🖼 <a href=\"https://octodex.github.com/images/dojocat.jpg\">Alt text</a>");
        assert!(!html.contains("The Dojocat"), "ref title leaked: {html}");

        // --- Emoji shortcodes + emoticons inside a blockquote. ---
        has("<b><a href=\"https://github.com/markdown-it/markdown-it-emoji\">Emojies</a></b>");
        has(
            "<blockquote>Classic markup: 😉 😢 😆 😋\n\nShortcuts (emoticons): 😃 😦 😎 😉</blockquote>",
        );

        // --- Sub/superscript, ins, mark. ---
        has("• 19ᵗʰ\n• H₂O");
        has("<a href=\"https://github.com/markdown-it/markdown-it-ins\">&lt;ins&gt;</a>");
        has("<u>Inserted text</u>");
        has("<a href=\"https://github.com/markdown-it/markdown-it-mark\">&lt;mark&gt;</a>");
        has("<b>Marked text</b>");

        // --- Footnotes: numbered by first use, duplicates reuse, appendix at the end. ---
        has("Footnote 1 link¹.");
        has("Footnote 2 link².");
        has("Inline footnote³ definition.");
        has("Duplicated footnote reference².");
        has(
            "──────\n¹ Footnote <b>can have markup</b>\n  and multiple paragraphs.\n² Footnote text.\n³ Text of inline footnote",
        );

        // --- Definition lists (normal + compact). ---
        has("<b>Term 1</b>\n  — Definition 1\n    with lazy continuation.");
        has("<b>Term 2 with <i>inline markup</i></b>\n  — Definition 2");
        has("<pre>{ some code, part of Definition 2 }</pre>");
        has("    Third paragraph of definition 2.");
        has("<i>Compact style:</i>");
        has("<b>Term 2</b>\n  — Definition 2a\n  — Definition 2b");
        assert_eq!(html.matches("<b>Term 1</b>\n  — Definition 1").count(), 2);

        // --- Abbreviations: definition removed from the body, listed at the end. ---
        has("This is HTML abbreviation example.");
        has("It converts “HTML”, but keep intact partial entries like “xxxHTMLyyy” and so on.");
        assert!(
            html.ends_with("HTML — Hyper Text Markup Language"),
            "abbr tail: {html}"
        );

        // --- Custom container -> blockquote with icon + title. ---
        has("<blockquote>⚠️ <b>Warning</b>\n<i>here be dragons</i></blockquote>");

        // --- No raw Markdown markers outside <pre>/<code>. ---
        let outside = strip_between(
            &strip_between(&html, "<pre>", "</pre>"),
            "<code>",
            "</code>",
        );
        for marker in [
            "**", "__", "~~", "==", "++", "^[", "[^", ":::", "*[HTML]", "]: http", "![", "|---",
            "](", "\\",
        ] {
            assert!(
                !outside.contains(marker),
                "raw marker {marker:?} leaked: {html}"
            );
        }
        for line in outside.lines() {
            let t = line.trim_start();
            assert!(!t.starts_with('#'), "raw heading marker: {line:?}");
            assert!(!t.starts_with("> "), "raw quote marker: {line:?}");
            assert!(
                !t.starts_with("- ") && !t.starts_with("* ") && !t.starts_with("+ "),
                "raw bullet marker: {line:?}"
            );
        }
        assert!(!html.contains("\n\n\n"), "triple newline: {html}");
    }

    #[test]
    fn markdown_pathological_inputs_render_fast_and_balanced() {
        let inputs = [
            "*".repeat(20_000),
            "_".repeat(20_000),
            "[".repeat(20_000),
            "~".repeat(20_000),
            ">".repeat(20_000),
            "*_[~>".repeat(4_000),
            "**a [b](".repeat(2_500),
            format!("{}\n", "> ".repeat(50)).repeat(400),
        ];
        for input in &inputs {
            let start = std::time::Instant::now();
            let html = markdown_to_telegram_html(input);
            let elapsed = start.elapsed();
            assert!(
                elapsed < std::time::Duration::from_millis(200),
                "took {elapsed:?} for input starting {:?}",
                input.chars().take(12).collect::<String>()
            );
            assert_tags_balanced(&html);
        }
    }
}
