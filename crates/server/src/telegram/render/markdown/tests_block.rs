//! Block-level unit tests for the Markdown -> Telegram-HTML converter.
//!
//! Expected strings only rely on basic inline behaviour (`**b**`, `*i*`, `` `c` ``, HTML
//! escaping) so they stay valid while the inline layer evolves.

use std::time::Instant;

use super::markdown_to_telegram_html;

fn md(s: &str) -> String {
    markdown_to_telegram_html(s)
}

/// Asserts that every Telegram tag is allowed, balanced, that blockquotes do not nest and that
/// no `<pre>` lives inside a blockquote.
fn assert_balanced(html: &str) {
    let mut stack: Vec<String> = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let end = after.find('>').expect("unterminated tag");
        let tag = &after[..end];
        rest = &after[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(stack.pop().as_deref(), Some(name), "unbalanced in {html}");
        } else {
            let name = tag.split_whitespace().next().unwrap_or("");
            assert!(
                matches!(
                    name,
                    "b" | "i" | "u" | "s" | "tg-spoiler" | "a" | "code" | "pre" | "blockquote"
                ),
                "disallowed tag {name} in {html}"
            );
            if name == "blockquote" || name == "pre" {
                assert!(
                    !stack.iter().any(|t| t == "blockquote"),
                    "{name} inside blockquote in {html}"
                );
            }
            stack.push(name.to_string());
        }
    }
    assert!(stack.is_empty(), "unclosed tags {stack:?} in {html}");
}

fn assert_fast(name: &str, input: &str) {
    let start = Instant::now();
    let out = md(input);
    let elapsed = start.elapsed();
    std::hint::black_box(&out);
    assert!(
        elapsed.as_millis() < 200,
        "{name} took {elapsed:?} (limit 200ms)"
    );
}

#[test]
fn block_smoke() {
    assert_eq!(md("# T"), "<b>T</b>");
    assert_eq!(md(""), "");
}

// ---------------------------------------------------------------------------------------
// Fenced code
// ---------------------------------------------------------------------------------------

#[test]
fn fence_basic_and_lang() {
    assert_eq!(
        md("```\ncode <x>\n```"),
        "<pre><code>code &lt;x&gt;</code></pre>"
    );
    assert_eq!(
        md("```rust\nfn main() {}\n```"),
        "<pre><code class=\"language-rust\">fn main() {}</code></pre>"
    );
    assert_eq!(
        md("``` js\nlet a = 1;\n```"),
        "<pre><code class=\"language-js\">let a = 1;</code></pre>"
    );
    assert_eq!(
        md("~~~py\nx\n~~~"),
        "<pre><code class=\"language-py\">x</code></pre>"
    );
}

#[test]
fn fence_inline_triple_backticks_is_code_span() {
    assert_eq!(md("```inline```"), "<code>inline</code>");
}

#[test]
fn fence_nesting_and_unclosed() {
    assert_eq!(
        md("````md\n```\ncode\n```\n````"),
        "<pre><code class=\"language-md\">```\ncode\n```</code></pre>"
    );
    assert_eq!(
        md("```<script>\n*literal*\n"),
        "<pre><code>*literal*\n</code></pre>"
    );
}

#[test]
fn fence_content_is_never_formatted() {
    assert_eq!(
        md("```\n**b** # h\n[a]: b\n[^x]: y\n```"),
        "<pre><code>**b** # h\n[a]: b\n[^x]: y</code></pre>"
    );
}

#[test]
fn fence_indent_is_removed_from_content() {
    assert_eq!(
        md("  ```\n  a\n    b\n  ```"),
        "<pre><code>a\n  b</code></pre>"
    );
}

#[test]
fn fence_gets_blank_lines_around() {
    assert_eq!(
        md("text\n```\nx\n```\nmore"),
        "text\n\n<pre><code>x</code></pre>\n\nmore"
    );
}

#[test]
fn fence_ends_list_item() {
    assert_eq!(
        md("- a\n  ```\n  x\n  ```\n- b"),
        "• a\n\n<pre><code>x</code></pre>\n\n• b"
    );
}

// ---------------------------------------------------------------------------------------
// Indented code
// ---------------------------------------------------------------------------------------

#[test]
fn indented_code_after_blank_line() {
    assert_eq!(
        md("Intro\n\n    let a = 1;\n\n    let b = <2>;\n\nOutro"),
        "Intro\n\n<pre>let a = 1;\n\nlet b = &lt;2&gt;;</pre>\n\nOutro"
    );
}

#[test]
fn indented_code_at_document_start_and_tab() {
    assert_eq!(md("    a\n    b"), "<pre>a\nb</pre>");
    assert_eq!(md("\tx"), "<pre>x</pre>");
}

#[test]
fn indented_line_after_paragraph_is_continuation() {
    assert_eq!(md("Para line\n    still para"), "Para line\nstill para");
}

// ---------------------------------------------------------------------------------------
// Headings, rules
// ---------------------------------------------------------------------------------------

#[test]
fn headings() {
    assert_eq!(
        md("# One\n## Two\n###### Six"),
        "<b>One</b>\n<b>Two</b>\n<b>Six</b>"
    );
    assert_eq!(md("## Title ##"), "<b>Title</b>");
    assert_eq!(md("# C#"), "<b>C#</b>");
    assert_eq!(md("# a `c`"), "<b>a <code>c</code></b>");
    assert_eq!(md("# T\ntext"), "<b>T</b>\ntext");
}

#[test]
fn non_headings_stay_text() {
    assert_eq!(md("#tag"), "#tag");
    assert_eq!(md("#   "), "#   ");
}

#[test]
fn setext_heading_with_equals() {
    assert_eq!(md("Title\n===\nbody"), "<b>Title</b>\nbody");
}

#[test]
fn dashes_are_rules_not_setext() {
    assert_eq!(md("Not | table\n---"), "Not | table\n──────");
    assert_eq!(md("Para\n---"), "Para\n──────");
    assert_eq!(md("---\nabc"), "──────\nabc");
}

#[test]
fn horizontal_rule_variants() {
    assert_eq!(
        md("---\n***\n___\n* * *\n_ _ _\n- - -"),
        "──────\n──────\n──────\n──────\n──────\n──────"
    );
    assert_eq!(md("a\n\n---\n\nb"), "a\n\n──────\n\nb");
}

// ---------------------------------------------------------------------------------------
// Blockquotes
// ---------------------------------------------------------------------------------------

#[test]
fn quote_basic() {
    assert_eq!(md("> a\n> b"), "<blockquote>a\nb</blockquote>");
    assert_eq!(
        md("> **b** and *i*"),
        "<blockquote><b>b</b> and <i>i</i></blockquote>"
    );
    assert_eq!(md("a\n> b"), "a\n\n<blockquote>b</blockquote>");
}

#[test]
fn quote_gt_digit_is_not_a_quote() {
    assert_eq!(
        md("> satır 1\n> satır 2\n>5"),
        "<blockquote>satır 1\nsatır 2</blockquote>\n\n&gt;5"
    );
}

#[test]
fn quote_has_no_lazy_continuation() {
    assert_eq!(
        md("Before\n> line 1\n>\n>\n>   \n> line 2\nAfter"),
        "Before\n\n<blockquote>line 1\n\nline 2</blockquote>\n\nAfter"
    );
    assert_eq!(md("> a\n- b"), "<blockquote>a</blockquote>\n\n• b");
}

#[test]
fn quote_levels_are_flattened_with_prefix() {
    assert_eq!(
        md("> a\n>> b\n> > > c"),
        "<blockquote>a\n│ b\n│ │ c</blockquote>"
    );
}

#[test]
fn quote_inner_blocks_are_flat() {
    assert_eq!(
        md("> # H\n> - x\n> ---"),
        "<blockquote><b>H</b>\n• x\n──────</blockquote>"
    );
    assert_eq!(
        md("> ```\n> a < b\n> ```"),
        "<blockquote><code>a &lt; b</code></blockquote>"
    );
}

#[test]
fn quote_expandable_over_twelve_lines() {
    let twelve: Vec<String> = (1..=12).map(|k| format!("> line{k}")).collect();
    assert!(md(&twelve.join("\n")).starts_with("<blockquote>"));
    let thirteen: Vec<String> = (1..=13).map(|k| format!("> line{k}")).collect();
    assert!(md(&thirteen.join("\n")).starts_with("<blockquote expandable>"));
}

#[test]
fn empty_quotes_vanish() {
    assert_eq!(md(">"), "");
    assert_eq!(md("> \n>"), "");
}

// ---------------------------------------------------------------------------------------
// Custom containers
// ---------------------------------------------------------------------------------------

#[test]
fn container_warning() {
    assert_eq!(
        md("::: warning\n*here be dragons*\n:::"),
        "<blockquote>\u{26A0}\u{FE0F} <b>Warning</b>\n<i>here be dragons</i></blockquote>"
    );
}

#[test]
fn container_titles_and_icons() {
    assert_eq!(
        md("::: tip Handy trick\ntext\n:::"),
        "<blockquote>\u{1F4A1} <b>Handy trick</b>\ntext</blockquote>"
    );
    assert_eq!(
        md("::: spoiler\nx\n:::"),
        "<blockquote>\u{1F4CC} <b>Spoiler</b>\nx</blockquote>"
    );
    assert_eq!(
        md("::: info\na\nb"),
        "<blockquote>\u{2139}\u{FE0F} <b>Info</b>\na\nb</blockquote>"
    );
    assert_eq!(
        md("::: error\nx\n:::"),
        "<blockquote>\u{26D4} <b>Error</b>\nx</blockquote>"
    );
}

#[test]
fn container_nested_markers_are_flattened() {
    assert_eq!(
        md("::: note\na\n::: tip\nb\n:::\nc\n:::\nafter"),
        "<blockquote>\u{2139}\u{FE0F} <b>Note</b>\na\nb\nc</blockquote>\n\nafter"
    );
}

#[test]
fn container_expandable_when_long() {
    let inner: Vec<String> = (1..=12).map(|k| format!("row{k}")).collect();
    let doc = format!("::: note\n{}\n:::", inner.join("\n"));
    let out = md(&doc);
    assert!(out.starts_with("<blockquote expandable>"), "{out}");
    assert_balanced(&out);
}

// ---------------------------------------------------------------------------------------
// Lists
// ---------------------------------------------------------------------------------------

#[test]
fn list_bullets_and_inline() {
    assert_eq!(md("- a\n- b\n* c\n+ d"), "• a\n• b\n• c\n• d");
    assert_eq!(md("- **b**\n- `c`"), "• <b>b</b>\n• <code>c</code>");
    assert_eq!(md("- a\n\n- b"), "• a\n\n• b");
}

#[test]
fn list_ordered_counts_up_and_keeps_delimiter() {
    assert_eq!(md("57. foo\n1. bar"), "57. foo\n58. bar");
    assert_eq!(md("1. a\n1. b"), "1. a\n2. b");
    assert_eq!(md("1) a\n2) b"), "1) a\n2) b");
}

#[test]
fn list_nesting_glyphs() {
    assert_eq!(md("- a\n  - b\n    - c\n- d"), "• a\n  ◦ b\n    ▪ c\n• d");
    assert_eq!(md("- a\n\t- b"), "• a\n  ◦ b");
    assert_eq!(md("- a\n\n  - b"), "• a\n  ◦ b");
}

#[test]
fn list_with_rules_and_markers() {
    assert_eq!(
        md("- bir\n  * iki\n+ üç\n---\n***"),
        "• bir\n  ◦ iki\n• üç\n\n──────\n──────"
    );
}

#[test]
fn list_mixed_ordered_and_bullets() {
    assert_eq!(
        md(
            "Intro:\n1. First\n   - Nested space\n\t2) Nested tab\n* Bullet\n1234567890. Not a list\n\n- Next list\n* * *\n+ After hr"
        ),
        "Intro:\n\n1. First\n  ◦ Nested space\n  2) Nested tab\n• Bullet\n\n1234567890. Not a list\n\n• Next list\n\n──────\n\n• After hr"
    );
}

#[test]
fn list_lazy_continuation_lines() {
    assert_eq!(md("- a\nparagraf"), "• a\n  paragraf");
    assert_eq!(
        md("1. **Başlık**\n   açıklama satırı"),
        "1. <b>Başlık</b>\n   açıklama satırı"
    );
    assert_eq!(md("- a\n  - b\n    cont"), "• a\n  ◦ b\n    cont");
}

#[test]
fn list_blank_line_rules() {
    // A blank line followed by a column-0 item ends the list; numbering restarts.
    assert_eq!(md("1. a\n2. b\n\n\n1. c\n1. d"), "1. a\n2. b\n\n1. c\n2. d");
    // An indented paragraph after a blank line continues the item.
    assert_eq!(md("- a\n\n  para"), "• a\n\n  para");
    assert_eq!(md("- a\n\n    b"), "• a\n\n  b");
}

#[test]
fn list_is_ended_by_other_blocks() {
    assert_eq!(md("- a\n  > q"), "• a\n\n<blockquote>q</blockquote>");
    assert_eq!(md("- a\n# H"), "• a\n\n<b>H</b>");
}

#[test]
fn list_marker_needs_space_and_at_most_nine_digits() {
    assert_eq!(md("-a"), "-a");
    assert_eq!(md("1234567890. x"), "1234567890. x");
}

// ---------------------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------------------

#[test]
fn table_basic() {
    assert_eq!(
        md("| A | B |\n|---|---|\n| 1 | 2 |"),
        "<pre>A   | B\n----+----\n1   | 2</pre>"
    );
}

#[test]
fn table_alignment() {
    assert_eq!(
        md("| Left | Right | Mid |\n|:---|---:|:---:|\n| a | b | c |"),
        "<pre>Left | Right | Mid\n-----+-------+----\na    |     b |  c</pre>"
    );
    assert_eq!(
        md("| a | b |\n|:-:|:-:|\n| xx | y |"),
        "<pre> a  |  b\n----+----\nxx  |  y</pre>"
    );
    assert_eq!(md("| N |\n|--:|\n| 5 |"), "<pre>  N\n---\n  5</pre>");
}

#[test]
fn table_cells_are_plain_escaped_text() {
    assert_eq!(
        md("| a\\|b | c |\n|---|---|"),
        "<pre>a|b | c\n----+----</pre>"
    );
    assert_eq!(
        md("| <b> | **x** |\n|---|---|"),
        "<pre>&lt;b&gt; | **x**\n----+------</pre>"
    );
}

#[test]
fn table_ends_at_other_blocks_and_pads_short_rows() {
    assert_eq!(
        md("| a | b |\n|---|---|\n| 1 | 2 |\n# H"),
        "<pre>a   | b\n----+----\n1   | 2</pre>\n\n<b>H</b>"
    );
    assert_eq!(
        md("| a | b |\n|---|---|\n| 1 |"),
        "<pre>a   | b\n----+----\n1   |</pre>"
    );
}

#[test]
fn table_wraps_long_cells_at_word_boundaries() {
    let words = ["word"; 30].join(" ");
    let doc = format!("| K | D |\n|---|---|\n| k | {words} |");
    let w11 = ["word"; 11].join(" ");
    let w8 = ["word"; 8].join(" ");
    let expected = format!(
        "<pre>K   | D\n----+-{}\nk   | {w11}\n    | {w11}\n    | {w8}</pre>",
        "-".repeat(54)
    );
    assert_eq!(md(&doc), expected);
}

#[test]
fn table_hard_splits_long_words() {
    let long = "x".repeat(100);
    let doc = format!("| K | V |\n|---|---|\n| a | {long} |");
    let expected = format!(
        "<pre>K   | V\n----+-{}\na   | {}\n    | {}</pre>",
        "-".repeat(54),
        "x".repeat(54),
        "x".repeat(46)
    );
    assert_eq!(md(&doc), expected);
}

// ---------------------------------------------------------------------------------------
// Definition lists
// ---------------------------------------------------------------------------------------

#[test]
fn deflist_lazy_continuation() {
    assert_eq!(
        md("Term 1\n\n:   Definition 1\nwith lazy continuation."),
        "<b>Term 1</b>\n  — Definition 1\n    with lazy continuation."
    );
}

#[test]
fn deflist_compact_style() {
    assert_eq!(
        md("Term 2\n  ~ Definition 2a\n  ~ Definition 2b"),
        "<b>Term 2</b>\n  — Definition 2a\n  — Definition 2b"
    );
    assert_eq!(md("Intro\nTerm\n: Def"), "Intro\n\n<b>Term</b>\n  — Def");
}

#[test]
fn deflist_term_html_is_reused() {
    assert_eq!(
        md("Term with *it*\n: Def"),
        "<b>Term with <i>it</i></b>\n  — Def"
    );
}

#[test]
fn deflist_code_and_extra_paragraphs() {
    assert_eq!(
        md("Term\n\n:   Def\n\n        code <x>\n\n    Third para\n\nAfter"),
        "<b>Term</b>\n  — Def\n\n<pre>code &lt;x&gt;</pre>\n\n    Third para\n\nAfter"
    );
}

#[test]
fn deflist_marker_without_term_is_text() {
    let out = md(": text");
    assert!(!out.contains("—"), "{out}");
    assert!(out.contains("text"), "{out}");
}

// ---------------------------------------------------------------------------------------
// Definitions: references, footnotes, abbreviations
// ---------------------------------------------------------------------------------------

#[test]
fn reference_definitions_are_removed() {
    assert_eq!(md("[id]: https://example.com \"Title\"\n\ntext"), "text");
    assert_eq!(md("text\n\n[id]: <https://example.com>"), "text");
}

#[test]
fn reference_link_uses_late_definition() {
    let out = md("see [x][id]\n\n[id]: https://example.com/a");
    assert!(out.contains("<a href=\"https://example.com/a\">"), "{out}");
    assert!(!out.contains("[id]:"), "{out}");
    assert_balanced(&out);
}

#[test]
fn unreferenced_footnote_is_still_listed() {
    assert_eq!(md("[^a]: Alone"), "──────\n¹ Alone");
}

#[test]
fn footnote_appendix_with_paragraphs() {
    let out = md("Text[^n] here\n\n[^n]: First\n\n    Second\n\nTail");
    assert!(out.ends_with("──────\n¹ First\n  Second"), "{out}");
    assert!(out.contains("Tail"), "{out}");
    assert!(!out.contains("[^n]:"), "{out}");
    assert_balanced(&out);
}

#[test]
fn footnote_continuation_lines_are_lazy() {
    assert_eq!(
        md("[^a]: one\ntwo\n\n[^b]: three"),
        "──────\n¹ one\ntwo\n² three"
    );
}

#[test]
fn abbreviations_are_appended() {
    assert_eq!(
        md("*[HTML]: Hyper Text Markup Language\n\nuse HTML"),
        "use HTML\n\n──────\nHTML — Hyper Text Markup Language"
    );
}

// ---------------------------------------------------------------------------------------
// Joining model
// ---------------------------------------------------------------------------------------

#[test]
fn joining_model() {
    assert_eq!(md("a\nb"), "a\nb");
    assert_eq!(md("a\n\n\n\nb"), "a\n\nb");
    assert_eq!(md("a\r\n\r\n- b"), "a\n\n• b");
    assert_eq!(md("<script>"), "&lt;script&gt;");
}

#[test]
fn never_three_newlines_and_always_balanced() {
    let doc = "# H\n\n\n> q\n\n\n- a\n\n\n```\nx\n```\n\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n\n::: tip\nx\n:::\n\n\ntext";
    let out = md(doc);
    assert!(!out.contains("\n\n\n"), "{out:?}");
    assert_balanced(&out);
}

#[test]
fn odd_inputs_never_panic_and_stay_balanced() {
    let inputs = [
        "\n",
        ">",
        "> ",
        "- ",
        "-",
        "1.",
        "1. ",
        "|",
        "|\n|",
        "| a |\n|",
        ":::",
        "::: a",
        ":::\n:::",
        "[^a]:",
        "[a]:",
        "[]: x",
        "*[A]:",
        "*[]: x",
        "~~~",
        "    ",
        "\t",
        "# ",
        ":",
        ": x",
        "Term\n:",
        "Term\n: ",
        "===",
        "a\n===",
        "- a\n\n",
        "- a\n\n\n  b\n\n  > q",
        "> ```\n> x",
        "::: a\n```\n:::",
        "| a | b |\n|:---|\n",
        "| a |\n| - |\n| b |",
    ];
    for input in inputs {
        let out = md(input);
        assert_balanced(&out);
        assert!(!out.contains("\n\n\n"), "{input:?} -> {out:?}");
    }
}

// ---------------------------------------------------------------------------------------
// Acceptance fixture
// ---------------------------------------------------------------------------------------

#[test]
fn markdown_it_demo_renders_well() {
    let src = include_str!("../../testdata/markdown_it_demo.md");
    let out = md(src);
    assert_balanced(&out);
    assert!(!out.contains("\n\n\n"), "{out}");

    // Lists.
    assert!(
        out.contains(
            "◦ Marker character change forces new list start:\n    ▪ Ac tristique libero volutpat at\n    ▪ Facilisis in pretium nisl aliquet\n    ▪ Nulla volutpat aliquam velit\n• Very easy!"
        ),
        "{out}"
    );
    assert!(out.contains("57. foo\n58. bar"), "{out}");
    // Code.
    assert!(
        out.contains("<pre>// Some comments\nline 1 of code\nline 2 of code\nline 3 of code</pre>"),
        "{out}"
    );
    assert!(
        out.contains("<pre><code class=\"language-js\">const foo = function (bar) {"),
        "{out}"
    );
    // Tables are monospace blocks and fit the width cap.
    assert!(out.contains("<pre>Option | Description"), "{out}");
    for line in out.lines().filter(|l| l.contains(" | ")) {
        assert!(line.chars().count() <= 70, "{line}");
    }
    // Definition lists.
    assert!(
        out.contains("<b>Term 1</b>\n  — Definition 1\n    with lazy continuation."),
        "{out}"
    );
    assert!(
        out.contains("<b>Term 2</b>\n  — Definition 2a\n  — Definition 2b"),
        "{out}"
    );
    // Container.
    assert!(
        out.contains(
            "<blockquote>\u{26A0}\u{FE0F} <b>Warning</b>\n<i>here be dragons</i></blockquote>"
        ),
        "{out}"
    );
    // Definitions were removed from the body and shown in the appendix.
    assert!(!out.contains("[^first]:"), "{out}");
    assert!(!out.contains("*[HTML]:"), "{out}");
    assert!(!out.contains("[id]:"), "{out}");
    assert!(
        out.contains("──────\n¹ Footnote <b>can have markup</b>\n  and multiple paragraphs.\n² Footnote text.\n³ Text of inline footnote\n\nHTML — Hyper Text Markup Language"),
        "{out}"
    );
}

// ---------------------------------------------------------------------------------------
// Robustness / timing
// ---------------------------------------------------------------------------------------

#[test]
fn pathological_inputs_are_fast() {
    assert_fast("gt x20000", &">".repeat(20_000));
    assert_fast("'> ' x10000", &"> ".repeat(10_000));
    assert_fast("'- ' x10000", &"- ".repeat(10_000));
    let increasing: Vec<String> = (0..20_000)
        .map(|i| format!("{}- x", " ".repeat(i / 100)))
        .collect();
    assert_fast("increasing indent", &increasing.join("\n"));
    assert_fast("pipes x20000", &"|".repeat(20_000));
    assert_fast(
        "wide table header",
        &format!("{}\n{}", "|a".repeat(5000), "|---"),
    );
    assert_fast("containers", &":::\n".repeat(5000));
    assert_fast("footnote defs", &"[^a]: x\n".repeat(5000));
    assert_fast("hashes", &"#".repeat(20_000));
    assert_fast("backticks", &"`".repeat(20_000));
}

#[test]
fn pathological_inputs_stay_balanced() {
    for input in [
        ">".repeat(20_000),
        "> ".repeat(10_000),
        "- ".repeat(10_000),
        ":::\n".repeat(500),
        "::: a\n".repeat(500),
        "`".repeat(2000),
    ] {
        assert_balanced(&md(&input));
    }
}
