//! Secret redaction, HTML escaping, and safe chunking/document rendering for Telegram.
//!
//! Security & formatting invariants:
//! 1. Secret redaction (`redact_secrets_with_extra`) ALWAYS runs BEFORE HTML escaping/chunking.
//! 2. Uses `parse_mode=HTML` (escaping `&`, `<`, `>`).
//! 3. Splits safely on UTF-8 char boundaries (paragraph -> line -> hard char boundary) into
//!    `<= 3900` escaped-char chunks (safely below Telegram's 4096 limit).
//! 4. Balances `<pre>` / `<code>` tags across chunk boundaries.
//! 5. Above 5 chunks, falls back to [`RenderedOutput::Document`] (`.txt` attachment, capped at 5 MiB).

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

/// Renders plain/preformatted text (or markdown fenced code blocks) into safe Telegram HTML
/// chunks or a `.txt` document when exceeding 5 chunks.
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
        render_text_with_code_fences(&redacted, MAX_CHUNK_CHARS)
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

/// Renders already-redacted text that may contain triple-backtick code fences into balanced
/// `<pre><code>...</code></pre>` HTML chunks, each strictly `<= max_chars` characters.
fn render_text_with_code_fences(redacted: &str, max_chars: usize) -> Vec<String> {
    if !redacted.contains("```") {
        return split_raw_for_html_budget(redacted, max_chars)
            .into_iter()
            .map(|s| escape_html(&s))
            .collect();
    }

    // Parse alternating plain text and fenced code blocks.
    let mut blocks: Vec<(bool, String)> = Vec::new();
    let mut in_code = false;
    let mut buf = String::new();
    for line in redacted.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if !buf.is_empty() {
                blocks.push((in_code, std::mem::take(&mut buf)));
            }
            in_code = !in_code;
        } else {
            buf.push_str(line);
        }
    }
    if !buf.is_empty() {
        blocks.push((in_code, buf));
    }
    if blocks.is_empty() {
        return vec![String::new()];
    }

    const OPEN_PRE: &str = "<pre><code>";
    const CLOSE_PRE: &str = "</code></pre>";
    let tag_overhead = OPEN_PRE.len() + CLOSE_PRE.len();

    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_chars = 0usize;

    let flush = |chunks: &mut Vec<String>, cur: &mut String, cur_chars: &mut usize| {
        if !cur.is_empty() {
            chunks.push(std::mem::take(cur));
            *cur_chars = 0;
        }
    };

    for (is_code, text) in blocks {
        let trimmed_text = if is_code {
            text.trim_end_matches('\n')
        } else {
            text.as_str()
        };
        if trimmed_text.is_empty() {
            continue;
        }
        let budget = if is_code {
            max_chars.saturating_sub(tag_overhead)
        } else {
            max_chars
        };
        let parts = split_raw_for_html_budget(trimmed_text, budget);
        for part in parts {
            let rendered_piece = if is_code {
                format!("{OPEN_PRE}{}{CLOSE_PRE}", escape_html(&part))
            } else {
                escape_html(&part)
            };
            let piece_chars = rendered_piece.chars().count();
            if cur_chars + piece_chars > max_chars && !cur.is_empty() {
                flush(&mut chunks, &mut cur, &mut cur_chars);
            }
            cur.push_str(&rendered_piece);
            cur_chars += piece_chars;
        }
    }

    flush(&mut chunks, &mut cur, &mut cur_chars);
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

/// Splits an already-redacted HTML string containing optional `<pre>` / `<code>` tags into
/// chunks `<= max_chars` while closing and reopening `<pre>`/`<code>` cleanly across boundaries.
pub fn split_html_preserving_pre(html: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(64);
    if html.chars().count() <= limit {
        return vec![html.to_string()];
    }

    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    let mut open_tags: Vec<&'static str> = Vec::new();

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
            let closing_overhead = closing_tags_len(&open_tags);
            let tlen = token.chars().count();
            if cur_len + tlen + closing_overhead > limit && !cur.is_empty() {
                append_closing(&mut cur, &open_tags);
                chunks.push(std::mem::take(&mut cur));
                append_opening(&mut cur, &open_tags);
                cur_len = cur.chars().count();
            }
            cur.push_str(token);
            cur_len += tlen;
            match token {
                "<pre>" => open_tags.push("pre"),
                "</pre>" => {
                    if let Some(pos) = open_tags.iter().rposition(|&t| t == "pre") {
                        open_tags.remove(pos);
                    }
                }
                "<code>" => open_tags.push("code"),
                "</code>" => {
                    if let Some(pos) = open_tags.iter().rposition(|&t| t == "code") {
                        open_tags.remove(pos);
                    }
                }
                _ => {}
            }
            continue;
        }

        // Plain HTML text (may contain `&amp;`, `&lt;`, `&gt;`). Keep entities intact.
        let mut idx = 0usize;
        while idx < token.len() {
            let slice = &token[idx..];
            let unit = if slice.starts_with("&amp;") {
                "&amp;"
            } else if slice.starts_with("&lt;") {
                "&lt;"
            } else if slice.starts_with("&gt;") {
                "&gt;"
            } else {
                let ch = slice.chars().next().expect("valid utf8");
                &slice[..ch.len_utf8()]
            };
            let ulen = unit.chars().count();
            let closing_overhead = closing_tags_len(&open_tags);
            if cur_len + ulen + closing_overhead > limit && !cur.is_empty() {
                append_closing(&mut cur, &open_tags);
                chunks.push(std::mem::take(&mut cur));
                append_opening(&mut cur, &open_tags);
                cur_len = cur.chars().count();
            }
            cur.push_str(unit);
            cur_len += ulen;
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

fn closing_tags_len(open_tags: &[&'static str]) -> usize {
    open_tags.iter().map(|t| t.len() + 3).sum()
}

fn append_closing(out: &mut String, open_tags: &[&'static str]) {
    for &tag in open_tags.iter().rev() {
        out.push_str("</");
        out.push_str(tag);
        out.push('>');
    }
}

fn append_opening(out: &mut String, open_tags: &[&'static str]) {
    for &tag in open_tags {
        out.push('<');
        out.push_str(tag);
        out.push('>');
    }
}

/// Formats a short preview suitable for streaming `editMessageText` progress updates.
pub fn render_progress_html(raw: &str, bot_token: Option<&str>) -> String {
    let redacted = redact_for_telegram(raw, bot_token);
    let mut clipped = String::new();
    let mut count = 0usize;
    let budget = MAX_CHUNK_CHARS.saturating_sub(64);
    for ch in redacted.chars() {
        let w = escaped_char_len(ch);
        if count + w > budget {
            clipped.push_str("\n… (streaming)");
            break;
        }
        clipped.push(ch);
        count += w;
    }
    escape_html(&clipped)
}
