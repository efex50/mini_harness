//! Pipe tables -> aligned monospace `<pre>` blocks.
//!
//! Cells are plain text (HTML-escaped, never inline-formatted). The separator row decides the
//! per-column alignment (`:---` left, `---:` right, `:---:` center, `---` left).
//!
//! Width policy: every column is at least 3 characters wide and as wide as its longest cell.
//! When the table (sum of column widths plus `" | "` separators) would exceed
//! [`MAX_TOTAL_WIDTH`] characters, the currently widest column is shrunk one character at a
//! time (never below [`MIN_SHRUNK_WIDTH`]) until the table fits; ties shrink the earliest
//! column first. Cells longer than their column wrap at word boundaries onto extra physical
//! lines (words longer than the column are hard-split) while the other columns of the row are
//! blank-padded. Width is measured in `char`s.

use super::super::escape_html;
use super::{fence_open, is_horizontal_rule, parse_heading, parse_quote_line};

const MAX_TOTAL_WIDTH: usize = 60;
const MIN_SHRUNK_WIDTH: usize = 8;
const MIN_COL_WIDTH: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
    Center,
}

struct TableHead {
    header: Vec<String>,
    aligns: Vec<Align>,
}

/// Splits a table row into trimmed cells (`\|` is unescaped to `|`).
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

    let cells: Vec<String> = raw_cells
        .get(start..end)?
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

fn align_of(sep_cell: &str) -> Align {
    match (sep_cell.starts_with(':'), sep_cell.ends_with(':')) {
        (true, true) => Align::Center,
        (false, true) => Align::Right,
        _ => Align::Left,
    }
}

/// Detects a header row + separator row at `start` (no rendering, cheap).
fn table_head_at(lines: &[&str], start: usize) -> Option<TableHead> {
    let header_line = *lines.get(start)?;
    let sep_line = *lines.get(start + 1)?;
    if !header_line.contains('|') || !sep_line.contains('|') {
        return None;
    }
    let header_cells = parse_table_row(header_line)?;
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
    Some(TableHead {
        header: header_cells,
        aligns: sep_cells.iter().map(|c| align_of(c)).collect(),
    })
}

/// True when a table starts at `lines[idx]`.
pub(super) fn is_table_start(lines: &[&str], idx: usize) -> bool {
    table_head_at(lines, idx).is_some()
}

/// Parses the table starting at `lines[start]`; returns the `<pre>` block and the next index.
pub(super) fn parse_table_at(lines: &[&str], start: usize) -> Option<(String, usize)> {
    let head = table_head_at(lines, start)?;

    let mut body_rows: Vec<Vec<String>> = Vec::new();
    let mut idx = start + 2;
    while idx < lines.len() {
        let line = lines[idx];
        if line.trim().is_empty()
            || !line.contains('|')
            || fence_open(line).is_some()
            || parse_heading(line).is_some()
            || parse_quote_line(line).is_some()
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

    let ncols = std::iter::once(&head.header)
        .chain(body_rows.iter())
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    if ncols == 0 {
        return None;
    }

    let mut aligns = head.aligns;
    aligns.resize(ncols, Align::Left);

    let mut rows: Vec<Vec<String>> = Vec::with_capacity(1 + body_rows.len());
    let mut header = head.header;
    header.resize(ncols, String::new());
    rows.push(header);
    for mut row in body_rows {
        row.resize(ncols, String::new());
        rows.push(row);
    }

    let mut widths = vec![MIN_COL_WIDTH; ncols];
    for row in &rows {
        for (col, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(col) {
                *w = (*w).max(cell.chars().count());
            }
        }
    }
    fit_widths(&mut widths);

    let mut table_lines: Vec<String> = Vec::new();
    for (r, row) in rows.iter().enumerate() {
        format_row(row, &widths, &aligns, &mut table_lines);
        if r == 0 {
            table_lines.push(
                widths
                    .iter()
                    .map(|&w| "-".repeat(w))
                    .collect::<Vec<_>>()
                    .join("-+-"),
            );
        }
    }

    Some((format!("<pre>{}</pre>", table_lines.join("\n")), idx))
}

/// Shrinks the widest columns (never below [`MIN_SHRUNK_WIDTH`]) until the table fits into
/// [`MAX_TOTAL_WIDTH`]; equivalent to repeatedly shrinking the widest column by one.
fn fit_widths(widths: &mut [usize]) {
    let n = widths.len();
    if n == 0 {
        return;
    }
    let sep = 3 * (n - 1);
    let capped = |ws: &[usize], cap: usize| ws.iter().map(|&w| w.min(cap)).sum::<usize>() + sep;
    if capped(&*widths, usize::MAX) <= MAX_TOTAL_WIDTH {
        return;
    }
    if capped(&*widths, MIN_SHRUNK_WIDTH) > MAX_TOTAL_WIDTH {
        // Even the floor does not fit: shrink everything to the floor and accept the overflow.
        for w in widths.iter_mut() {
            *w = (*w).min(MIN_SHRUNK_WIDTH);
        }
        return;
    }
    // Largest cap that fits (binary search; `lo` always fits).
    let max_w = widths.iter().copied().max().unwrap_or(MIN_SHRUNK_WIDTH);
    let mut lo = MIN_SHRUNK_WIDTH;
    let mut hi = max_w.max(MIN_SHRUNK_WIDTH);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if capped(&*widths, mid) <= MAX_TOTAL_WIDTH {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut slack = MAX_TOTAL_WIDTH.saturating_sub(capped(&*widths, lo));
    for w in widths.iter_mut() {
        if *w > lo {
            if slack > 0 {
                *w = lo + 1;
                slack -= 1;
            } else {
                *w = lo;
            }
        }
    }
}

/// Wraps `text` into lines of at most `width` chars at word boundaries (hard-splitting words
/// longer than `width`). Always returns at least one (possibly empty) line.
fn wrap_cell(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for word in text.split_whitespace() {
        let wlen = word.chars().count();
        if wlen > width {
            if cur_len > 0 {
                lines.push(std::mem::take(&mut cur));
            }
            let mut chunk = String::new();
            let mut clen = 0usize;
            for ch in word.chars() {
                if clen == width {
                    lines.push(std::mem::take(&mut chunk));
                    clen = 0;
                }
                chunk.push(ch);
                clen += 1;
            }
            cur = chunk;
            cur_len = clen;
        } else if cur_len == 0 {
            cur.push_str(word);
            cur_len = wlen;
        } else if cur_len + 1 + wlen <= width {
            cur.push(' ');
            cur.push_str(word);
            cur_len += 1 + wlen;
        } else {
            lines.push(std::mem::replace(&mut cur, word.to_string()));
            cur_len = wlen;
        }
    }
    if cur_len > 0 || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Formats one logical row into one or more physical lines.
fn format_row(row: &[String], widths: &[usize], aligns: &[Align], out: &mut Vec<String>) {
    let wrapped: Vec<Vec<String>> = row
        .iter()
        .zip(widths)
        .map(|(cell, &w)| wrap_cell(cell, w))
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    let ncols = widths.len();
    for r in 0..height {
        let mut line = String::new();
        for (c, cell_lines) in wrapped.iter().enumerate() {
            if c > 0 {
                line.push_str(" | ");
            }
            let text = cell_lines.get(r).map(String::as_str).unwrap_or("");
            let width = widths.get(c).copied().unwrap_or(MIN_COL_WIDTH);
            let pad = width.saturating_sub(text.chars().count());
            let align = aligns.get(c).copied().unwrap_or(Align::Left);
            let (left, right) = match align {
                Align::Left => (0, pad),
                Align::Right => (pad, 0),
                Align::Center => (pad / 2, pad - pad / 2),
            };
            line.push_str(&" ".repeat(left));
            line.push_str(&escape_html(text));
            if c + 1 < ncols {
                line.push_str(&" ".repeat(right));
            }
        }
        out.push(line.trim_end().to_string());
    }
}
