//! Small dependency free HTML to text extractor. It never executes anything and is not a
//! sanitizer: the output stays untrusted.

use std::collections::HashMap;

use super::join_url;
use crate::httpc::Url;

const OUTPUT_SOFT_MAX: usize = 1024 * 1024;
const LINKS_UNTIL: usize = 400_000;
const MAX_ATTRS: usize = 64;
const MAX_HREF: usize = 2048;
/// A page whose visible text is shorter than this may be judged by weak challenge markers.
const SHORT_PAGE: usize = 2000;

const SKIPPED: &[&str] = &[
    "script", "style", "noscript", "template", "iframe", "svg", "select", "button", "textarea",
];
const RAW_TEXT: &[&str] = &["script", "style", "textarea", "title", "xmp"];
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extracted {
    pub title: String,
    pub text: String,
}

#[derive(Debug)]
pub(super) struct Tag {
    pub name: String,
    pub self_closing: bool,
    attrs: Vec<(String, String)>,
}

impl Tag {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.attr("class")
            .is_some_and(|v| v.split_ascii_whitespace().any(|c| c == class))
    }

    fn is_hidden(&self) -> bool {
        self.attr("hidden").is_some()
            || self
                .attr("aria-hidden")
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
            || self.attr("style").is_some_and(|v| {
                let compact: String = v.chars().filter(|c| !c.is_whitespace()).collect();
                compact.to_ascii_lowercase().contains("display:none")
            })
    }
}

#[derive(Debug)]
pub(super) enum Token<'a> {
    /// Entities are not decoded.
    Text(&'a str),
    Open(Tag),
    Close(String),
}

pub(super) struct Tokenizer<'a> {
    src: &'a str,
    /// ASCII lowercased copy of `src`; byte offsets match.
    lower: String,
    pos: usize,
    raw_until: Option<String>,
}

impl<'a> Tokenizer<'a> {
    pub fn new(src: &'a str) -> Self {
        Self {
            src,
            lower: src.to_ascii_lowercase(),
            pos: 0,
            raw_until: None,
        }
    }

    fn skip_past(&mut self, needle: &str) {
        self.pos = self.lower[self.pos..]
            .find(needle)
            .map_or(self.src.len(), |i| self.pos + i + needle.len());
    }

    fn byte(&self, at: usize) -> Option<u8> {
        self.src.as_bytes().get(at).copied()
    }

    fn scan_while(&mut self, keep: impl Fn(u8) -> bool) -> (usize, usize) {
        let start = self.pos;
        while self.byte(self.pos).is_some_and(&keep) {
            self.pos += 1;
        }
        (start, self.pos)
    }

    /// `self.pos` is on the first letter of the name. Every delimiter is ASCII, so all slice
    /// bounds are char boundaries.
    fn tag(&mut self) -> Tag {
        let delimiter = |b: u8| b.is_ascii_whitespace() || matches!(b, b'/' | b'>');
        let (start, end) = self.scan_while(|b| !delimiter(b));
        let mut tag = Tag {
            name: self.lower[start..end].to_string(),
            self_closing: false,
            attrs: Vec::new(),
        };
        loop {
            self.scan_while(|b| b.is_ascii_whitespace());
            match self.byte(self.pos) {
                None => break,
                Some(b'>') => {
                    self.pos += 1;
                    break;
                }
                Some(b'/') => {
                    self.pos += 1;
                    tag.self_closing = self.byte(self.pos) == Some(b'>');
                    continue;
                }
                Some(_) => {}
            }
            let name_start = self.pos;
            // A leading `=` belongs to the name, which also guarantees progress.
            self.pos += 1;
            // The scan stops only on an ASCII delimiter or the end: always a char boundary.
            self.scan_while(|b| !delimiter(b) && b != b'=');
            let name = self.lower[name_start..self.pos].to_string();
            self.scan_while(|b| b.is_ascii_whitespace());
            let mut value = String::new();
            if self.byte(self.pos) == Some(b'=') {
                self.pos += 1;
                self.scan_while(|b| b.is_ascii_whitespace());
                match self.byte(self.pos) {
                    Some(quote @ (b'"' | b'\'')) => {
                        self.pos += 1;
                        let (s, e) = self.scan_while(|b| b != quote);
                        value = decode_entities(&self.src[s..e]);
                        self.pos = (self.pos + 1).min(self.src.len());
                    }
                    _ => {
                        let (s, e) = self.scan_while(|b| !b.is_ascii_whitespace() && b != b'>');
                        value = decode_entities(&self.src[s..e]);
                    }
                }
            }
            if tag.attrs.len() < MAX_ATTRS {
                tag.attrs.push((name, value));
            }
        }
        tag
    }
}

impl<'a> Iterator for Tokenizer<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        loop {
            if self.pos >= self.src.len() {
                return None;
            }
            let src = self.src;
            if let Some(name) = self.raw_until.take() {
                let start = self.pos;
                self.pos = self.lower[start..]
                    .find(&format!("</{name}"))
                    .map_or(src.len(), |i| start + i);
                if self.pos > start {
                    return Some(Token::Text(&src[start..self.pos]));
                }
                continue;
            }
            let rest = &self.lower[self.pos..];
            if rest.starts_with("<!--") {
                self.pos += 4;
                self.skip_past("-->");
                continue;
            }
            if rest.starts_with("<!") || rest.starts_with("<?") {
                self.skip_past(">");
                continue;
            }
            let bytes = rest.as_bytes();
            if bytes.starts_with(b"</") && bytes.get(2).is_some_and(u8::is_ascii_alphabetic) {
                self.pos += 2;
                let (start, end) =
                    self.scan_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'/' | b'>'));
                let name = self.lower[start..end].to_string();
                self.skip_past(">");
                return Some(Token::Close(name));
            }
            if bytes.first() == Some(&b'<') && bytes.get(1).is_some_and(u8::is_ascii_alphabetic) {
                self.pos += 1;
                let tag = self.tag();
                if !tag.self_closing && RAW_TEXT.contains(&tag.name.as_str()) {
                    self.raw_until = Some(tag.name.clone());
                }
                return Some(Token::Open(tag));
            }
            // Text up to the next `<`; a leading `<` that opens no tag is literal.
            let start = self.pos;
            let first = rest.chars().next().map_or(1, char::len_utf8);
            self.pos = self.lower[start + first..]
                .find('<')
                .map_or(src.len(), |i| start + first + i);
            return Some(Token::Text(&src[start..self.pos]));
        }
    }
}

fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "laquo" => '«',
        "raquo" => '»',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "middot" => '·',
        "bull" => '•',
        "times" => '×',
        "euro" => '€',
        "deg" => '°',
        "ccedil" => 'ç',
        "Ccedil" => 'Ç',
        "ouml" => 'ö',
        "Ouml" => 'Ö',
        "uuml" => 'ü',
        "Uuml" => 'Ü',
        _ => return None,
    })
}

/// Control and invisible formatting characters are dropped.
fn is_hidden_char(c: char) -> bool {
    (c.is_control() && !c.is_whitespace())
        || matches!(
            c,
            '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{feff}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

pub(super) fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let semi = rest.bytes().take(32).position(|b| b == b';');
        let decoded = semi.and_then(|end| {
            let name = &rest[1..end];
            let c = match name.strip_prefix('#') {
                Some(number) => {
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16),
                        None => number.parse(),
                    };
                    code.ok().and_then(char::from_u32)
                }
                None => named_entity(name),
            };
            c.map(|c| (c, end + 1))
        });
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out.retain(|c| !is_hidden_char(c));
    out
}

/// Collapses whitespace outside `<pre>`.
#[derive(Default)]
struct Writer {
    out: String,
    newlines: usize,
    space: bool,
    pre: usize,
}

impl Writer {
    fn block(&mut self, newlines: usize) {
        self.newlines = self.newlines.max(newlines);
    }

    fn flush(&mut self) {
        if !self.out.is_empty() {
            if self.newlines > 0 {
                self.out.push_str(&"\n".repeat(self.newlines.min(2)));
            } else if self.space {
                self.out.push(' ');
            }
        }
        self.newlines = 0;
        self.space = false;
    }

    fn text(&mut self, text: &str) {
        if self.pre > 0 {
            self.flush();
            self.out.push_str(text);
            return;
        }
        for c in text.chars() {
            if c.is_whitespace() {
                self.space = true;
            } else {
                if self.newlines > 0 || self.space {
                    self.flush();
                }
                self.out.push(c);
            }
        }
    }
}

fn link_target(base: Option<&Url>, href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') || href.len() > MAX_HREF {
        return None;
    }
    let joined = match base {
        Some(base) => join_url(base, href),
        None => href.to_string(),
    };
    let web = joined.starts_with("https://") || joined.starts_with("http://");
    web.then(|| {
        joined
            .replace(' ', "%20")
            .replace('(', "%28")
            .replace(')', "%29")
    })
}

fn heading_level(name: &str) -> Option<usize> {
    match name.as_bytes() {
        [b'h', level @ b'1'..=b'6'] => Some(usize::from(level - b'0')),
        _ => None,
    }
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "header"
            | "footer"
            | "nav"
            | "aside"
            | "ul"
            | "ol"
            | "table"
            | "blockquote"
            | "pre"
            | "form"
            | "dl"
            | "figure"
    )
}

/// Last byte offset of every closing tag, used to avoid swallowing the page when a hidden
/// element is never closed.
fn closing_tags(html: &str) -> HashMap<String, usize> {
    let lower = html.to_ascii_lowercase();
    lower
        .match_indices("</")
        .map(|(at, _)| {
            let name: String = lower[at + 2..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .take(32)
                .collect();
            (name, at)
        })
        .collect()
}

/// Extracts the title and readable text; headings, list items, links and `<pre>` keep a light
/// markdown shape. Links are made absolute against `base`.
pub fn html_to_text(html: &str, base: Option<&Url>) -> Extracted {
    let closers = closing_tags(html);
    let mut w = Writer::default();
    let mut title = String::new();
    let mut in_title = false;
    let mut skip: Option<(String, usize)> = None;
    let mut link: Option<(usize, String)> = None;
    let mut tokens = Tokenizer::new(html);
    while let Some(token) = tokens.next() {
        if w.out.len() > OUTPUT_SOFT_MAX {
            break;
        }
        if let Some((name, depth)) = &mut skip {
            match token {
                Token::Open(tag) if tag.name == *name && !tag.self_closing => *depth += 1,
                Token::Close(closed) if closed == *name => {
                    *depth -= 1;
                    if *depth == 0 {
                        skip = None;
                    }
                }
                _ => {}
            }
            continue;
        }
        match token {
            Token::Text(text) if in_title => title.push_str(&decode_entities(text)),
            Token::Text(text) => w.text(&decode_entities(text)),
            Token::Open(tag) => {
                let name = tag.name.as_str();
                let void = tag.self_closing || VOID.contains(&name);
                let hidden =
                    tag.is_hidden() && closers.get(name).is_some_and(|&last| last >= tokens.pos);
                if !void && (SKIPPED.contains(&name) || hidden) {
                    skip = Some((tag.name, 1));
                    continue;
                }
                if name == "title" {
                    in_title = title.is_empty();
                } else if let Some(level) = heading_level(name) {
                    w.block(2);
                    w.text(&"#".repeat(level));
                    w.space = true;
                } else if name == "li" {
                    w.block(1);
                    w.text("-");
                    w.space = true;
                } else if name == "br" || name == "tr" {
                    w.block(1);
                } else if name == "td" || name == "th" {
                    w.space = true;
                } else if name == "a" {
                    link = tag
                        .attr("href")
                        .and_then(|href| link_target(base, href))
                        .map(|url| (w.out.len(), url));
                } else if is_block(name) {
                    w.block(2);
                    if name == "pre" {
                        w.pre += 1;
                    }
                }
            }
            Token::Close(name) => {
                if name == "title" {
                    in_title = false;
                } else if name == "a" {
                    if let Some((mark, url)) = link.take()
                        && w.out.len() > mark
                        && w.out.len() < LINKS_UNTIL
                    {
                        let segment = w.out.split_off(mark);
                        let body = segment.trim_start();
                        w.out.push_str(&segment[..segment.len() - body.len()]);
                        w.out.push_str(&format!("[{body}]({url})"));
                    }
                } else if heading_level(&name).is_some() {
                    w.block(2);
                } else if is_block(&name) {
                    if name == "pre" {
                        w.pre = w.pre.saturating_sub(1);
                    }
                    w.block(2);
                }
            }
        }
    }
    Extracted {
        title: title.split_whitespace().collect::<Vec<_>>().join(" "),
        text: w.out,
    }
}

/// Strong markers count anywhere; generic CAPTCHA widgets only on an otherwise empty page, so
/// articles and contact forms are not mistaken for a challenge.
pub(crate) fn detect_challenge(title: &str, markup: &str, visible: &str) -> Option<&'static str> {
    let title = title.to_lowercase();
    let markup = markup.to_ascii_lowercase();
    if title.starts_with("just a moment")
        || title.contains("attention required! | cloudflare")
        || [
            "cf-browser-verification",
            "cf_chl_opt",
            "cf-challenge-running",
        ]
        .iter()
        .any(|m| markup.contains(m))
    {
        return Some("cloudflare");
    }
    if title.contains("verify you are human") || title.contains("are you a robot") {
        return Some("captcha");
    }
    if visible.len() >= SHORT_PAGE {
        return None;
    }
    let visible = visible.to_lowercase();
    let any = |needle: &str| markup.contains(needle) || visible.contains(needle);
    if any("challenges.cloudflare.com") || any("cf-turnstile") {
        Some("cloudflare")
    } else if any("h-captcha") || any("hcaptcha.com") {
        Some("hcaptcha")
    } else if any("g-recaptcha") || any("recaptcha/api") {
        Some("recaptcha")
    } else if any("verify you are human") || any("verify you are a human") || any("i'm not a robot")
    {
        Some("captcha")
    } else {
        None
    }
}

/// `Some(vendor)` when the page looks like a Cloudflare, reCAPTCHA or hCaptcha challenge.
pub fn detect_challenge_text(title: &str, body: &str) -> Option<&'static str> {
    detect_challenge(title, body, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_styles_and_hidden_content_are_dropped() {
        let html = r##"<!DOCTYPE html><html><head><title> My &amp; Page </title>
            <STYLE>body{color:red}</STYLE></head><body>
            <script type="x">var a = "</p>EVIL_JS";</SCRIPT>
            <noscript>NOSCRIPT</noscript><svg><svg></svg>SVGTEXT</svg>
            <!-- COMMENT --><div hidden>HIDDEN1</div>
            <div style="display: none"><div>HIDDEN2</div>HIDDEN3</div>
            <span aria-hidden="true">HIDDEN4</span>
            <h2>Head</h2><p>Hello   <a href="/docs?a=1">the docs</a> world</p>
            <ul><li>one</li><li>two</li></ul></body></html>"##;
        let base = Url::parse("https://example.com/x/y").expect("url");
        let page = html_to_text(html, Some(&base));
        assert_eq!(page.title, "My & Page");
        assert_eq!(
            page.text,
            "## Head\n\nHello [the docs](https://example.com/docs?a=1) world\n\n- one\n- two"
        );
    }

    #[test]
    fn entities_are_decoded_and_malformed_input_is_safe() {
        assert_eq!(
            decode_entities("&lt;a&gt; &#65;&#x42; &nbsp;&bogus; & &#0;&#x200b;ğ&"),
            "<a> AB  &bogus; & ğ&"
        );
        for broken in [
            "<",
            "</",
            "<a",
            "<a href=\"",
            "<a ğ=ş>",
            "<!--",
            "<script>",
            "<<<>>>",
            "<a =>x",
            "<p hidden>kept",
        ] {
            let _ = html_to_text(broken, None);
        }
        assert_eq!(html_to_text("<p hidden>kept", None).text, "kept");
        assert_eq!(html_to_text("1 < 2", None).text, "1 < 2");
        assert_eq!(html_to_text("<pre>a\n  b</pre>", None).text, "a\n  b");
        assert_eq!(
            html_to_text("<a href=\"javascript:x()\">j</a>", None).text,
            "j"
        );
    }

    #[test]
    fn challenges_are_detected_without_flagging_normal_pages() {
        assert_eq!(
            detect_challenge_text("Just a moment...", ""),
            Some("cloudflare")
        );
        assert_eq!(
            detect_challenge_text("x", "<div class=\"g-recaptcha\"></div>"),
            Some("recaptcha")
        );
        assert_eq!(
            detect_challenge_text("x", "<div class=\"h-captcha\"></div>"),
            Some("hcaptcha")
        );
        assert_eq!(
            detect_challenge_text("x", "Please verify you are human"),
            Some("captcha")
        );
        let article = format!("About g-recaptcha. {}", "word ".repeat(600));
        assert_eq!(detect_challenge_text("reCAPTCHA", &article), None);
        assert_eq!(detect_challenge_text("Docs", "Hello"), None);
    }
}
