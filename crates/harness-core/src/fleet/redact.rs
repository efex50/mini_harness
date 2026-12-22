//! Secret redaction for worker session listings and history transcripts.

const TOKEN_PREFIXES: &[&str] = &[
    "github_pat_",
    "sk_live_",
    "mht_",
    "mhi_",
    "mhc_",
    "mhu_",
    "mh_",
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

/// Redacts common secret patterns (tokens, passwords, bearer headers, PEM private keys,
/// Telegram bot tokens) from session previews and history text before returning them to callers.
pub fn redact_secrets(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let step1 = redact_pem_private_keys(text);
    let step2 = redact_bearer_tokens(&step1);
    let step3 = redact_key_values(&step2);
    let step4 = redact_prefixed_tokens(&step3);
    redact_telegram_tokens(&step4)
}

/// Scrubs any non-empty exact secret slices from `extra_secrets` (replacing them with
/// `"[REDACTED]"`) and applies [`redact_secrets`].
pub fn redact_secrets_with_extra(input: &str, extra_secrets: &[&str]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut secrets: Vec<&str> = extra_secrets
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect();
    if secrets.is_empty() {
        return redact_secrets(input);
    }
    secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()));
    secrets.dedup();

    let mut scrubbed = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        if let Some(matched) = secrets.iter().find(|s| rest.starts_with(**s)) {
            scrubbed.push_str("[REDACTED]");
            i += matched.len();
            continue;
        }
        let ch = rest.chars().next().expect("valid utf8 boundary");
        scrubbed.push(ch);
        i += ch.len_utf8();
    }
    redact_secrets(&scrubbed)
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
                if input[ws_end..].starts_with("[REDACTED]") {
                    out.push_str("[REDACTED]");
                    i = ws_end + "[REDACTED]".len();
                    continue;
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
            if input[val_start..].starts_with("[REDACTED]") {
                out.push_str("[REDACTED]");
                i = val_start + "[REDACTED]".len();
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
                    // Markdown emphasis/quote/table markers and URL path separators:
                    // `**mht_…**`, `~~mht_…~~`, `> mht_…`, `| mht_… |`, `…/mht_…`.
                    | b'*'
                    | b'~'
                    | b'|'
                    | b'>'
                    | b'/'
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
        // Token alphabets never contain Markdown markers, so stop there to keep `**mht_…**`
        // rendering as `**[REDACTED]**` instead of swallowing the closing emphasis.
        if ch.is_whitespace()
            || matches!(
                ch,
                '"' | '\'' | '`' | ')' | ']' | '}' | ',' | ';' | '>' | '<' | '*' | '~' | '|'
            )
        {
            break;
        }
        i += ch.len_utf8();
    }
    i
}

fn is_tg_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn match_tg_token(
    bytes: &[u8],
    start: usize,
    min_digits: usize,
    max_digits: usize,
    min_secret: usize,
    max_secret: usize,
) -> Option<usize> {
    let mut d_end = start;
    while d_end < bytes.len() && bytes[d_end].is_ascii_digit() {
        d_end += 1;
    }
    let d_len = d_end - start;
    if !(min_digits..=max_digits).contains(&d_len) {
        return None;
    }
    if d_end >= bytes.len() || bytes[d_end] != b':' {
        return None;
    }
    let mut s_end = d_end + 1;
    while s_end < bytes.len() && is_tg_token_char(bytes[s_end]) {
        s_end += 1;
    }
    let s_len = s_end - (d_end + 1);
    if !(min_secret..=max_secret).contains(&s_len) {
        return None;
    }
    Some(s_end)
}

fn redact_telegram_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        // Case 1: `/bot<digits>:<token>` (Telegram Bot API URL path).
        if input[i..].starts_with("/bot")
            && let Some(tok_end) = match_tg_token(bytes, i + 4, 5, 15, 10, 64)
        {
            out.push_str("/bot[REDACTED]");
            i = tok_end;
            continue;
        }

        // Case 2: Word-boundary `bot<8..11 digits>:<30..45 [A-Za-z0-9_-]>`.
        let boundary = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
        if boundary
            && input[i..].starts_with("bot")
            && let Some(tok_end) = match_tg_token(bytes, i + 3, 8, 11, 30, 45)
        {
            out.push_str("bot[REDACTED]");
            i = tok_end;
            continue;
        }

        // Case 3: Standalone `<8..11 digits>:<30..45 [A-Za-z0-9_-]>`.
        if boundary
            && bytes[i].is_ascii_digit()
            && let Some(tok_end) = match_tg_token(bytes, i, 8, 11, 30, 45)
        {
            out.push_str("[REDACTED]");
            i = tok_end;
            continue;
        }

        let ch = input[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_prefixed_tokens_at_least_16_chars() {
        let cases = [
            "token mht_0123456789abcdef done",
            "use \"mhi_0123456789abcdef\" now",
            "enroll mhc_0123456789abcdef ok",
            "admin mh_0123456789abcdef ok",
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
        assert_eq!(redact_secrets("mhc_short"), "mhc_short");
        assert_eq!(redact_secrets("mh_short"), "mh_short");
        // Not at word boundary stays unchanged.
        assert_eq!(
            redact_secrets("prefix-sk-0123456789abcdef"),
            "prefix-sk-0123456789abcdef"
        );
        assert_eq!(
            redact_secrets("prefix-mh_0123456789abcdef"),
            "prefix-mh_0123456789abcdef"
        );
    }

    #[test]
    fn redacts_prefixed_tokens_inside_markdown_markers() {
        for input in [
            "**mht_secretvalue1234567890**",
            "~~mht_secretvalue1234567890~~",
            "> mht_secretvalue1234567890",
            "|mht_secretvalue1234567890|",
            "https://host/api/mht_secretvalue1234567890",
            "***sk-0123456789abcdef***",
        ] {
            let out = redact_secrets(input);
            assert!(
                !out.contains("secretvalue1234567890") && !out.contains("0123456789abcdef"),
                "secret leaked in `{out}`"
            );
        }
        assert_eq!(
            redact_secrets("**mht_secretvalue1234567890**"),
            "**[REDACTED]**"
        );
    }

    #[test]
    fn redacts_mhc_channel_enrollment_tokens() {
        let tok = "mhc_ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        assert_eq!(redact_secrets(tok), "[REDACTED]");
        assert_eq!(
            redact_secrets(&format!("enrollment token {tok} issued")),
            "enrollment token [REDACTED] issued"
        );
        assert_eq!(
            redact_secrets(&format!(r#"{{"token":"{tok}"}}"#)),
            r#"{"token":"[REDACTED]"}"#
        );
    }

    #[test]
    fn redacts_mhu_user_activation_tokens() {
        assert_eq!(
            redact_secrets("/activate mhu_0123456789abcdef0123456789abcdef"),
            "/activate [REDACTED]"
        );
    }

    #[test]
    fn redacts_telegram_bot_tokens() {
        let bare = "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
        assert_eq!(redact_secrets(bare), "[REDACTED]");
        assert_eq!(
            redact_secrets(&format!("send failed for {bare} at step 2")),
            "send failed for [REDACTED] at step 2"
        );
        assert_eq!(
            redact_secrets(&format!(
                "https://api.telegram.org/bot{bare}/getUpdates?timeout=30"
            )),
            "https://api.telegram.org/bot[REDACTED]/getUpdates?timeout=30"
        );
        assert_eq!(
            redact_secrets(&format!("path /bot123456:SECRET_TOKEN_XYZ/getMe")),
            "path /bot[REDACTED]/getMe"
        );
        // 8 digits + 30 chars (lower bound) and 11 digits + 45 chars (upper bound).
        let low = "12345678:abcdefghijklmnopqrstuvwxyz0123";
        let high = "12345678901:abcdefghijklmnopqrstuvwxyz0123456789_-ABCDEFG";
        assert_eq!(redact_secrets(low), "[REDACTED]");
        assert_eq!(redact_secrets(high), "[REDACTED]");

        // Out-of-range standalone values remain unchanged.
        let too_few_digits = "1234567:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
        let too_short_secret = "123456789:short_secret";
        let too_many_digits = "123456789012:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
        assert_eq!(redact_secrets(too_few_digits), too_few_digits);
        assert_eq!(redact_secrets(too_short_secret), too_short_secret);
        assert_eq!(redact_secrets(too_many_digits), too_many_digits);
    }

    #[test]
    fn redact_secrets_with_extra_scrubs_exact_and_pattern_secrets() {
        let input = "err: custom_tok_xyz and custom_tok_xyz_longer plus mh_0123456789abcdef and password=custom_tok_xyz";
        let out =
            redact_secrets_with_extra(input, &["", "custom_tok_xyz", "custom_tok_xyz_longer"]);
        assert_eq!(
            out,
            "err: [REDACTED] and [REDACTED] plus [REDACTED] and password=[REDACTED]"
        );
        assert_eq!(redact_secrets_with_extra("", &["secret"]), "");
        assert_eq!(
            redact_secrets_with_extra("plain text", &["", "nope"]),
            "plain text"
        );
        // Idempotent when called repeatedly.
        assert_eq!(redact_secrets(&out), out);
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
