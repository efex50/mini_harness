//! Definition lists (markdown-it-deflist): `Term` line followed by `: definition` lines.
//!
//! The term is the already-rendered paragraph line before the first marker (reused as-is so
//! footnote numbers are not assigned twice).

use super::super::escape_html;
use super::super::markdown_inline::{InlineCtx, render_inline};
use super::list::is_list_start;
use super::{dedent_cols, deflist_marker_text, interrupts_item, leading_indent};

/// A lazy continuation line must not start another block.
fn interrupts_definition(lines: &[&str], idx: usize) -> bool {
    interrupts_item(lines, idx) || lines.get(idx).is_some_and(|l| is_list_start(l))
}

/// Parses the definition list whose first marker line is `lines[start]`.
pub(super) fn parse_deflist(
    lines: &[&str],
    start: usize,
    term_html: &str,
    ctx: &mut InlineCtx,
) -> (String, usize) {
    let n = lines.len();
    let mut out: Vec<String> = vec![format!("<b>{term_html}</b>")];
    let mut i = start;

    loop {
        // `lines[i]` is a definition marker line.
        let text = lines
            .get(i)
            .and_then(|l| deflist_marker_text(l))
            .unwrap_or("");
        out.push(format!("  — {}", render_inline(text, ctx)));
        i += 1;

        // Lazy continuation lines (no blank line before them).
        while i < n
            && !lines[i].trim().is_empty()
            && deflist_marker_text(lines[i]).is_none()
            && !interrupts_definition(lines, i)
        {
            out.push(format!("    {}", render_inline(lines[i].trim(), ctx)));
            i += 1;
        }

        // After blank lines, lines indented by >= 4 columns still belong to the definition.
        loop {
            if i >= n || !lines[i].trim().is_empty() {
                break;
            }
            let mut k = i;
            while k < n && lines[k].trim().is_empty() {
                k += 1;
            }
            if k >= n {
                break;
            }
            let col = leading_indent(lines[k]).0;
            if col < 4 {
                break;
            }
            out.push(String::new());
            if col >= 8 {
                let mut last = k;
                let mut j = k;
                while j < n {
                    if lines[j].trim().is_empty() {
                        j += 1;
                    } else if leading_indent(lines[j]).0 >= 8 {
                        last = j;
                        j += 1;
                    } else {
                        break;
                    }
                }
                let code: Vec<&str> = lines[k..=last]
                    .iter()
                    .map(|&l| {
                        if l.trim().is_empty() {
                            ""
                        } else {
                            dedent_cols(l, 8)
                        }
                    })
                    .collect();
                out.push(format!("<pre>{}</pre>", escape_html(&code.join("\n"))));
                i = last + 1;
            } else {
                let mut j = k;
                while j < n
                    && !lines[j].trim().is_empty()
                    && (j == k
                        || (deflist_marker_text(lines[j]).is_none()
                            && !interrupts_definition(lines, j)))
                {
                    out.push(format!("    {}", render_inline(lines[j].trim(), ctx)));
                    j += 1;
                }
                i = j;
            }
        }

        // Another definition of the same term (at most one blank line in between).
        let mut k = i;
        if k < n && lines[k].trim().is_empty() {
            k += 1;
        }
        if k < n && deflist_marker_text(lines[k]).is_some() {
            i = k;
            continue;
        }
        break;
    }

    (out.join("\n"), i)
}
