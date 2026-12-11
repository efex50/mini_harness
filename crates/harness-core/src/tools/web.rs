//! Read-only web research: `web_search` and `web_fetch`, plus the SSRF rules and the egress
//! proxy shared with the isolated browser.
//!
//! Everything that comes back from the network is untrusted: it is redacted, `</data` is
//! escaped and the result is wrapped in a `<data>` block.

pub mod egress_proxy;
pub mod fetch;
pub mod html;
pub mod search;
pub mod ssrf;

pub use fetch::web_fetch;
pub use search::web_search;

use std::time::Duration;

use crate::error::escape_data_close;
use crate::fleet::redact::redact_secrets;
use crate::httpc::Url;

/// Largest response body that is read.
pub const WEB_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Room for status line and headers on top of [`WEB_MAX_BODY_BYTES`].
pub(crate) const WEB_MAX_RAW_BYTES: usize = WEB_MAX_BODY_BYTES + 64 * 1024;
/// Wall clock budget of one tool call, redirects included.
pub const WEB_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
pub const WEB_MAX_REDIRECTS: u8 = 3;
pub const WEB_MAX_CHARS_DEFAULT: usize = 20_000;
pub const WEB_MAX_CHARS_CAP: usize = 100_000;
pub const WEB_MAX_RESULTS_CAP: u8 = 10;

/// Redacted and escaped for use inside a double quoted attribute.
pub(crate) fn data_attr(value: &str) -> String {
    redact_secrets(value)
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Redacts, truncates to `max_chars` and escapes `</data`. The flag reports truncation.
pub(crate) fn untrusted_body(text: &str, max_chars: usize) -> (String, bool) {
    let redacted = redact_secrets(text);
    let (cut, truncated) = match redacted.char_indices().nth(max_chars) {
        Some((index, _)) => (&redacted[..index], true),
        None => (redacted.as_str(), false),
    };
    (escape_data_close(cut), truncated)
}

pub(crate) fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Decodes `%XX`; invalid sequences are kept as written.
pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex = |b: u8| char::from(b).to_digit(16);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            // Two hex digits always fit in a byte.
            out.push((hi * 16 + lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn origin(url: &Url) -> String {
    let scheme = if url.https { "https" } else { "http" };
    let host = if url.host.contains(':') {
        format!("[{}]", url.host)
    } else {
        url.host.clone()
    };
    if url.port == if url.https { 443 } else { 80 } {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{}", url.port)
    }
}

/// Textual resolution of a link or `Location` against `base`. The result is not validated.
pub(crate) fn join_url(base: &Url, location: &str) -> String {
    let location = location.trim();
    let first_segment = location.split(['/', '?', '#']).next().unwrap_or("");
    if first_segment.contains(':') {
        return location.to_string();
    }
    if location.starts_with("//") {
        let scheme = if base.https { "https:" } else { "http:" };
        return format!("{scheme}{location}");
    }
    let origin = origin(base);
    if location.starts_with('/') {
        return format!("{origin}{location}");
    }
    let path = base.target.split('?').next().unwrap_or("/");
    if location.is_empty() || location.starts_with('#') {
        return format!("{origin}{}", base.target);
    }
    if location.starts_with('?') {
        return format!("{origin}{path}{location}");
    }
    let dir = path.rfind('/').map_or("/", |i| &path[..=i]);
    format!("{origin}{dir}{location}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_text_is_redacted_truncated_and_escaped() {
        let (body, truncated) = untrusted_body("a </DaTa> mht_0123456789abcdef", 1000);
        assert!(!truncated);
        assert!(body.contains("<\\/DaTa>"), "{body}");
        assert!(!body.contains("0123456789abcdef"), "{body}");
        assert_eq!(untrusted_body("ğğğ", 2), ("ğğ".to_string(), true));
        assert_eq!(data_attr("a\"<b>&\n"), "a&quot;&lt;b&gt;&amp;");
    }

    #[test]
    fn percent_coding_and_link_joining() {
        assert_eq!(percent_encode("a b&ğ"), "a%20b%26%C4%9F");
        assert_eq!(percent_decode("a%20b%26%C4%9F%zz%"), "a b&ğ%zz%");
        let base = Url::parse("https://example.com/a/b?c=1").expect("url");
        for (location, expected) in [
            ("/x", "https://example.com/x"),
            ("x", "https://example.com/a/x"),
            ("?d=2", "https://example.com/a/b?d=2"),
            ("//169.254.169.254/", "https://169.254.169.254/"),
            ("http://other/y", "http://other/y"),
            ("javascript:alert(1)", "javascript:alert(1)"),
        ] {
            assert_eq!(join_url(&base, location), expected, "{location}");
        }
    }
}
