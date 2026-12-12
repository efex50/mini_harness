//! Inline-level unit tests for the Markdown -> Telegram-HTML converter.
//!
//! Most tests drive `render_inline` directly with a hand-built [`InlineCtx`] so they do not
//! depend on the block layer's reference / footnote pre-pass.

use std::time::Instant;

use super::super::markdown_inline::{Footnote, InlineCtx, render_inline, superscript_number};
use super::markdown_to_telegram_html;

const HEART: &str = "\u{2764}\u{fe0f}";

fn r(s: &str) -> String {
    let mut ctx = InlineCtx::new();
    render_inline(s, &mut ctx)
}

/// Asserts that only the allowed Telegram tags appear and that they are properly nested.
fn assert_balanced(html: &str) {
    let mut stack: Vec<String> = Vec::new();
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        let after = &rest[lt + 1..];
        let gt = after
            .find('>')
            .unwrap_or_else(|| panic!("unterminated tag in {html}"));
        let tag = &after[..gt];
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(
                stack.pop().as_deref(),
                Some(name),
                "mismatched close tag </{name}> in {html}"
            );
        } else {
            let name = tag.split_whitespace().next().unwrap_or("");
            assert!(
                matches!(name, "b" | "i" | "u" | "s" | "tg-spoiler" | "a" | "code"),
                "unexpected tag <{tag}> in {html}"
            );
            stack.push(name.to_string());
        }
        rest = &after[gt + 1..];
    }
    assert!(stack.is_empty(), "unclosed tags {stack:?} in {html}");
}

#[test]
fn inline_smoke() {
    assert_eq!(markdown_to_telegram_html("**b**"), "<b>b</b>");
}

#[test]
fn raw_html_is_never_passed_through() {
    assert_eq!(
        r("<script>alert(1)</script>"),
        "&lt;script&gt;alert(1)&lt;/script&gt;"
    );
    assert_eq!(
        r("<img src=x onerror=alert(1)>"),
        "&lt;img src=x onerror=alert(1)&gt;"
    );
    assert_eq!(r("a & b < c > d"), "a &amp; b &lt; c &gt; d");
    let out = markdown_to_telegram_html("<script>alert(1)</script>");
    assert!(!out.contains("<script"), "{out}");
}

#[test]
fn emphasis_basics_and_nesting() {
    assert_eq!(r("**kalın**"), "<b>kalın</b>");
    assert_eq!(r("__çift alt__"), "<b>çift alt</b>");
    assert_eq!(r("*italik*"), "<i>italik</i>");
    assert_eq!(r("_alt çizgi_"), "<i>alt çizgi</i>");
    assert_eq!(r("~~çizili~~"), "<s>çizili</s>");
    assert_eq!(r("***ikisi***"), "<b><i>ikisi</i></b>");
    assert_eq!(
        r("**kalın ve *italik* ile ~~çizili~~**"),
        "<b>kalın ve <i>italik</i> ile <s>çizili</s></b>"
    );
    assert_eq!(
        r("*italik içinde **kalın***"),
        "<i>italik içinde <b>kalın</b></i>"
    );
    assert_eq!(r("**kalın *italik***"), "<b>kalın <i>italik</i></b>");
    assert_eq!(r("**bold *italic***"), "<b>bold <i>italic</i></b>");
    assert_eq!(
        r("my_snake_case_var _italic_ __bold__ **b *i* ~~s~~** ***bi*** `a**b` `` `x` ``"),
        "my_snake_case_var <i>italic</i> <b>bold</b> <b>b <i>i</i> <s>s</s></b> <b><i>bi</i></b> <code>a**b</code> <code>`x`</code>"
    );
}

#[test]
fn identifiers_with_underscores_are_untouched() {
    assert_eq!(
        r("snake_case_identifier foo_bar_baz mini_harness a__b__c"),
        "snake_case_identifier foo_bar_baz mini_harness a__b__c"
    );
    assert_eq!(r("file_name.rs and my_var_2"), "file_name.rs and my_var_2");
}

#[test]
fn unclosed_markers_stay_literal_and_balanced() {
    assert_eq!(r("**unterminated"), "**unterminated");
    assert_eq!(r("*lonely"), "*lonely");
    assert_eq!(r("__x"), "__x");
    assert_eq!(r("~~x"), "~~x");
    for partial in [
        "**unterminated",
        "*a",
        "_a",
        "~~x",
        "++x",
        "==x",
        "||x",
        "[a](",
        "[a",
        "![a",
        "^[x",
        "`x",
        "**a *b**",
        "*a **b*",
        "__a _b__",
        "**a ~~b** c~~",
        "[yarım](https://example.com",
        "***",
        "~",
        "^",
        "\\",
    ] {
        assert_balanced(&r(partial));
    }
}

#[test]
fn ins_mark_spoiler() {
    assert_eq!(r("++Inserted text++"), "<u>Inserted text</u>");
    assert_eq!(r("==Marked text=="), "<b>Marked text</b>");
    assert_eq!(r("||secret||"), "<tg-spoiler>secret</tg-spoiler>");
    assert_eq!(r("Use ==highlight== here"), "Use <b>highlight</b> here");
    assert_eq!(
        r("**a ++b++ ||c||**"),
        "<b>a <u>b</u> <tg-spoiler>c</tg-spoiler></b>"
    );
    // Not delimiters: plain operators.
    assert_eq!(r("C++ and C++"), "C++ and C++");
    assert_eq!(r("a == b"), "a == b");
    assert_eq!(r("x==y"), "x==y");
    assert_eq!(r("a || b"), "a || b");
    assert_eq!(r("i++; j++"), "i++; j++");
}

#[test]
fn nested_distinct_delimiters() {
    assert_eq!(
        r("**~~++==||__x__||==++~~**"),
        "<b><s><u><b><tg-spoiler><b>x</b></tg-spoiler></b></u></s></b>"
    );
}

#[test]
fn sub_and_superscript() {
    assert_eq!(r("H~2~O"), "H₂O");
    assert_eq!(r("19^th^"), "19ᵗʰ");
    assert_eq!(r("x^2^ + y^n^"), "x² + yⁿ");
    assert_eq!(r("CO~2~"), "CO₂");
    assert_eq!(r("a^+^ b~(i)~"), "a⁺ b₍ᵢ₎");
    // Unmappable content: markers dropped, content kept as plain text.
    assert_eq!(r("~Strikethrough~~"), "Strikethrough~");
    assert_eq!(r("x^q^"), "xq");
    assert_eq!(r("~foo~"), "foo");
    // Whitespace in the content, or no closer: untouched.
    assert_eq!(r("a^b c^"), "a^b c^");
    assert_eq!(r("~/path and ~/other"), "~/path and ~/other");
    assert_eq!(r("a ~ b"), "a ~ b");
    assert_eq!(r("2^10"), "2^10");
}

#[test]
fn backslash_escapes() {
    assert_eq!(r(r"\*not italic\*"), "*not italic*");
    assert_eq!(r(r"\_x\_"), "_x_");
    assert_eq!(r(r"\`not code\`"), "`not code`");
    assert_eq!(r(r"\<b>"), "&lt;b&gt;");
    assert_eq!(r(r"\&amp;"), "&amp;amp;");
    // Escaped characters are excluded from typography.
    assert_eq!(r(r"\(c)"), "(c)");
    assert_eq!(r(r#"\"x\""#), "\"x\"");
    // Backslash before a non-punctuation char stays (Windows paths).
    assert_eq!(r(r"C:\Users\me"), r"C:\Users\me");
    // Trailing backslash (hard break) is dropped.
    assert_eq!(r("abc\\"), "abc");
    assert_eq!(r(r"a\\b"), r"a\b");
}

#[test]
fn code_spans() {
    assert_eq!(r("`a**b`"), "<code>a**b</code>");
    assert_eq!(r("`` `x` ``"), "<code>`x`</code>");
    assert_eq!(r("```inline```"), "<code>inline</code>");
    assert_eq!(r("`yarım kod"), "`yarım kod");
    assert_eq!(
        r("`**bold** <tag> & _x_`"),
        "<code>**bold** &lt;tag&gt; &amp; _x_</code>"
    );
    // No typography / emoji / emoticons inside code.
    assert_eq!(
        r("`(c) :) \"x\" :wink: ...`"),
        "<code>(c) :) \"x\" :wink: ...</code>"
    );
    // Delimiters do not pair across a code span.
    assert_eq!(r("**a `b**` c**"), "<b>a <code>b**</code> c</b>");
}

#[test]
fn autolinks() {
    assert_eq!(r("<https://example.com/a_b>"), "https://example.com/a_b");
    assert_eq!(r("<HTTP://EXAMPLE.COM>"), "HTTP://EXAMPLE.COM");
    assert_eq!(r("<user@host.tld>"), "user@host.tld");
    assert_eq!(r("see <https://x.com/a>."), "see https://x.com/a.");
    assert_eq!(r("<notaurl>"), "&lt;notaurl&gt;");
    assert_eq!(r("<https://a b>"), "&lt;https://a b&gt;");
    assert_eq!(r("<ftp://x>"), "&lt;ftp://x&gt;");
}

#[test]
fn bare_urls_are_verbatim() {
    assert_eq!(
        r("see https://x.com/a_b_c*d* now"),
        "see https://x.com/a_b_c*d* now"
    );
    assert_eq!(
        r("(see https://example.com/a.)"),
        "(see https://example.com/a.)"
    );
    assert_eq!(
        r("wiki https://en.wikipedia.org/wiki/Rust_(lang) ok"),
        "wiki https://en.wikipedia.org/wiki/Rust_(lang) ok"
    );
    assert_eq!(r("HTTP://X.COM/path!"), "HTTP://X.COM/path!");
    assert_eq!(
        r("www.example.com/a?b=1&c=2"),
        "www.example.com/a?b=1&amp;c=2"
    );
    // No typography or emoji inside URLs.
    assert_eq!(r("https://x.com/a...b:wink:"), "https://x.com/a...b:wink:");
    // A lone scheme is not a URL.
    assert_eq!(r("http:// x"), "http:// x");
    // The trailing `*` of a surrounding emphasis is found by the opener first.
    assert_eq!(r("**https://x.com**"), "<b>https://x.com</b>");
}

#[test]
fn inline_links() {
    assert_eq!(
        r("[site](http://example.com)"),
        "<a href=\"http://example.com\">site</a>"
    );
    assert_eq!(
        r("[ok](https://example.com/a_(b)?x=1&y=\"2\")"),
        "<a href=\"https://example.com/a_(b)?x=1&amp;y=&quot;2&quot;\">ok</a>"
    );
    assert_eq!(
        r("[sec](https://example.com/a?x=1&y=\"2\"<3>)"),
        "<a href=\"https://example.com/a?x=1&amp;y=&quot;2&quot;&lt;3&gt;\">sec</a>"
    );
    assert_eq!(
        r("[Rust](https://en.wikipedia.org/wiki/Rust_(lang))"),
        "<a href=\"https://en.wikipedia.org/wiki/Rust_(lang)\">Rust</a>"
    );
    assert_eq!(
        r("[**kalın** ve `kod`](https://example.com)"),
        "<a href=\"https://example.com\"><b>kalın</b> ve <code>kod</code></a>"
    );
    assert_eq!(
        r("[it's](https://x.com)"),
        "<a href=\"https://x.com\">it’s</a>"
    );
}

#[test]
fn link_titles_and_angle_destinations() {
    assert_eq!(
        r("[a](https://x.com \"title text!\")"),
        "<a href=\"https://x.com\">a</a>"
    );
    assert_eq!(
        r("[a](https://x.com 'title')"),
        "<a href=\"https://x.com\">a</a>"
    );
    assert_eq!(
        r("[a](https://x.com (title))"),
        "<a href=\"https://x.com\">a</a>"
    );
    assert_eq!(
        r("[a](<https://x.com/p>)"),
        "<a href=\"https://x.com/p\">a</a>"
    );
    assert_eq!(r("[a]( https://x.com )"), "<a href=\"https://x.com\">a</a>");
}

#[test]
fn unsafe_links_stay_literal() {
    for bad in [
        "[bad](javascript:alert(1))",
        "[bad](JaVaScRiPt:alert(1))",
        "[data](data:text/html,hi)",
        "[rel](/etc/passwd)",
        "[x](tg://user?id=1)",
        "[x](./secret.txt)",
        "[](https://x.com)",
    ] {
        let out = r(bad);
        assert!(!out.contains("<a"), "unexpected <a in {bad} -> {out}");
    }
    assert_eq!(
        r("[bad](javascript:alert(1))"),
        "[bad](javascript:alert(1))"
    );
    assert_eq!(r("[x](./secret.txt)"), "[x](./secret.txt)");
}

#[test]
fn nested_links_are_flattened() {
    assert_eq!(
        r("[nested [x](https://evil.com)](HTTPS://OK.COM)"),
        "<a href=\"HTTPS://OK.COM\">nested [x](https://evil.com)</a>"
    );
}

#[test]
fn brackets_with_escapes_and_code() {
    assert_eq!(
        r(r"[\<ins>](https://x)"),
        "<a href=\"https://x\">&lt;ins&gt;</a>"
    );
    assert_eq!(
        r(r"\[not a link\](https://x.com)"),
        "[not a link](https://x.com)"
    );
    assert_eq!(r("[REDACTED]"), "[REDACTED]");
    assert_eq!(r("[x] done [ ] todo"), "[x] done [ ] todo");
    assert_eq!(
        r("[a `]` b](https://x.com)"),
        "<a href=\"https://x.com\">a <code>]</code> b</a>"
    );
    assert_eq!(
        r("[yarım](https://example.com"),
        "[yarım](https://example.com"
    );
}

#[test]
fn reference_links() {
    let mut ctx = InlineCtx::new();
    ctx.add_ref("Docs", "https://docs.rs");
    ctx.add_ref("bad", "javascript:alert(1)");
    let mut go = |s: &str| render_inline(s, &mut ctx);
    assert_eq!(go("[text][docs]"), "<a href=\"https://docs.rs\">text</a>");
    assert_eq!(go("[Docs][]"), "<a href=\"https://docs.rs\">Docs</a>");
    assert_eq!(go("[docs]"), "<a href=\"https://docs.rs\">docs</a>");
    assert_eq!(go("[DOCS]"), "<a href=\"https://docs.rs\">DOCS</a>");
    assert_eq!(
        go("[**b**][docs]"),
        "<a href=\"https://docs.rs\"><b>b</b></a>"
    );
    // Undefined labels stay literal.
    assert_eq!(go("[REDACTED]"), "[REDACTED]");
    assert_eq!(go("[x][nope]"), "[x][nope]");
    // Unsafe reference URL stays literal.
    assert_eq!(go("[bad]"), "[bad]");
    // No refs registered -> nothing special.
    assert_eq!(r("[docs]"), "[docs]");
}

#[test]
fn images() {
    let mut ctx = InlineCtx::new();
    ctx.add_ref("id", "https://img.example/x.png");
    let mut go = |s: &str| render_inline(s, &mut ctx);
    assert_eq!(
        go("![alt](https://example.com/a.png)"),
        "🖼 <a href=\"https://example.com/a.png\">alt</a>"
    );
    assert_eq!(
        go("![Stormtroopocat](https://octodex.github.com/images/s.jpg \"The Stormtroopocat\")"),
        "🖼 <a href=\"https://octodex.github.com/images/s.jpg\">Stormtroopocat</a>"
    );
    assert_eq!(
        go("![a](<https://example.com/a.png>)"),
        "🖼 <a href=\"https://example.com/a.png\">a</a>"
    );
    assert_eq!(
        go("![](https://example.com/a.png)"),
        "🖼 <a href=\"https://example.com/a.png\">image</a>"
    );
    assert_eq!(
        go("![Alt text][id]"),
        "🖼 <a href=\"https://img.example/x.png\">Alt text</a>"
    );
    assert_eq!(
        go("![id][]"),
        "🖼 <a href=\"https://img.example/x.png\">id</a>"
    );
    assert_eq!(
        go("![id]"),
        "🖼 <a href=\"https://img.example/x.png\">id</a>"
    );
    assert_eq!(
        go(r"![a \<b\> & c](https://x.com/i.png)"),
        "🖼 <a href=\"https://x.com/i.png\">a &lt;b&gt; &amp; c</a>"
    );
    // Unsafe / relative URLs: alt text only, no anchor.
    assert_eq!(go("![x](./local.png)"), "🖼 x");
    assert_eq!(go("![x](javascript:alert(1))"), "🖼 x");
    // Undefined reference: literal text.
    assert_eq!(go("![x][nope]"), "![x][nope]");
    // Inside a link the image never becomes a nested anchor.
    assert_eq!(
        go("[![alt](https://a.com/i.png)](https://b.com)"),
        "<a href=\"https://b.com\">🖼 alt</a>"
    );
}

#[test]
fn footnotes_numbering() {
    let mut ctx = InlineCtx::new();
    ctx.add_footnote_def("a", "A body".to_string());
    ctx.add_footnote_def("B", "B body".to_string());
    assert_eq!(
        render_inline("x[^a] y^[inline note] z[^b] w[^A]", &mut ctx),
        "x¹ y² z³ w¹"
    );
    assert_eq!(ctx.footnotes.len(), 3);
    assert_eq!(ctx.footnotes[0], Footnote::Defined("a".to_string()));
    assert_eq!(
        ctx.footnotes[1],
        Footnote::Inline("inline note".to_string())
    );
    assert_eq!(ctx.footnotes[2], Footnote::Defined("b".to_string()));
    // Undefined reference stays literal and does not consume a number.
    assert_eq!(render_inline("q[^zz] r^[two]", &mut ctx), "q[^zz] r⁴");
    assert_eq!(ctx.footnotes.len(), 4);
}

#[test]
fn footnote_demo_line() {
    let mut ctx = InlineCtx::new();
    ctx.add_footnote_def("first", "First".to_string());
    assert_eq!(
        render_inline("Footnote 1 link[^first].", &mut ctx),
        "Footnote 1 link¹."
    );
    assert_eq!(superscript_number(12), "¹²");
    assert_eq!(superscript_number(3), "³");
}

#[test]
fn inline_footnote_without_closing_bracket_is_literal() {
    let mut ctx = InlineCtx::new();
    assert_eq!(render_inline("2^[x", &mut ctx), "2^[x");
    assert!(ctx.footnotes.is_empty());
    assert_eq!(render_inline("a^[]", &mut ctx), "a^[]");
    assert!(ctx.footnotes.is_empty());
}

#[test]
fn emoji_shortcodes() {
    assert_eq!(
        r("Classic markup: :wink: :cry: :laughing: :yum:"),
        "Classic markup: 😉 😢 😆 😋"
    );
    assert_eq!(r(":smile: :+1: :-1: :100: :tada:"), "😄 👍 👎 💯 🎉");
    assert_eq!(r(":heart:"), HEART);
    assert_eq!(r(":WINK:"), "😉");
    // Unknown names, times and paths stay literal.
    assert_eq!(r(":unknown_name:"), ":unknown_name:");
    assert_eq!(r("10:30:45"), "10:30:45");
    assert_eq!(r("std::vec::Vec"), "std::vec::Vec");
    assert_eq!(r("key:fire:value"), "key:fire:value");
    assert_eq!(r("::"), "::");
}

#[test]
fn emoticons_only_as_standalone_tokens() {
    assert_eq!(
        r("Shortcuts (emoticons): :-) :-( 8-) ;)"),
        "Shortcuts (emoticons): 😃 😦 😎 😉"
    );
    assert_eq!(r(":) :( :D :P ;-) :-D :-P :'("), "😃 😦 😄 😛 😉 😄 😛 😢");
    assert_eq!(r("h1 Heading 8-)"), "h1 Heading 😎");
    assert_eq!(r("I <3 you"), format!("I {HEART} you"));
    assert_eq!(r("(:))"), "(😃)");
    assert_eq!(r("ok :)."), "ok 😃.");
    assert_eq!(r("__Advertisement :)__"), "<b>Advertisement 😃</b>");
    assert_eq!(r("*a* :)"), "<i>a</i> 😃");
    // Glued to words: untouched.
    assert_eq!(r("time:)"), "time:)");
    assert_eq!(r(":Dog"), ":Dog");
    assert_eq!(r("x<3"), "x&lt;3");
    assert_eq!(r("a:Pb"), "a:Pb");
}

#[test]
fn typographer_replacements() {
    assert_eq!(r("(c) (C) (r) (R) (tm) (TM) +-"), "© © ® ® ™ ™ ±");
    assert_eq!(r("fn(c) and f(r)"), "fn(c) and f(r)");
    assert_eq!(r("a (c) b"), "a © b");
    assert_eq!(
        r("test.. test... test..... test?..... test!...."),
        "test.. test… test… test?.. test!.."
    );
    assert_eq!(r("../path and 1..10"), "../path and 1..10");
    assert_eq!(r("!!!!!! ???? ,,  -- ---"), "!!! ??? ,  – —");
    assert_eq!(r("wow!!! really???"), "wow!!! really???");
    assert_eq!(r("a,,b"), "a,b");
}

#[test]
fn dashes_need_surrounding_whitespace() {
    assert_eq!(r("--permission"), "--permission");
    assert_eq!(r("foo---bar"), "foo---bar");
    assert_eq!(r("a -- b"), "a – b");
    assert_eq!(r("a --- b"), "a — b");
    assert_eq!(r("a-b - c"), "a-b - c");
    assert_eq!(r("----"), "----");
}

#[test]
fn smart_quotes() {
    assert_eq!(
        r("\"Smartypants, double quotes\" and 'single quotes'"),
        "“Smartypants, double quotes” and ‘single quotes’"
    );
    assert_eq!(r("don't"), "don’t");
    assert_eq!(r("(see \"x\")"), "(see “x”)");
    assert_eq!(r("**\"hi\"**"), "<b>“hi”</b>");
    // Real neighbouring character before a run counts (here: the closing backtick).
    assert_eq!(r("`bug_report`'a"), "<code>bug_report</code>’a");
    assert_eq!(r("a—\"b\""), "a—“b”");
}

#[test]
fn demo_lines_match_markdown_it() {
    assert_eq!(r("h1 Heading 8-)"), "h1 Heading 😎");
    assert_eq!(r("++Inserted text++"), "<u>Inserted text</u>");
    assert_eq!(r("==Marked text=="), "<b>Marked text</b>");
    assert_eq!(r("19^th^"), "19ᵗʰ");
    assert_eq!(r("H~2~O"), "H₂O");
    assert_eq!(r("~Strikethrough~~"), "Strikethrough~");
}

#[test]
fn typography_applies_inside_emphasis_and_links() {
    assert_eq!(r("**it's (c)**"), "<b>it’s ©</b>");
    assert_eq!(
        r("[wait... :)](https://x.com)"),
        "<a href=\"https://x.com\">wait… 😃</a>"
    );
}

#[test]
fn output_is_always_balanced_for_mixed_garbage() {
    for input in [
        "*a _b* c_",
        "**a __b** c__",
        "~~a **b~~ c**",
        "++a ==b++ c==",
        "||a ~~b|| c~~",
        "[a *b](https://x.com) c*",
        "*[a*](https://x.com)",
        "**[a](https://x.com)**",
        "`a *b` c*",
        "![a *b](https://x.com/i.png) c*",
        "^[a **b] c**",
        "[^x *y] z*",
        "<a *b> c*",
        "\\*a* \\**b**",
        "((((**))))__",
        "a\\",
    ] {
        assert_balanced(&r(input));
    }
}

fn timed(label: &str, input: &str) -> String {
    let start = Instant::now();
    let out = r(input);
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_millis() < 200,
        "{label}: took {elapsed:?} (len {})",
        input.len()
    );
    out
}

#[test]
fn pathological_inputs_render_in_linear_time() {
    let cases: Vec<(&str, String)> = vec![
        ("stars", "*".repeat(20_000)),
        ("underscores", "_".repeat(20_000)),
        ("star-underscore", "*_".repeat(10_000)),
        ("open brackets", "[".repeat(20_000)),
        ("open links", "[a](".repeat(5_000)),
        ("tildes", "~".repeat(20_000)),
        ("carets", "^".repeat(20_000)),
        ("plus", "+".repeat(20_000)),
        ("equals", "=".repeat(20_000)),
        ("pipes", "|".repeat(20_000)),
        ("backtick-a", "`a".repeat(10_000)),
        ("unclosed bold", "**a ".repeat(5_000)),
        ("image openers", "![".repeat(10_000)),
        ("backslashes", "\\".repeat(20_000)),
        ("colons", ":".repeat(20_000)),
        (
            "nested brackets",
            format!("{}x{}", "[".repeat(5_000), "]".repeat(5_000)),
        ),
        ("dots", ".".repeat(20_000)),
        ("dashes", format!("a {} b", "-".repeat(20_000))),
        ("bangs", "!?".repeat(10_000)),
        ("lt", "<".repeat(20_000)),
        ("urls", "http://".repeat(3_000)),
    ];
    for (label, input) in &cases {
        let out = timed(label, input);
        assert_balanced(&out);
    }
}

#[test]
fn pathological_outputs_are_sane() {
    // `[` runs without a closer are plain text.
    assert_eq!(r(&"[".repeat(50)), "[".repeat(50));
    // Long dot runs collapse to one ellipsis.
    assert_eq!(r(&".".repeat(1_000)), "…");
    // Escapes pair up from the left.
    assert_eq!(r(&"\\".repeat(4)), "\\\\");
}
