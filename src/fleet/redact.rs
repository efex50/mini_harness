//! Secret redaction for worker session listings and history transcripts.

const TOKEN_PREFIXES: &[&str] = &[
    "github_pat_",
    "sk_live_",
    "mht_",
    "mhi_",
    "sk-",
    "ghp_",
    "gho_",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "AIza",
];

const SENSITIVE_KEY_SUBSTRINGS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "private_key",
];

/// Redacts common secret patterns (tokens, passwords, bearer headers, PEM private keys)
/// from session previews and history text before returning them to callers.
pub fn redact_secrets(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let step1 = redact_pem_private_keys(text);
    let step2 = redact_bearer_tokens(&step1);
    let step3 = redact_key_values(&step2);
    redact_prefixed_tokens(&step3)
}

fn redact_pem_private_keys(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(begin_rel) = rest.find("-----BEGIN") {
        let after_begin = &rest[begin_rel + "-----BEGIN".len()..];
        let Some(hdr_end_rel) = find_header_close(after_begin) else {
            out.push_str(&rest[..begin_rel + "-----BEGIN".len()]);
            rest = after_begin;
            continue;
        };
        let header = &after_begin[..hdr_end_rel];
        if !header.contains("PRIVATE KEY") {
            let advance = begin_rel + "-----BEGIN".len() + hdr_end_rel + 5;
            out.push_str(&rest[..advance]);
            rest = &rest[advance..];
            continue;
        }

        out.push_str(&rest[..begin_rel]);
        out.push_str("[REDACTED]");

        let body_start = begin_rel + "-----BEGIN".len() + hdr_end_rel + 5;
        let body = &rest[body_start..];
        if let Some(end_rel) = body.find("-----END") {
            let after_end = &body[end_rel + "-----END".len()..];
            if let Some(end_close_rel) = find_header_close(after_end) {
                rest = &after_end[end_close_rel + 5..];
                continue;
            }
        }
        // Unclosed private key block (e.g., truncated): redact through the end of the string.
        rest = "";
        break;
    }

    out.push_str(rest);
    out
}

fn find_header_close(s: &str) -> Option<usize> {
    let mut limit = s.len().min(96);
    while !s.is_char_boundary(limit) {
        limit -= 1;
    }
    let slice = &s[..limit];
    let nl = slice.find(['\n', '\r']).unwrap_or(limit);
    slice[..nl].find("-----")
}

fn redact_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let boundary = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
        if boundary && i + 7 <= bytes.len() {
            let prefix = input.get(i..i + 6).unwrap_or("");
            if (prefix == "Bearer" || prefix == "bearer") && matches!(bytes[i + 6], b' ' | b'\t') {
                out.push_str(prefix);
                let mut ws_end = i + 6;
                while ws_end < bytes.len() && matches!(bytes[ws_end], b' ' | b'\t') {
                    out.push(bytes[ws_end] as char);
                    ws_end += 1;
                }
                let val_end = scan_unquoted_value_end(input, ws_end);
                if val_end > ws_end {
                    out.push_str("[REDACTED]");
                    i = val_end;
                    continue;
                }
                i = ws_end;
                continue;
            }
        }

        let ch = input[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn redact_key_values(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if let Some((sep_end, val_start)) = match_sensitive_key_sep(input, i) {
            out.push_str(&input[i..val_start]);
            if val_start >= bytes.len() || matches!(bytes[val_start], b'\n' | b'\r') {
                i = val_start;
                continue;
            }
            if matches!(bytes[val_start], b'"' | b'\'') {
                let quote = bytes[val_start];
                let val_end = scan_quoted_value_end(input, val_start, quote);
                out.push(quote as char);
                out.push_str("[REDACTED]");
                if val_end <= bytes.len() && val_end > val_start + 1 && bytes[val_end - 1] == quote
                {
                    out.push(quote as char);
                }
                i = val_end;
                continue;
            }
            let val_end = scan_unquoted_value_end(input, val_start);
            if val_end > val_start {
                out.push_str("[REDACTED]");
                i = val_end;
                continue;
            }
            i = sep_end;
            continue;
        }

        let ch = input[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEY_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// Attempts to match a sensitive `key=`, `key:`, `"key":`, or `'key':` starting at `i`.
/// Returns `Some((sep_end, val_start))` where `val_start` is after horizontal whitespace.
fn match_sensitive_key_sep(input: &str, i: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let boundary = i == 0 || !is_key_char(bytes[i - 1]);
    if !boundary {
        return None;
    }

    let key_after = if matches!(bytes[i], b'"' | b'\'') {
        let quote = bytes[i];
        let mut j = i + 1;
        while j < bytes.len() && j - i <= 65 {
            if bytes[j] == quote {
                break;
            }
            if matches!(bytes[j], b'\n' | b'\r' | b'{' | b'}' | b'[' | b']' | b',') {
                return None;
            }
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != quote || j == i + 1 {
            return None;
        }
        let key = &input[i + 1..j];
        if !is_sensitive_key(key) {
            return None;
        }
        j + 1
    } else if is_key_char(bytes[i]) {
        let mut j = i;
        while j < bytes.len() && is_key_char(bytes[j]) {
            j += 1;
        }
        let key = &input[i..j];
        if !is_sensitive_key(key) {
            return None;
        }
        j
    } else {
        return None;
    };

    let mut sep = key_after;
    while sep < bytes.len() && matches!(bytes[sep], b' ' | b'\t') {
        sep += 1;
    }
    if sep >= bytes.len() || !matches!(bytes[sep], b'=' | b':') {
        return None;
    }
    let sep_end = sep + 1;
    let mut val_start = sep_end;
    while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
        val_start += 1;
    }
    Some((sep_end, val_start))
}

fn scan_quoted_value_end(input: &str, quote_pos: usize, quote: u8) -> usize {
    let bytes = input.as_bytes();
    let mut j = quote_pos + 1;
    while j < bytes.len() {
        let b = bytes[j];
        if matches!(b, b'\n' | b'\r') {
            return j;
        }
        if b == b'\\' && j + 1 < bytes.len() && !matches!(bytes[j + 1], b'\n' | b'\r') {
            // Skip the escaped character as a whole (it may be multi-byte).
            j += 1 + input[j + 1..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if b == quote {
            return j + 1;
        }
        j += 1;
    }
    bytes.len()
}

fn scan_unquoted_value_end(input: &str, start: usize) -> usize {
    let mut i = start;
    for ch in input[start..].chars() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}') {
            break;
        }
        i += ch.len_utf8();
    }
    i
}

fn redact_prefixed_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let boundary = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t'
                    | b'\n'
                    | b'\r'
                    | b'"'
                    | b'\''
                    | b'`'
                    | b'('
                    | b'['
                    | b'{'
                    | b'='
                    | b':'
                    | b','
                    | b';'
                    | b'<'
            );
        if boundary {
            let rest = &input[i..];
            if TOKEN_PREFIXES.iter().any(|p| rest.starts_with(p)) {
                let word_end = scan_prefixed_word_end(input, i);
                if input[i..word_end].chars().count() >= 16 {
                    out.push_str("[REDACTED]");
                    i = word_end;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn scan_prefixed_word_end(input: &str, start: usize) -> usize {
    let mut i = start;
    for ch in input[start..].chars() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ')' | ']' | '}' | ',' | ';' | '>')
        {
            break;
        }
        i += ch.len_utf8();
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_prefixed_tokens_at_least_16_chars() {
        let cases = [
            "token mht_0123456789abcdef done",
            "use \"mhi_0123456789abcdef\" now",
            "key='sk-0123456789abcdef'",
            "live sk_live_0123456789abcdef",
            "gh ghp_0123456789abcdef",
            "gho gho_0123456789abcdef",
            "pat github_pat_0123456789abcdef",
            "slack xoxb-0123456789abcdef",
            "slack xoxp-0123456789abcdef",
            "aws AKIAIOSFODNN7EXAMPLE",
            "gcp AIzaSyDaGmWKa4JsXZ_HjGw7ISLn",
        ];
        for case in cases {
            let out = redact_secrets(case);
            assert!(
                out.contains("[REDACTED]"),
                "expected [REDACTED] in `{out}` for `{case}`"
            );
            assert!(
                !out.contains("0123456789abcdef")
                    && !out.contains("AKIAIOSFODNN7EXAMPLE")
                    && !out.contains("AIzaSyDa"),
                "secret leaked in `{out}`"
            );
        }

        // Shorter than 16 chars stays unchanged.
        assert_eq!(redact_secrets("sk-short123"), "sk-short123");
        assert_eq!(redact_secrets("mht_short"), "mht_short");
        // Not at word boundary stays unchanged.
        assert_eq!(
            redact_secrets("prefix-sk-0123456789abcdef"),
            "prefix-sk-0123456789abcdef"
        );
    }

    #[test]
    fn redacts_bearer_values() {
        assert_eq!(
            redact_secrets("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_secrets("header bearer tok_secret_abc123; next"),
            "header bearer [REDACTED]; next"
        );
    }

    #[test]
    fn redacts_key_value_forms() {
        assert_eq!(
            redact_secrets("DB_PASSWORD=hunter2 PGUSER=app"),
            "DB_PASSWORD=[REDACTED] PGUSER=app"
        );
        assert_eq!(
            redact_secrets("passwd=\"my secret pass\""),
            "passwd=\"[REDACTED]\""
        );
        assert_eq!(
            redact_secrets("client_secret: supersecret123"),
            "client_secret: [REDACTED]"
        );
        assert_eq!(
            redact_secrets(r#"{"api_key": "abc123xyz", "apikey": "def456", "private_key": "k"}"#),
            r#"{"api_key": "[REDACTED]", "apikey": "[REDACTED]", "private_key": "[REDACTED]"}"#
        );
        assert_eq!(
            redact_secrets("ACCESS_TOKEN='tok_xyz'"),
            "ACCESS_TOKEN='[REDACTED]'"
        );
    }

    #[test]
    fn redacts_pem_private_key_blocks() {
        let pem = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA1234\nsecretline\n-----END RSA PRIVATE KEY-----\nafter";
        assert_eq!(redact_secrets(pem), "before\n[REDACTED]\nafter");

        let pkcs8 = "-----BEGIN PRIVATE KEY-----\nabcdef\n-----END PRIVATE KEY-----";
        assert_eq!(redact_secrets(pkcs8), "[REDACTED]");

        // Certificates are not private keys and remain intact.
        let cert = "-----BEGIN CERTIFICATE-----\nMIIBIjANBgkqhkiG\n-----END CERTIFICATE-----";
        assert_eq!(redact_secrets(cert), cert);
    }

    #[test]
    fn leaves_normal_text_unchanged() {
        let normal = "Read src/main.rs, updated 3 functions, ran cargo test (14 passed). Note: check line 42.";
        assert_eq!(redact_secrets(normal), normal);
    }

    #[test]
    fn multibyte_input_never_panics() {
        let samples = [
            "şifre password=ğüşıöç token: \"çok gizli\" ✓",
            "Bearer çğü€ and sk-ŞŞŞŞŞŞŞŞŞŞŞŞŞŞŞŞŞŞ end",
            "-----BEGIN ÖZEL PRIVATE KEY-----\nçç\n-----END PRIVATE KEY-----",
            "🔑secret=🔒🔒 apikey:'é' mht_ééééééééééééééééé",
            "token",
            "password=",
            "Bearer",
            "-----BEGIN",
            "\"secret\": \"",
            "\"secret\": \"a\\ğb\" Bearerğ bearer\tö",
        ];
        for s in samples {
            let _ = redact_secrets(s);
            for (idx, _) in s.char_indices() {
                let _ = redact_secrets(&s[idx..]);
            }
        }
    }
}
