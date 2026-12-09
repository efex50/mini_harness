//! Error taxonomy, boundary sanitizer and the pure recovery policy shared by every crate.
//!
//! Dependency-light on purpose: `worker` (without `acp`) and `worker-lite` use it too.

use std::fmt;

use serde::Serialize;

use crate::fleet::redact::redact_secrets;

/// Coarse class of a failure; drives [`decide_recovery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Timeouts, 5xx, connection reset, `ETXTBSY`.
    Transient,
    /// Agent process or JSON-RPC stream is gone or out of sync.
    SessionBroken,
    /// Prompt no longer fits the model context window.
    ContextOverflow,
    /// A tool call failed; goes back to the model as a tool result. Only set by typed
    /// callers, never by [`classify_error_text`].
    ToolError,
    /// Rate limit or plan quota.
    QuotaRateLimit { retry_after_secs: Option<u64> },
    /// Workspace guard, sandbox or policy denial. Never retried.
    SecurityRefusal,
    /// Cancelled or rejected by a human. Never retried.
    UserCancelled,
    /// Everything else, including unknown errors. Never retried.
    Permanent,
}

/// Text that went through [`sanitize_for_boundary`]; the only way to construct it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SanitizedText(String);

impl SanitizedText {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for SanitizedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Escapes every `</data` (ASCII case-insensitive) as `<\/data`, preserving the tag's case,
/// so untrusted text cannot close a surrounding `<data>` block.
pub fn escape_data_close(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (i, window) in bytes.windows(6).enumerate() {
        if window[..2] == *b"</" && window[2..].eq_ignore_ascii_case(b"data") {
            out.push_str(&text[copied..=i]);
            out.push('\\');
            copied = i + 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Prepares raw error text for leaving the process: redacts secrets, drops ANSI escapes and
/// control characters (keeping `\n` and `\t`), strips URL query strings, truncates to
/// `max_bytes` on a char boundary and escapes `</data`.
///
/// The limit applies before escaping, so each escaped tag adds one byte on top of it.
pub fn sanitize_for_boundary(raw: &str, max_bytes: usize) -> SanitizedText {
    let redacted = redact_secrets(raw);
    // Redact again: an escape sequence glued to a token hides its word boundary.
    let plain = redact_secrets(&strip_terminal_controls(&redacted));
    let mut text = strip_url_queries(&plain);
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    SanitizedText(escape_data_close(&text))
}

fn strip_terminal_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            let hidden_cf = matches!(
                c,
                '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
            );
            if matches!(c, '\n' | '\t') || (!c.is_control() && !hidden_cf) {
                out.push(c);
            }
            continue;
        }
        match chars.peek().copied() {
            // CSI: parameters/intermediates, then one final byte.
            Some('[') => {
                chars.next();
                while chars.next_if(|c| matches!(c, ' '..='?')).is_some() {}
                chars.next_if(|c| matches!(c, '@'..='~'));
            }
            // OSC/DCS/SOS/PM/APC: until BEL or ESC \; unterminated ones end at the newline.
            Some(']' | 'P' | 'X' | '^' | '_') => {
                chars.next();
                while let Some(c) = chars.next_if(|c| *c != '\n') {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        chars.next_if_eq(&'\\');
                        break;
                    }
                }
            }
            _ => {
                while chars.next_if(|c| matches!(c, ' '..='/')).is_some() {}
                chars.next_if(|c| matches!(c, '0'..='~'));
            }
        }
    }
    out
}

/// Removes `?...` / `#...` from every `scheme://` URL, keeping trailing punctuation.
fn strip_url_queries(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let start = pos + 3;
        let end = rest[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>'))
            .map_or(rest.len(), |i| start + i);
        let url = &rest[..end];
        match url[start..].find(['?', '#']) {
            Some(q) => {
                let (keep, query) = url.split_at(start + q);
                out.push_str(keep);
                let body = query.trim_end_matches([')', '.', ',', ';', ':', '!']);
                out.push_str(&query[body.len()..]);
            }
            None => out.push_str(url),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

const SECURITY_MARKERS: &[&str] = &[
    "security refusal",
    "permission denied",
    "denied by policy",
    "policy denied",
    "escapes workspace",
    "outside workspace",
    "outside the workspace",
    "workspace confinement",
    "accounts directory is forbidden",
    "hard-deny",
    "hard deny",
    "refusing to",
    "shell refused",
    "require bubblewrap",
    "requires bubblewrap",
    "bwrap is not available",
    "proof of possession",
    "operation not permitted",
    "access denied",
    "not allowed",
    "sandbox",
];

const CANCEL_MARKERS: &[&str] = &[
    "cancelled",
    "canceled",
    "user rejected",
    "rejected by user",
    "user denied",
    "denied by user",
    "interrupted by user",
    "ctrl-c",
];

// Deliberately narrow: unknown errors are already `Permanent`, so this list only needs
// markers that must win over the retryable classes below. Generic "invalid request" is
// absent because providers report context overflow that way.
const PERMANENT_MARKERS: &[&str] = &[
    "unauthorized",
    "forbidden",
    "authentication_error",
    "authentication failed",
    "authentication required",
    "invalid api key",
    "not logged in",
    "invalid argument",
    "invalid params",
    "-32601",
    "-32602",
    "method not found",
    "invalid configuration",
    "insufficient balance",
    "budget exceeded",
    "invariant",
];

const QUOTA_MARKERS: &[&str] = &[
    "rate limit",
    "rate_limit",
    "ratelimit",
    "too many requests",
    "quota",
    "usage limit",
    "resource_exhausted",
    "resource exhausted",
    "hit your limit",
];

const OVERFLOW_MARKERS: &[&str] = &[
    "prompt is too long",
    "prompt too long",
    "input is too long",
    "context window",
    "context_length_exceeded",
    "context length exceeded",
    "maximum context length",
    "context overflow",
];

const BROKEN_MARKERS: &[&str] = &[
    "broken pipe",
    "connection closed",
    "stream closed",
    "channel closed",
    "process exited",
    "exited unexpectedly",
    "session not found",
    "session/load",
    "desync",
];

const TRANSIENT_MARKERS: &[&str] = &[
    "timeout",
    "timed out",
    "etxtbsy",
    "text file busy",
    "connection reset",
    "connection refused",
    "econnreset",
    "network unreachable",
    "overloaded",
    "temporarily unavailable",
    "service unavailable",
    "bad gateway",
    "internal server error",
    "http 500",
    "status 500",
];

/// Text heuristic for errors that carry no type. When several classes match, the most
/// restrictive wins: `SecurityRefusal > UserCancelled > Permanent > QuotaRateLimit >
/// ContextOverflow > SessionBroken > Transient`. Unknown text is `Permanent` (fail-closed).
pub fn classify_error_text(msg: &str) -> ErrorClass {
    let lower = msg.to_ascii_lowercase();
    let any = |markers: &[&str]| markers.iter().any(|m| lower.contains(m));
    let any_word = |words: &[&str]| words.iter().any(|w| contains_word(&lower, w));

    if any(SECURITY_MARKERS) {
        ErrorClass::SecurityRefusal
    } else if any(CANCEL_MARKERS) {
        ErrorClass::UserCancelled
    } else if any(PERMANENT_MARKERS) || any_word(&["401", "403"]) {
        ErrorClass::Permanent
    } else if any(QUOTA_MARKERS) || any_word(&["429"]) {
        ErrorClass::QuotaRateLimit {
            retry_after_secs: parse_retry_after(&lower),
        }
    } else if any(OVERFLOW_MARKERS) {
        ErrorClass::ContextOverflow
    } else if any(BROKEN_MARKERS) || any_word(&["eof"]) {
        ErrorClass::SessionBroken
    } else if any(TRANSIENT_MARKERS) || any_word(&["502", "503", "504", "529"]) {
        ErrorClass::Transient
    } else {
        ErrorClass::Permanent
    }
}

/// `word` occurs without an ASCII alphanumeric neighbour on either side.
fn contains_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack.match_indices(word).any(|(i, _)| {
        let before = i.checked_sub(1).and_then(|p| bytes.get(p));
        let after = bytes.get(i + word.len());
        !before.is_some_and(u8::is_ascii_alphanumeric)
            && !after.is_some_and(u8::is_ascii_alphanumeric)
    })
}

/// Seconds from "retry after 12", "retry-after: 12", "try again in 5m" and the like.
fn parse_retry_after(lower: &str) -> Option<u64> {
    const MARKERS: &[&str] = &[
        "retry_after_secs",
        "retry-after",
        "retry_after",
        "retry after",
        "try again in",
    ];
    MARKERS.iter().find_map(|marker| {
        let pos = lower.find(marker)?;
        let rest = lower[pos + marker.len()..].trim_start_matches([' ', ':', '=', '"']);
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let value: u64 = rest[..digits].parse().ok()?;
        let mut tail = &rest[digits..];
        let mut round_up = 0;
        if let Some(fraction) = tail.strip_prefix('.') {
            let len = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if len > 0 {
                round_up = u64::from(fraction[..len].bytes().any(|b| b != b'0'));
                tail = &fraction[len..];
            }
        }
        let unit = tail.trim_start();
        if unit.starts_with("ms") {
            return Some(value.div_ceil(1000));
        }
        let scale = match unit.bytes().next() {
            Some(b'm') => 60,
            Some(b'h') => 3_600,
            Some(b'd') => 86_400,
            _ => 1,
        };
        Some(value.saturating_add(round_up).saturating_mul(scale))
    })
}

/// Why a remote fetch failed. Carries no strings by design: a response body can echo
/// tokens, so there is no field it could leak through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchFailure {
    Unauthorized,
    RateLimited { retry_after_secs: Option<u64> },
    Timeout,
    Network,
    Http(u16),
    Parse,
}

impl FetchFailure {
    /// Stable short identifier for diagnostics.
    pub fn code(&self) -> String {
        match self {
            Self::Unauthorized => "unauthorized".to_string(),
            Self::RateLimited { .. } => "rate_limited".to_string(),
            Self::Timeout => "timeout".to_string(),
            Self::Network => "network".to_string(),
            Self::Http(status) => format!("http_{status}"),
            Self::Parse => "parse".to_string(),
        }
    }
}

/// Why a fetch was not attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Test,
    NoCredentials,
    Disabled,
}

/// Result of a best-effort remote fetch with a cached fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome<T> {
    Fresh(T),
    Stale {
        value: T,
        age_secs: u64,
        why: FetchFailure,
    },
    Unavailable(FetchFailure),
    Skipped(SkipReason),
}

/// What to do after a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    Retry { backoff_ms: u64 },
    Recycle,
    Compact,
    Stop,
}

/// Pure recovery policy. `attempts_used` counts recovery actions already spent in this turn.
pub fn decide_recovery(
    class: &ErrorClass,
    attempts_used: u8,
    recycles_used: u8,
    max_attempts: u8,
    max_recycles: u8,
    breaker_open: bool,
) -> RecoveryDecision {
    use RecoveryDecision::{Compact, Recycle, Retry, Stop};

    if matches!(
        class,
        ErrorClass::SecurityRefusal
            | ErrorClass::UserCancelled
            | ErrorClass::Permanent
            | ErrorClass::ToolError
    ) || breaker_open
        || attempts_used >= max_attempts
    {
        return Stop;
    }
    let can_recycle = recycles_used < max_recycles;
    match *class {
        ErrorClass::SessionBroken if can_recycle => Recycle,
        ErrorClass::ContextOverflow if can_recycle => Compact,
        ErrorClass::Transient => Retry {
            backoff_ms: if attempts_used == 0 { 1000 } else { 4000 },
        },
        ErrorClass::QuotaRateLimit {
            retry_after_secs: Some(secs),
        } if secs <= 30 => Retry {
            backoff_ms: secs * 1000,
        },
        _ => Stop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_follows_priority_table() {
        use ErrorClass::*;
        let quota = |retry_after_secs| QuotaRateLimit { retry_after_secs };
        let cases = [
            ("path escapes workspace root: /etc/passwd", SecurityRefusal),
            (
                "access to accounts directory is forbidden: x",
                SecurityRefusal,
            ),
            (
                "shell refused: active scope grants require bubblewrap (bwrap)",
                SecurityRefusal,
            ),
            // Each of these also matches a lower class.
            ("permission denied: operation cancelled", SecurityRefusal),
            ("cancelled by user: 401 unauthorized", UserCancelled),
            ("401 Unauthorized: rate limit, timed out", Permanent),
            ("HTTP 429 too many requests: context window", quota(None)),
            (
                "context window exceeded; connection closed",
                ContextOverflow,
            ),
            ("broken pipe after timeout", SessionBroken),
            (
                "RPC error -32000: RPC connection closed (EOF)",
                SessionBroken,
            ),
            ("RPC writer channel closed", SessionBroken),
            ("invalid_request_error: prompt is too long", ContextOverflow),
            ("request timed out", Transient),
            ("upstream returned 503", Transient),
            ("spawn failed: ETXTBSY", Transient),
            ("Connection refused (os error 111)", Transient),
            ("something nobody has seen", Permanent),
            ("read 5030 lines thereof", Permanent),
            ("", Permanent),
        ];
        for (msg, expected) in cases {
            assert_eq!(classify_error_text(msg), expected, "{msg}");
        }
    }

    #[test]
    fn classify_parses_retry_after() {
        for (msg, secs) in [
            ("rate limit, retry after 12 seconds", Some(12)),
            ("429 Retry-After: 7", Some(7)),
            ("rate_limit retry_after_secs=30", Some(30)),
            ("quota: try again in 5m", Some(300)),
            ("rate limit: try again in 1.5s", Some(2)),
            ("rate limit: try again in 250ms", Some(1)),
            ("rate limit: retry after a while", None),
        ] {
            assert_eq!(
                classify_error_text(msg),
                ErrorClass::QuotaRateLimit {
                    retry_after_secs: secs
                },
                "{msg}"
            );
        }
    }

    #[test]
    fn sanitize_redacts_secrets_even_behind_ansi() {
        let out = sanitize_for_boundary(
            "a mht_0123456789abcdef b \u{1b}[31mmht_fedcba9876543210\u{1b}[0m",
            1024,
        );
        assert_eq!(out.as_str(), "a [REDACTED] b [REDACTED]");
    }

    #[test]
    fn sanitize_strips_controls_and_keeps_newline_and_tab() {
        let raw = "\u{1b}[1;31mred\u{1b}[0m\tx\r\ny\u{7}\u{0}\u{1b}]0;title\u{7}z\u{1b}(Bw";
        assert_eq!(sanitize_for_boundary(raw, 1024).as_str(), "red\tx\nyzw");
    }

    #[test]
    fn sanitize_strips_url_queries() {
        let raw = "GET https://api.example.com/v1/x?code=abc&state=z failed \
                   (see https://a.io/p?x=1). \"http://h/q?token=s3cr3t&y=2\" why?";
        assert_eq!(
            sanitize_for_boundary(raw, 1024).as_str(),
            "GET https://api.example.com/v1/x failed (see https://a.io/p). \"http://h/q\" why?"
        );
    }

    #[test]
    fn sanitize_escapes_data_close_case_insensitively() {
        assert_eq!(
            sanitize_for_boundary("x </DATA> </data </DaTa> </datum>", 1024).into_string(),
            "x <\\/DATA> <\\/data <\\/DaTa> </datum>"
        );
        assert_eq!(escape_data_close("ğ</data>ş"), "ğ<\\/data>ş");
        assert_eq!(escape_data_close("</da"), "</da");
    }

    #[test]
    fn sanitize_truncates_on_char_boundary() {
        assert_eq!(sanitize_for_boundary("ğğğ", 3).as_str(), "ğ");
        assert_eq!(sanitize_for_boundary("abc", 0).as_str(), "");
        assert_eq!(sanitize_for_boundary("abc", 10).to_string(), "abc");
    }

    #[test]
    fn decide_never_recovers_non_retryable_or_open_breaker() {
        let every = [
            ErrorClass::Transient,
            ErrorClass::SessionBroken,
            ErrorClass::ContextOverflow,
            ErrorClass::ToolError,
            ErrorClass::QuotaRateLimit {
                retry_after_secs: Some(1),
            },
            ErrorClass::SecurityRefusal,
            ErrorClass::UserCancelled,
            ErrorClass::Permanent,
        ];
        for class in every {
            let never = matches!(
                class,
                ErrorClass::SecurityRefusal
                    | ErrorClass::UserCancelled
                    | ErrorClass::Permanent
                    | ErrorClass::ToolError
            );
            for attempts in 0..4 {
                for recycles in 0..3 {
                    if never {
                        assert_eq!(
                            decide_recovery(&class, attempts, recycles, u8::MAX, u8::MAX, false),
                            RecoveryDecision::Stop
                        );
                    }
                    assert_eq!(
                        decide_recovery(&class, attempts, recycles, u8::MAX, u8::MAX, true),
                        RecoveryDecision::Stop
                    );
                }
            }
            assert_eq!(
                decide_recovery(&class, 2, 0, 2, 1, false),
                RecoveryDecision::Stop
            );
        }
    }

    #[test]
    fn decide_picks_action_within_budget() {
        use RecoveryDecision::*;
        let decide =
            |class, attempts, recycles| decide_recovery(&class, attempts, recycles, 2, 1, false);
        assert_eq!(
            decide(ErrorClass::Transient, 0, 0),
            Retry { backoff_ms: 1000 }
        );
        assert_eq!(
            decide(ErrorClass::Transient, 1, 0),
            Retry { backoff_ms: 4000 }
        );
        assert_eq!(decide(ErrorClass::SessionBroken, 0, 0), Recycle);
        assert_eq!(decide(ErrorClass::SessionBroken, 1, 1), Stop);
        assert_eq!(decide(ErrorClass::ContextOverflow, 0, 0), Compact);
        assert_eq!(decide(ErrorClass::ContextOverflow, 1, 1), Stop);
        let quota = |retry_after_secs| ErrorClass::QuotaRateLimit { retry_after_secs };
        assert_eq!(decide(quota(Some(30)), 0, 0), Retry { backoff_ms: 30_000 });
        assert_eq!(decide(quota(Some(31)), 0, 0), Stop);
        assert_eq!(decide(quota(None), 0, 0), Stop);
    }

    #[test]
    fn fetch_failure_codes() {
        for (failure, code) in [
            (FetchFailure::Unauthorized, "unauthorized"),
            (
                FetchFailure::RateLimited {
                    retry_after_secs: Some(3),
                },
                "rate_limited",
            ),
            (FetchFailure::Timeout, "timeout"),
            (FetchFailure::Network, "network"),
            (FetchFailure::Http(503), "http_503"),
            (FetchFailure::Parse, "parse"),
        ] {
            assert_eq!(failure.code(), code);
        }
    }
}
