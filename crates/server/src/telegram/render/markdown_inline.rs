//! Inline Markdown -> Telegram-HTML renderer (emphasis, code spans, links, images,
//! footnote references, typography, emoji).
//!
//! Interface contract used by the block layer in `markdown.rs` (do not change signatures
//! without updating both files):
//! - [`InlineCtx`]: per-document state (link reference definitions, footnote definitions and
//!   footnote numbering in order of first use).
//! - [`render_inline`]: renders one inline run (a paragraph line, heading text, list item text,
//!   table-free cell text, ...) into balanced Telegram HTML.
//! - [`superscript_number`]: `3` -> `"³"`, `12` -> `"¹²"`.
//! - [`normalize_label`]: reference/footnote label normalisation (ASCII-case-folded,
//!   internal whitespace collapsed, trimmed).
//! - [`is_safe_http_url`]: only `http://` / `https://` URLs may become `<a href>`.
//!
//! Output uses ONLY `<b> <i> <u> <s> <tg-spoiler> <a href> <code>`; raw HTML in the source is
//! always escaped, never passed through.
//!
//! # Scan priority (per position, left to right)
//! 1. backslash escapes, 2. code spans, 3. `<autolinks>`, 4. bare URLs, 5. images,
//! 6. `^[inline footnotes]`, 7. `[^footnote refs]`, 8. links / reference links,
//! 9. emphasis-like delimiters (`***` `**` `__` `*` `_` `~~` `++` `==` `||`, sub/superscript).
//! Everything not consumed by one of those is a *plain run* that goes through
//! [`typography::push_plain`] (emoji, emoticons, typographer, smart quotes, HTML escaping).
//!
//! # Complexity
//! Every call precomputes (a) a skip table for backslash escapes and code spans and (b) the
//! matching `]` of every `[` with one stack pass. Closer searches for a delimiter kind remember
//! the lowest start position that failed (a closer's validity never depends on its opener, so a
//! failed search from `p` implies failure from any later position). Link destination scans share
//! a work budget proportional to the input length. Recursion is capped at [`MAX_DEPTH`].
//!
//! # Sub/superscript note
//! `~x~` / `^x^` are converted only when every character has a Unicode sub/superscript form;
//! otherwise the markers are dropped and the content is rendered as plain text. Consequently
//! `~Strikethrough~~` renders as `Strikethrough~` (no broken tags, no `~~` left over).

use std::collections::HashMap;

use super::{escape_html, escape_html_attr};

mod emoji;
mod scripts;
mod typography;

/// One footnote in order of first use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Footnote {
    /// `[^label]` reference to a `[^label]: ...` definition (normalized label).
    Defined(String),
    /// Inline footnote `^[raw markdown]`.
    Inline(String),
}

/// Per-document inline rendering state, filled by the block layer's pre-pass.
#[derive(Debug, Default)]
pub(super) struct InlineCtx {
    /// Link reference definitions: normalized label -> URL (title dropped). First wins.
    pub(super) refs: HashMap<String, String>,
    /// Footnote definitions: normalized label -> raw Markdown body (paragraphs joined by "\n\n").
    pub(super) footnote_defs: HashMap<String, String>,
    /// Footnotes in order of first use; number = index + 1.
    pub(super) footnotes: Vec<Footnote>,
    /// normalized label -> footnote number (1-based) for already-referenced definitions.
    footnote_numbers: HashMap<String, usize>,
}

impl InlineCtx {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Registers a link reference definition (first definition of a label wins).
    pub(super) fn add_ref(&mut self, label: &str, url: &str) {
        self.refs
            .entry(normalize_label(label))
            .or_insert_with(|| url.to_string());
    }

    /// Registers a footnote definition body (first definition of a label wins).
    pub(super) fn add_footnote_def(&mut self, label: &str, body: String) {
        self.footnote_defs
            .entry(normalize_label(label))
            .or_insert(body);
    }

    /// Returns the 1-based number of the defined footnote `label`, assigning the next number on
    /// first use. `None` when no definition exists (the reference then stays literal text).
    pub(super) fn footnote_number(&mut self, label: &str) -> Option<usize> {
        let key = normalize_label(label);
        if let Some(&n) = self.footnote_numbers.get(&key) {
            return Some(n);
        }
        if !self.footnote_defs.contains_key(&key) {
            return None;
        }
        self.footnotes.push(Footnote::Defined(key.clone()));
        let n = self.footnotes.len();
        self.footnote_numbers.insert(key, n);
        Some(n)
    }

    /// Registers an inline footnote `^[body]` and returns its 1-based number.
    pub(super) fn push_inline_footnote(&mut self, body: &str) -> usize {
        self.footnotes.push(Footnote::Inline(body.to_string()));
        self.footnotes.len()
    }
}

/// Normalizes a reference / footnote label: trim, collapse internal whitespace, lowercase.
pub(super) fn normalize_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Formats `n` with Unicode superscript digits (`12` -> `"¹²"`).
pub(super) fn superscript_number(n: usize) -> String {
    const DIGITS: [char; 10] = ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];
    n.to_string()
        .bytes()
        .map(|b| DIGITS[usize::from(b.saturating_sub(b'0')).min(9)])
        .collect()
}

/// Maximum nesting depth of recursive inline rendering; deeper content is escaped plain text.
const MAX_DEPTH: usize = 8;
/// Longest reference / footnote label that is looked up (CommonMark: 999 characters).
const MAX_LABEL_LEN: usize = 999;

// Delimiter kinds (indices into `Scanner::fail`).
const K_STRIKE: usize = 0; // ~~
const K_STAR3: usize = 1; // ***
const K_STAR2: usize = 2; // **
const K_UND2: usize = 3; // __
const K_STAR1: usize = 4; // *
const K_UND1: usize = 5; // _
const K_INS: usize = 6; // ++
const K_MARK: usize = 7; // ==
const K_SPOILER: usize = 8; // ||
const KINDS: usize = 9;

/// Renders one inline Markdown run into balanced Telegram HTML.
pub(super) fn render_inline(s: &str, ctx: &mut InlineCtx) -> String {
    render_inner(s, ctx, 0, false)
}

/// Legacy entry point without document state (no reference links / footnotes).
///
/// The block layer no longer calls this; it is kept (as a thin wrapper) only so that older call
/// sites keep compiling and can be deleted together with this function.
#[allow(dead_code)]
pub(super) fn render_inline_basic(s: &str, depth: usize, in_link: bool) -> String {
    let mut ctx = InlineCtx::new();
    render_inner(s, &mut ctx, depth, in_link)
}

fn render_inner(s: &str, ctx: &mut InlineCtx, depth: usize, in_link: bool) -> String {
    if depth >= MAX_DEPTH {
        return escape_html(s);
    }
    if s.is_empty() {
        return String::new();
    }
    Scanner::new(s, depth, in_link).run(ctx)
}

/// Result of trying one construct at a position.
enum Step {
    /// Replace the source bytes `[pos, end)` by this HTML (the pending plain run is flushed first).
    Emit(String, usize),
    /// Nothing matched: keep the next `n` bytes in the plain run.
    Plain(usize),
}

struct Scanner<'a> {
    s: &'a str,
    b: &'a [u8],
    depth: usize,
    in_link: bool,
    /// `skip[i] > i` when a backslash escape (2 bytes) or a code span / backtick run starts at
    /// `i`; the value is the position right after it.
    skip: Vec<usize>,
    /// `bmatch[i]` = index of the `]` matching the `[` at `i` (`usize::MAX` if none / not `[`).
    /// Empty when the input has no `[`.
    bmatch: Vec<usize>,
    /// Per delimiter kind: lowest start position whose closer search failed.
    fail: [usize; KINDS],
    /// Remaining work units for link destination / title scans.
    budget: usize,
}

impl<'a> Scanner<'a> {
    fn new(s: &'a str, depth: usize, in_link: bool) -> Self {
        let b = s.as_bytes();
        let skip = build_skip(b);
        let bmatch = if b.contains(&b'[') {
            build_bracket_match(b, &skip)
        } else {
            Vec::new()
        };
        Scanner {
            s,
            b,
            depth,
            in_link,
            skip,
            bmatch,
            fail: [usize::MAX; KINDS],
            budget: b.len().saturating_mul(8).saturating_add(1024),
        }
    }

    fn run(mut self, ctx: &mut InlineCtx) -> String {
        let s = self.s;
        let n = self.b.len();
        let mut out = String::with_capacity(n + n / 4 + 16);
        let mut i = 0usize;
        let mut run_start = 0usize;
        while i < n {
            let Some(&c) = self.b.get(i) else { break };
            match self.step(i, c, ctx) {
                Step::Plain(k) => i += k.max(1),
                Step::Emit(html, end) => {
                    let end = end.clamp(i + 1, n);
                    flush(&mut out, s, run_start, i);
                    out.push_str(&html);
                    i = end;
                    run_start = end;
                }
            }
        }
        flush(&mut out, s, run_start, n);
        out
    }

    fn step(&mut self, i: usize, c: u8, ctx: &mut InlineCtx) -> Step {
        match c {
            b'\\' => self.step_backslash(i),
            b'`' => self.step_code(i),
            b'<' => self.step_angle(i),
            b'h' | b'H' | b'w' | b'W' => self.step_bare_url(i),
            b'!' => self.step_image(i, ctx),
            b'[' => self.step_bracket(i, ctx),
            b'^' => self.step_caret(i, ctx),
            b'~' => self.step_tilde(i, ctx),
            b'*' => self.step_star(i, ctx),
            b'_' => self.step_underscore(i, ctx),
            b'+' | b'=' | b'|' => self.step_pair(i, c, ctx),
            _ => Step::Plain(1),
        }
    }

    // ----- small helpers -------------------------------------------------------------------

    fn prev_char(&self, i: usize) -> Option<char> {
        self.s.get(..i)?.chars().next_back()
    }

    fn next_char(&self, i: usize) -> Option<char> {
        self.s.get(i..)?.chars().next()
    }

    fn prev_nonws(&self, i: usize) -> bool {
        self.prev_char(i).is_some_and(|c| !c.is_whitespace())
    }

    fn nonws_after(&self, i: usize) -> bool {
        self.next_char(i).is_some_and(|c| !c.is_whitespace())
    }

    fn skip_end(&self, j: usize) -> usize {
        self.skip.get(j).copied().unwrap_or(0)
    }

    fn bm(&self, i: usize) -> Option<usize> {
        self.bmatch.get(i).copied().filter(|&m| m != usize::MAX)
    }

    fn at(&self, i: usize, pat: &[u8]) -> bool {
        self.b.get(i..).is_some_and(|r| r.starts_with(pat))
    }

    fn run_len(&self, i: usize, ch: u8) -> usize {
        self.b
            .get(i..)
            .map_or(0, |r| r.iter().take_while(|&&x| x == ch).count())
    }

    fn spend(&mut self) -> Option<()> {
        self.budget = self.budget.checked_sub(1)?;
        Some(())
    }

    fn skip_spaces(&mut self, mut j: usize) -> Option<usize> {
        while self.b.get(j).is_some_and(u8::is_ascii_whitespace) {
            self.spend()?;
            j += 1;
        }
        Some(j)
    }

    /// Renders `s[from..to]` recursively and wraps it in `open` / `close`.
    fn wrap(
        &self,
        ctx: &mut InlineCtx,
        open: &str,
        close: &str,
        from: usize,
        to: usize,
    ) -> Option<String> {
        let inner = self.s.get(from..to)?;
        let rendered = render_inner(inner, ctx, self.depth + 1, self.in_link);
        let mut html = String::with_capacity(open.len() + rendered.len() + close.len());
        html.push_str(open);
        html.push_str(&rendered);
        html.push_str(close);
        Some(html)
    }

    // ----- escapes / code / autolinks / bare URLs ------------------------------------------

    fn step_backslash(&self, i: usize) -> Step {
        match self.b.get(i + 1) {
            // Trailing backslash (hard line break): dropped.
            None => Step::Emit(String::new(), i + 1),
            Some(&c) if c.is_ascii_punctuation() => {
                Step::Emit(escape_html(&char::from(c).to_string()), i + 2)
            }
            // `C:\Users` and friends stay as they are.
            Some(_) => Step::Plain(1),
        }
    }

    fn step_code(&self, i: usize) -> Step {
        let n = self.run_len(i, b'`');
        let after_open = i + n;
        let end = self.skip_end(i);
        if end > after_open && end >= n {
            let close = end - n;
            if let Some(mut inner) = self.s.get(after_open..close) {
                if n >= 2
                    && inner.starts_with(' ')
                    && inner.ends_with(' ')
                    && inner.len() >= 2
                    && inner.bytes().any(|x| x != b' ')
                {
                    inner = inner.get(1..inner.len() - 1).unwrap_or(inner);
                }
                if !inner.is_empty() {
                    return Step::Emit(format!("<code>{}</code>", escape_html(inner)), end);
                }
            }
        }
        Step::Plain(n.max(1))
    }

    fn step_angle(&self, i: usize) -> Step {
        let Some(rest) = self.s.get(i + 1..) else {
            return Step::Plain(1);
        };
        let scheme = http_scheme_len(rest);
        if scheme > 0 {
            for (off, ch) in rest.char_indices() {
                if ch == '>' {
                    if off > scheme
                        && let Some(url) = rest.get(..off)
                    {
                        return Step::Emit(escape_html(url), i + 1 + off + 1);
                    }
                    break;
                }
                if ch.is_whitespace() || ch == '<' {
                    break;
                }
            }
            return Step::Plain(1);
        }
        if let Some(len) = email_autolink_len(rest)
            && let Some(addr) = rest.get(..len)
        {
            return Step::Emit(escape_html(addr), i + 1 + len + 1);
        }
        Step::Plain(1)
    }

    fn step_bare_url(&self, i: usize) -> Step {
        if self.prev_char(i).is_some_and(char::is_alphanumeric) {
            return Step::Plain(1);
        }
        let Some(rest) = self.s.get(i..) else {
            return Step::Plain(1);
        };
        let scheme = http_scheme_len(rest);
        let min_len = if scheme > 0 {
            scheme
        } else if rest
            .as_bytes()
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"www."))
            && rest
                .get(4..)
                .and_then(|r| r.chars().next())
                .is_some_and(char::is_alphanumeric)
        {
            4
        } else {
            return Step::Plain(1);
        };
        let token_end = rest
            .char_indices()
            .find(|&(_, c)| c.is_whitespace() || c == '<')
            .map_or(rest.len(), |(o, _)| o);
        let Some(token) = rest.get(..token_end) else {
            return Step::Plain(1);
        };
        let ub = token.as_bytes();
        let open = ub.iter().filter(|&&c| c == b'(').count();
        let mut close = ub.iter().filter(|&&c| c == b')').count();
        let mut e = ub.len();
        while e > min_len {
            match ub.get(e - 1) {
                Some(b'.' | b',' | b':' | b';' | b'!' | b'?' | b'\'' | b'"') => e -= 1,
                Some(b')') if close > open => {
                    close -= 1;
                    e -= 1;
                }
                _ => break,
            }
        }
        if e <= min_len {
            return Step::Plain(1);
        }
        match token.get(..e) {
            Some(url) => Step::Emit(escape_html(url), i + e),
            None => Step::Plain(1),
        }
    }

    // ----- images / footnotes / links ------------------------------------------------------

    fn step_image(&mut self, i: usize, ctx: &InlineCtx) -> Step {
        if self.b.get(i + 1) != Some(&b'[') {
            return Step::Plain(1);
        }
        let Some(cb) = self.bm(i + 1) else {
            return Step::Plain(1);
        };
        let s = self.s;
        let Some(alt_raw) = s.get(i + 2..cb) else {
            return Step::Plain(1);
        };
        let mut found: Option<(String, usize)> = None;
        if self.b.get(cb + 1) == Some(&b'(') {
            found = self.parse_inline_tail(cb + 2);
        }
        if found.is_none() && !ctx.refs.is_empty() {
            if self.b.get(cb + 1) == Some(&b'[')
                && let Some(m) = self.bm(cb + 1)
                && let Some(id) = s.get(cb + 2..m)
            {
                let label = if id.trim().is_empty() { alt_raw } else { id };
                if let Some(url) = lookup_ref(ctx, label) {
                    found = Some((url, m + 1));
                }
            }
            if found.is_none()
                && let Some(url) = lookup_ref(ctx, alt_raw)
            {
                found = Some((url, cb + 1));
            }
        }
        let Some((url, end)) = found else {
            return Step::Plain(1);
        };
        let mut alt = unescape_punct(alt_raw);
        if alt.trim().is_empty() {
            alt = "image".to_string();
        }
        let alt_html = escape_html(&alt);
        let html = if !self.in_link && is_safe_http_url(&url) {
            format!("🖼 <a href=\"{}\">{}</a>", escape_html_attr(&url), alt_html)
        } else {
            format!("🖼 {alt_html}")
        };
        Step::Emit(html, end)
    }

    fn step_caret(&mut self, i: usize, ctx: &mut InlineCtx) -> Step {
        if self.b.get(i + 1) == Some(&b'[') {
            // Inline footnote `^[text]`; a failed attempt leaves a literal `^` (never a sup).
            if let Some(cb) = self.bm(i + 1)
                && let Some(body) = self.s.get(i + 2..cb)
                && !body.trim().is_empty()
            {
                let n = ctx.push_inline_footnote(body);
                return Step::Emit(superscript_number(n), cb + 1);
            }
            return Step::Plain(1);
        }
        self.sub_sup(i, b'^', ctx)
    }

    fn step_bracket(&mut self, i: usize, ctx: &mut InlineCtx) -> Step {
        let Some(cb) = self.bm(i) else {
            return Step::Plain(1);
        };
        let s = self.s;
        // Footnote reference `[^label]`.
        if self.b.get(i + 1) == Some(&b'^')
            && let Some(label) = s.get(i + 2..cb)
            && !label.is_empty()
            && label.len() <= MAX_LABEL_LEN
            && !label.chars().any(char::is_whitespace)
        {
            return match ctx.footnote_number(label) {
                Some(n) => Step::Emit(superscript_number(n), cb + 1),
                None => Step::Emit(escape_html(s.get(i..=cb).unwrap_or("[")), cb + 1),
            };
        }
        if self.in_link {
            return Step::Plain(1);
        }
        let Some(text) = s.get(i + 1..cb) else {
            return Step::Plain(1);
        };
        // `[text](url "title")`
        if self.b.get(cb + 1) == Some(&b'(')
            && let Some((url, end)) = self.parse_inline_tail(cb + 2)
        {
            return self.finish_link(ctx, text, &url, i, end);
        }
        if !ctx.refs.is_empty() {
            // `[text][id]` and `[text][]`
            if self.b.get(cb + 1) == Some(&b'[')
                && let Some(m) = self.bm(cb + 1)
                && let Some(id) = s.get(cb + 2..m)
            {
                let label = if id.trim().is_empty() { text } else { id };
                if let Some(url) = lookup_ref(ctx, label) {
                    return self.finish_link(ctx, text, &url, i, m + 1);
                }
            }
            // Shortcut `[text]`, only for defined labels (so `[REDACTED]` stays literal).
            if let Some(url) = lookup_ref(ctx, text) {
                return self.finish_link(ctx, text, &url, i, cb + 1);
            }
        }
        Step::Plain(1)
    }

    fn finish_link(
        &self,
        ctx: &mut InlineCtx,
        text: &str,
        url: &str,
        i: usize,
        end: usize,
    ) -> Step {
        let literal = || Step::Emit(escape_html(self.s.get(i..end).unwrap_or("")), end);
        if text.is_empty() || !is_safe_http_url(url) {
            return literal();
        }
        let inner = render_inner(text, ctx, self.depth + 1, true);
        if inner.trim().is_empty() {
            return literal();
        }
        Step::Emit(
            format!("<a href=\"{}\">{}</a>", escape_html_attr(url), inner),
            end,
        )
    }

    /// Parses the part of an inline link / image after `](`: destination, optional title and the
    /// closing `)`. Returns the (unescaped) destination and the index after `)`.
    fn parse_inline_tail(&mut self, from: usize) -> Option<(String, usize)> {
        let s = self.s;
        let mut j = self.skip_spaces(from)?;
        let url;
        if self.b.get(j) == Some(&b'<') {
            let mut k = j + 1;
            loop {
                self.spend()?;
                let c = *self.b.get(k)?;
                if c == b'>' {
                    break;
                }
                if c == b'<' || c == b'\n' {
                    return None;
                }
                if c == b'\\' && self.b.get(k + 1).is_some_and(u8::is_ascii_punctuation) {
                    k += 2;
                } else {
                    k += 1;
                }
            }
            url = unescape_punct(s.get(j + 1..k)?);
            j = k + 1;
        } else {
            let start = j;
            let mut depth = 0usize;
            loop {
                self.spend()?;
                let c = *self.b.get(j)?;
                if c == b'\\' && self.b.get(j + 1).is_some_and(u8::is_ascii_punctuation) {
                    j += 2;
                    continue;
                }
                if c.is_ascii_whitespace() || c.is_ascii_control() {
                    break;
                }
                if c == b'(' {
                    depth += 1;
                } else if c == b')' {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                j += 1;
            }
            url = unescape_punct(s.get(start..j)?);
        }
        j = self.skip_spaces(j)?;
        match *self.b.get(j)? {
            b')' => Some((url, j + 1)),
            q @ (b'"' | b'\'' | b'(') => {
                let closer = if q == b'(' { b')' } else { q };
                let mut k = j + 1;
                loop {
                    self.spend()?;
                    let c = *self.b.get(k)?;
                    if c == b'\\' && self.b.get(k + 1).is_some_and(u8::is_ascii_punctuation) {
                        k += 2;
                    } else if c == closer {
                        break;
                    } else if c == b'(' && q == b'(' {
                        return None;
                    } else {
                        k += 1;
                    }
                }
                let k = self.skip_spaces(k + 1)?;
                if *self.b.get(k)? == b')' {
                    Some((url, k + 1))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    // ----- emphasis-like delimiters --------------------------------------------------------

    fn find_closer(&mut self, kind: usize, start: usize) -> Option<usize> {
        if start >= self.fail[kind] {
            return None;
        }
        let found = self.scan_closer(kind, start);
        if found.is_none() {
            self.fail[kind] = start;
        }
        found
    }

    fn scan_closer(&self, kind: usize, start: usize) -> Option<usize> {
        let n = self.b.len();
        let mut j = start;
        while j < n {
            let sk = self.skip_end(j);
            if sk > j {
                j = sk;
                continue;
            }
            let Some(&c) = self.b.get(j) else { break };
            match kind {
                K_STRIKE => {
                    if j > start && c == b'~' && self.at(j, b"~~") && self.prev_nonws(j) {
                        return Some(j);
                    }
                }
                K_STAR3 => {
                    if j > start && c == b'*' && self.at(j, b"***") && self.prev_nonws(j) {
                        return Some(j);
                    }
                }
                K_STAR2 => {
                    if c == b'*' && self.at(j, b"**") {
                        let run = self.run_len(j, b'*');
                        // `***` closes the inner `**` at its last two stars (`**a *b***`).
                        let end = if run >= 3 { j + run - 2 } else { j };
                        if j > start && self.prev_nonws(end) {
                            return Some(end);
                        }
                    }
                }
                K_UND2 => {
                    if j > start
                        && c == b'_'
                        && self.at(j, b"__")
                        && self.prev_nonws(j)
                        && !self.next_char(j + 2).is_some_and(char::is_alphanumeric)
                    {
                        return Some(j);
                    }
                }
                K_STAR1 => {
                    if c == b'*' {
                        if self.at(j, b"**") {
                            let run = self.run_len(j, b'*');
                            if run >= 3 && j > start && self.prev_nonws(j) {
                                return Some(j + run - 1);
                            }
                            j += run;
                            continue;
                        }
                        if j > start
                            && self
                                .prev_char(j)
                                .is_some_and(|p| !p.is_whitespace() && p != '*')
                            && self.next_char(j + 1) != Some('*')
                        {
                            return Some(j);
                        }
                    }
                }
                K_UND1 => {
                    if c == b'_' {
                        if self.at(j, b"__") {
                            j += 2;
                            continue;
                        }
                        if j > start
                            && self
                                .prev_char(j)
                                .is_some_and(|p| !p.is_whitespace() && p != '_')
                            && !self
                                .next_char(j + 1)
                                .is_some_and(|a| a.is_alphanumeric() || a == '_')
                        {
                            return Some(j);
                        }
                    }
                }
                _ => {
                    let pc = match kind {
                        K_INS => b'+',
                        K_MARK => b'=',
                        _ => b'|',
                    };
                    if j > start
                        && c == pc
                        && self.at(j, &[pc, pc])
                        && self.prev_nonws(j)
                        && !self.next_char(j + 2).is_some_and(char::is_alphanumeric)
                    {
                        return Some(j);
                    }
                }
            }
            j += 1;
        }
        None
    }

    fn step_star(&mut self, i: usize, ctx: &mut InlineCtx) -> Step {
        if self.at(i, b"***")
            && self.nonws_after(i + 3)
            && let Some(close) = self.find_closer(K_STAR3, i + 3)
            && let Some(html) = self.wrap(ctx, "<b><i>", "</i></b>", i + 3, close)
        {
            return Step::Emit(html, close + 3);
        }
        if self.at(i, b"**") {
            if self.nonws_after(i + 2)
                && let Some(close) = self.find_closer(K_STAR2, i + 2)
                && let Some(html) = self.wrap(ctx, "<b>", "</b>", i + 2, close)
            {
                return Step::Emit(html, close + 2);
            }
            return Step::Plain(2);
        }
        if self
            .next_char(i + 1)
            .is_some_and(|c| c != '*' && !c.is_whitespace())
            && let Some(close) = self.find_closer(K_STAR1, i + 1)
            && let Some(html) = self.wrap(ctx, "<i>", "</i>", i + 1, close)
        {
            return Step::Emit(html, close + 1);
        }
        Step::Plain(1)
    }

    fn step_underscore(&mut self, i: usize, ctx: &mut InlineCtx) -> Step {
        let prev = self.prev_char(i);
        if self.at(i, b"__") {
            // No intra-word emphasis: `a__b__c` stays untouched.
            if !prev.is_some_and(char::is_alphanumeric)
                && self.nonws_after(i + 2)
                && let Some(close) = self.find_closer(K_UND2, i + 2)
                && let Some(html) = self.wrap(ctx, "<b>", "</b>", i + 2, close)
            {
                return Step::Emit(html, close + 2);
            }
            return Step::Plain(2);
        }
        let prev_ok = !prev.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let next_ok = self
            .next_char(i + 1)
            .is_some_and(|c| !c.is_whitespace() && c != '_');
        if prev_ok
            && next_ok
            && let Some(close) = self.find_closer(K_UND1, i + 1)
            && let Some(html) = self.wrap(ctx, "<i>", "</i>", i + 1, close)
        {
            return Step::Emit(html, close + 1);
        }
        Step::Plain(1)
    }

    fn step_tilde(&mut self, i: usize, ctx: &mut InlineCtx) -> Step {
        if self.at(i, b"~~") {
            if self.nonws_after(i + 2)
                && let Some(close) = self.find_closer(K_STRIKE, i + 2)
                && let Some(html) = self.wrap(ctx, "<s>", "</s>", i + 2, close)
            {
                return Step::Emit(html, close + 2);
            }
            return Step::Plain(2);
        }
        self.sub_sup(i, b'~', ctx)
    }

    /// `++ins++` -> `<u>`, `==mark==` -> `<b>` (Telegram has no highlight), `||spoiler||`.
    fn step_pair(&mut self, i: usize, c: u8, ctx: &mut InlineCtx) -> Step {
        if !self.at(i, &[c, c]) {
            return Step::Plain(1);
        }
        let (kind, open, close_tag) = match c {
            b'+' => (K_INS, "<u>", "</u>"),
            b'=' => (K_MARK, "<b>", "</b>"),
            _ => (K_SPOILER, "<tg-spoiler>", "</tg-spoiler>"),
        };
        let ch = char::from(c);
        // Not after an alphanumeric or the same char (`C++`, `x==y`), not before whitespace.
        let opener_ok = !self
            .prev_char(i)
            .is_some_and(|p| p.is_alphanumeric() || p == ch)
            && self.nonws_after(i + 2);
        if opener_ok
            && let Some(close) = self.find_closer(kind, i + 2)
            && let Some(html) = self.wrap(ctx, open, close_tag, i + 2, close)
        {
            return Step::Emit(html, close + 2);
        }
        Step::Plain(2)
    }

    /// `~x~` (subscript) and `^x^` (superscript): the content ends at the next marker and must
    /// be non-empty without whitespace. Fully mappable content becomes Unicode sub/superscript
    /// characters, anything else is rendered as plain text without the markers.
    fn sub_sup(&mut self, i: usize, marker: u8, ctx: &mut InlineCtx) -> Step {
        let mut j = i + 1;
        let close = loop {
            let Some(&c) = self.b.get(j) else {
                return Step::Plain(1);
            };
            let sk = self.skip_end(j);
            if sk > j {
                if c == b'`' {
                    return Step::Plain(1);
                }
                j = sk;
                continue;
            }
            if c == marker {
                break j;
            }
            if c.is_ascii_whitespace()
                || (c >= 0x80 && self.next_char(j).is_some_and(char::is_whitespace))
            {
                return Step::Plain(1);
            }
            j += 1;
        };
        if close <= i + 1 {
            return Step::Plain(1);
        }
        let Some(content) = self.s.get(i + 1..close) else {
            return Step::Plain(1);
        };
        let mapped: Option<String> = content
            .chars()
            .map(|c| {
                if marker == b'~' {
                    scripts::sub(c)
                } else {
                    scripts::sup(c)
                }
            })
            .collect();
        let html = match mapped {
            Some(m) => m,
            None => render_inner(content, ctx, self.depth + 1, self.in_link),
        };
        Step::Emit(html, close + 1)
    }
}

/// Flushes the pending plain run `s[a..b]` through the typography pass.
fn flush(out: &mut String, s: &str, a: usize, b: usize) {
    if a >= b {
        return;
    }
    let Some(text) = s.get(a..b) else {
        let raw = s.as_bytes().get(a..b).unwrap_or(&[]);
        out.push_str(&escape_html(&String::from_utf8_lossy(raw)));
        return;
    };
    let prev = s.get(..a).and_then(|p| p.chars().next_back());
    let next = s.get(b..).and_then(|r| r.chars().next());
    typography::push_plain(out, text, prev, next);
}

/// Skip table: backslash escapes (`\` + ASCII punctuation, 2 bytes) and code spans.
///
/// Code spans are found with one table of backtick runs per run length (closing run = the next
/// run of exactly the same length), so the whole pass is O(n log n). An unclosed backtick run
/// skips just the run itself (it stays literal text).
fn build_skip(b: &[u8]) -> Vec<usize> {
    let n = b.len();
    let mut skip = vec![0usize; n];
    if !b.iter().any(|&c| c == b'\\' || c == b'`') {
        return skip;
    }
    let mut runs: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut j = 0usize;
    while j < n {
        if b.get(j) == Some(&b'`') {
            let mut e = j;
            while b.get(e) == Some(&b'`') {
                e += 1;
            }
            runs.entry(e - j).or_default().push(j);
            j = e;
        } else {
            j += 1;
        }
    }
    let mut i = 0usize;
    while i < n {
        match b.get(i) {
            Some(b'\\') if b.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                if let Some(slot) = skip.get_mut(i) {
                    *slot = i + 2;
                }
                i += 2;
            }
            Some(b'`') => {
                let mut e = i;
                while b.get(e) == Some(&b'`') {
                    e += 1;
                }
                let m = e - i;
                let close = runs.get(&m).and_then(|v| {
                    let p = v.partition_point(|&st| st < e);
                    v.get(p).copied()
                });
                let end = match close {
                    Some(c) => c + m,
                    None => e,
                };
                if let Some(slot) = skip.get_mut(i) {
                    *slot = end;
                }
                i = end;
            }
            _ => i += 1,
        }
    }
    skip
}

/// Matching `]` for every `[` (skipping escapes and code spans); unmatched brackets get none.
fn build_bracket_match(b: &[u8], skip: &[usize]) -> Vec<usize> {
    let n = b.len();
    let mut matches = vec![usize::MAX; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut j = 0usize;
    while j < n {
        let sk = skip.get(j).copied().unwrap_or(0);
        if sk > j {
            j = sk;
            continue;
        }
        match b.get(j) {
            Some(b'[') => stack.push(j),
            Some(b']') => {
                if let Some(open) = stack.pop()
                    && let Some(slot) = matches.get_mut(open)
                {
                    *slot = j;
                }
            }
            _ => {}
        }
        j += 1;
    }
    matches
}

fn lookup_ref(ctx: &InlineCtx, label: &str) -> Option<String> {
    if label.len() > MAX_LABEL_LEN {
        return None;
    }
    ctx.refs.get(&normalize_label(label)).cloned()
}

/// Removes backslash escapes (`\` + ASCII punctuation -> the punctuation character).
fn unescape_punct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\'
            && it.peek().is_some_and(|n| n.is_ascii_punctuation())
            && let Some(n) = it.next()
        {
            out.push(n);
            continue;
        }
        out.push(c);
    }
    out
}

/// Length of a leading `http://` / `https://` (case-insensitive), else 0.
fn http_scheme_len(s: &str) -> usize {
    let b = s.as_bytes();
    if b.get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
    {
        8
    } else if b
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
    {
        7
    } else {
        0
    }
}

/// For `user@host.tld>...` returns the index of the closing `>` when it is an email autolink.
fn email_autolink_len(rest: &str) -> Option<usize> {
    let b = rest.as_bytes();
    let mut j = 0usize;
    while let Some(&c) = b.get(j) {
        if c.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(&c) {
            j += 1;
        } else {
            break;
        }
    }
    if j == 0 || b.get(j) != Some(&b'@') {
        return None;
    }
    j += 1;
    let dom_start = j;
    let mut dots = 0usize;
    while let Some(&c) = b.get(j) {
        if c.is_ascii_alphanumeric() || c == b'-' {
            j += 1;
        } else if c == b'.' {
            dots += 1;
            j += 1;
        } else {
            break;
        }
    }
    if b.get(j) != Some(&b'>') || dots == 0 || j == dom_start {
        return None;
    }
    let first = b.get(dom_start)?;
    let last = b.get(j - 1)?;
    if first.is_ascii_alphanumeric() && last.is_ascii_alphanumeric() {
        Some(j)
    } else {
        None
    }
}

pub(super) fn is_safe_http_url(url: &str) -> bool {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let scheme_len = http_scheme_len(url);
    scheme_len > 0 && url.get(scheme_len..).is_some_and(|r| !r.is_empty())
}
