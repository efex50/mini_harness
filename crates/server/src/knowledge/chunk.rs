//! Markdown-aware chunking for wiki pages exceeding [`super::MAX_PAGE_BYTES`].
//!
//! Splits first at ATX markdown headings (ignoring `#` inside fenced code blocks), falling back
//! to blank-line paragraphs, individual lines, and finally UTF-8 character boundaries.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use super::MAX_PAGE_BYTES;
use super::sanitize::sanitize_title;

/// One page chunk ready for persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkedPage {
    pub slug: String,
    pub parent_slug: Option<String>,
    pub title: String,
    pub body: String,
}

/// Chunks `body` against the standard 16 KiB per-page cap.
pub fn chunk_page(base_slug: &str, title: &str, body: &str) -> Vec<ChunkedPage> {
    split_markdown(base_slug, title, body, MAX_PAGE_BYTES)
}

/// Chunks `body` against `max_bytes`, producing `slug`, `slug/p2`, ... with `parent_slug = slug`
/// on continuation chunks.
pub fn split_markdown(
    base_slug: &str,
    title: &str,
    body: &str,
    max_bytes: usize,
) -> Vec<ChunkedPage> {
    let pieces = split_body(body, max_bytes);
    let total = pieces.len();
    pieces
        .into_iter()
        .enumerate()
        .map(|(idx, part_body)| {
            let part_num = idx + 1;
            let slug = part_slug(base_slug, part_num);
            let parent_slug = if part_num == 1 {
                None
            } else {
                Some(base_slug.to_string())
            };
            let chunk_title = if total == 1 || part_num == 1 {
                sanitize_title(title)
            } else {
                sanitize_title(&format!("{title} (part {part_num}/{total})"))
            };
            ChunkedPage {
                slug,
                parent_slug,
                title: chunk_title,
                body: part_body,
            }
        })
        .collect()
}

/// Builds a valid `<= 128`-byte slug for chunk `part_num` (`1` -> `base_slug`, `>= 2` -> `base_slug/pN`).
pub(crate) fn part_slug(base_slug: &str, part_num: usize) -> String {
    if part_num <= 1 {
        return base_slug.to_string();
    }
    let suffix = format!("/p{part_num}");
    if base_slug.len() + suffix.len() <= 128 {
        return format!("{base_slug}{suffix}");
    }
    let max_prefix = 128usize.saturating_sub(suffix.len());
    let mut prefix = &base_slug[..max_prefix.min(base_slug.len())];
    prefix = prefix.trim_end_matches('/');
    format!("{prefix}{suffix}")
}

/// Splits `body` into non-empty chunks each `<= max_bytes` bytes (or a single empty chunk for
/// empty input).
pub fn split_body(body: &str, max_bytes: usize) -> Vec<String> {
    let limit = max_bytes.max(4);
    if body.len() <= limit {
        return vec![body.to_string()];
    }

    let heading_sections = split_at_markdown_headings(body);
    let mut atomic_pieces = Vec::new();
    for section in heading_sections {
        if section.len() <= limit {
            atomic_pieces.push(section);
        } else {
            for para in split_at_paragraphs(&section) {
                if para.len() <= limit {
                    atomic_pieces.push(para);
                } else {
                    for line in split_at_lines(&para) {
                        if line.len() <= limit {
                            atomic_pieces.push(line);
                        } else {
                            atomic_pieces.extend(split_at_utf8_boundaries(&line, limit));
                        }
                    }
                }
            }
        }
    }

    pack_pieces(atomic_pieces, limit)
}

fn is_atx_heading(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    matches!(trimmed.as_bytes().get(hashes), Some(b' ' | b'\t'))
}

fn fence_delimiter(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start_matches(' ');
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

fn split_at_markdown_headings(text: &str) -> Vec<String> {
    let mut sections = Vec::new();
    let mut current = String::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for line in text.split_inclusive('\n') {
        if let Some((delim, count)) = fence_delimiter(line) {
            match active_fence {
                None => active_fence = Some((delim, count)),
                Some((open_delim, open_count)) if open_delim == delim && count >= open_count => {
                    active_fence = None;
                }
                _ => {}
            }
            current.push_str(line);
            continue;
        }
        if active_fence.is_none() && is_atx_heading(line) && !current.is_empty() {
            sections.push(std::mem::take(&mut current));
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        sections.push(current);
    }
    sections
}

fn split_at_paragraphs(text: &str) -> Vec<String> {
    let mut paras = Vec::new();
    let mut current = String::new();
    let mut blank_run = false;

    for line in text.split_inclusive('\n') {
        let is_blank = line.trim().is_empty();
        if is_blank {
            current.push_str(line);
            blank_run = true;
        } else {
            if blank_run && !current.is_empty() {
                paras.push(std::mem::take(&mut current));
            }
            blank_run = false;
            current.push_str(line);
        }
    }
    if !current.is_empty() {
        paras.push(current);
    }
    paras
}

fn split_at_lines(text: &str) -> Vec<String> {
    text.split_inclusive('\n').map(str::to_string).collect()
}

fn split_at_utf8_boundaries(text: &str, max_bytes: usize) -> Vec<String> {
    let limit = max_bytes.max(4);
    let mut parts = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.len() <= limit {
            parts.push(rest.to_string());
            break;
        }
        let mut cut = limit;
        while cut > 0 && !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut == 0 {
            if let Some(ch) = rest.chars().next() {
                cut = ch.len_utf8();
            } else {
                break;
            }
        }
        parts.push(rest[..cut].to_string());
        rest = &rest[cut..];
    }
    parts
}

fn pack_pieces(pieces: Vec<String>, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for piece in pieces {
        if piece.is_empty() {
            continue;
        }
        if !current.is_empty() && current.len() + piece.len() > limit {
            out.push(std::mem::take(&mut current));
        }
        current.push_str(&piece);
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_body_stays_single_chunk() {
        let chunks = chunk_page("architecture", "Architecture", "# Intro\nShort body.\n");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].slug, "architecture");
        assert_eq!(chunks[0].parent_slug, None);
        assert_eq!(chunks[0].title, "Architecture");
    }

    #[test]
    fn large_markdown_splits_cleanly_at_headings() {
        let mut md = String::new();
        for i in 1..=8 {
            md.push_str(&format!("## Section {i}\n\n"));
            for line in 0..60 {
                md.push_str(&format!(
                    "Section {i} paragraph line {line}: detailed architecture note.\n"
                ));
            }
            md.push('\n');
        }
        assert!(md.len() > MAX_PAGE_BYTES);

        let chunks = chunk_page("docs/architecture", "Architecture", &md);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].slug, "docs/architecture");
        assert_eq!(chunks[0].parent_slug, None);
        for (idx, chunk) in chunks.iter().enumerate() {
            assert!(
                chunk.body.len() <= MAX_PAGE_BYTES,
                "chunk {idx} exceeded cap: {}",
                chunk.body.len()
            );
            if idx > 0 {
                assert_eq!(chunk.slug, format!("docs/architecture/p{}", idx + 1));
                assert_eq!(chunk.parent_slug.as_deref(), Some("docs/architecture"));
                assert!(
                    chunk.body.starts_with("## Section "),
                    "chunk {idx} should start cleanly at heading, got: {:?}",
                    &chunk.body[..chunk.body.len().min(40)]
                );
            }
        }
        let reassembled: String = chunks.iter().map(|c| c.body.as_str()).collect();
        assert_eq!(reassembled, md);
    }

    #[test]
    fn heading_inside_code_fence_is_not_split_point() {
        let md = format!(
            "# Real Heading\n```bash\n# Not a heading\n{}\n```\n",
            "echo ok\n".repeat(40)
        );
        let sections = split_at_markdown_headings(&md);
        assert_eq!(sections.len(), 1);
    }

    #[test]
    fn falls_back_to_paragraphs_and_utf8_boundaries() {
        let huge_utf8 = "çalışma🚀".repeat(4000);
        assert!(huge_utf8.len() > MAX_PAGE_BYTES);
        let chunks = chunk_page("notes/utf8", "UTF-8", &huge_utf8);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(chunk.body.len() <= MAX_PAGE_BYTES);
        }
        let reassembled: String = chunks.iter().map(|c| c.body.as_str()).collect();
        assert_eq!(reassembled, huge_utf8);
    }
}
