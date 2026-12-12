//! Plain-text run processing: emoji shortcodes, standalone emoticons, restricted typographer
//! replacements, smart quotes and finally HTML escaping.
//!
//! A "plain run" is a slice of the source line that was not consumed by any markup (code spans,
//! URLs, backslash escapes, links, ...), so none of the replacements here ever touch those.
//! `prev` / `next` are the real neighbouring characters of the run in the string being rendered
//! (`None` at the very start / end), used for standalone-token and quote decisions.

use super::emoji;

/// Bytes that can start a replacement or need HTML escaping; runs without any are copied as-is.
const TRIGGERS: &[u8] = b":;8<(+.?!,-\"'&>";

/// Emoticons (longest first) and their emoji. Only applied as standalone tokens.
const EMOTICONS: &[(&str, &str)] = &[
    (":'(", "😢"),
    (":-)", "😃"),
    (":-(", "😦"),
    (":-D", "😄"),
    (":-P", "😛"),
    (";-)", "😉"),
    ("8-)", "😎"),
    (":)", "😃"),
    (":(", "😦"),
    (":D", "😄"),
    (":P", "😛"),
    (";)", "😉"),
    ("<3", "\u{2764}\u{fe0f}"),
];

/// Longest accepted shortcode name (in chars).
const MAX_SHORTCODE_LEN: usize = 32;

/// Appends the processed, HTML-escaped form of the plain run `text` to `out`.
pub(super) fn push_plain(out: &mut String, text: &str, prev: Option<char>, next: Option<char>) {
    if !text.bytes().any(|b| TRIGGERS.contains(&b)) {
        out.push_str(text);
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut k = 0usize;
    while let Some(&ch) = chars.get(k) {
        let before = if k == 0 {
            prev
        } else {
            chars.get(k - 1).copied()
        };
        match typo_at(&chars, k, before, next) {
            Some((rep, nk)) => {
                out.push_str(&rep);
                k = nk.max(k + 1);
            }
            None => {
                push_escaped(out, ch);
                k += 1;
            }
        }
    }
}

fn push_escaped(out: &mut String, c: char) {
    match c {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        _ => out.push(c),
    }
}

/// Number of consecutive `c` characters starting at `k`.
fn run_len(chars: &[char], k: usize, c: char) -> usize {
    chars
        .get(k..)
        .map_or(0, |r| r.iter().take_while(|&&x| x == c).count())
}

/// Tries every replacement at position `k`; returns the replacement and the index after the
/// consumed source characters. Run-based rules always consume the whole run (linear time).
fn typo_at(
    chars: &[char],
    k: usize,
    before: Option<char>,
    next: Option<char>,
) -> Option<(String, usize)> {
    let ch = *chars.get(k)?;
    match ch {
        ':' => shortcode_at(chars, k, before, next).or_else(|| emoticon_at(chars, k, before, next)),
        ';' | '8' | '<' => emoticon_at(chars, k, before, next),
        '(' => paren_symbol(chars, k, before),
        '+' => (chars.get(k + 1) == Some(&'-')).then(|| ("±".to_string(), k + 2)),
        '.' => {
            let d = run_len(chars, k, '.');
            if d >= 3 {
                Some(("…".to_string(), k + d))
            } else {
                Some((".".repeat(d), k + d))
            }
        }
        '?' | '!' => {
            let r = run_len(chars, k, ch);
            let d = run_len(chars, k + r, '.');
            let keep = if r >= 4 { 3 } else { r };
            let mut rep = ch.to_string().repeat(keep);
            let mut end = k + r;
            if d >= 2 {
                rep.push_str("..");
                end += d;
            }
            Some((rep, end))
        }
        ',' => {
            let r = run_len(chars, k, ',');
            Some((",".to_string(), k + r))
        }
        '-' => {
            let r = run_len(chars, k, '-');
            let after = chars.get(k + r).copied().or(next);
            let ws_before = before.is_none_or(char::is_whitespace);
            let ws_after = after.is_none_or(char::is_whitespace);
            if (r == 2 || r == 3) && ws_before && ws_after {
                let dash = if r == 2 { "–" } else { "—" };
                Some((dash.to_string(), k + r))
            } else {
                Some(("-".repeat(r), k + r))
            }
        }
        '"' => {
            let q = if opens_quote(before) { "“" } else { "”" };
            Some((q.to_string(), k + 1))
        }
        '\'' => {
            let q = if opens_quote(before) { "‘" } else { "’" };
            Some((q.to_string(), k + 1))
        }
        _ => None,
    }
}

/// `:name:` emoji shortcode at `k`. Both neighbours must be non-alphanumeric, so `10:30:45` and
/// `key:value:x` are never touched.
fn shortcode_at(
    chars: &[char],
    k: usize,
    before: Option<char>,
    next: Option<char>,
) -> Option<(String, usize)> {
    if before.is_some_and(char::is_alphanumeric) {
        return None;
    }
    let mut e = k + 1;
    let mut name = String::new();
    while let Some(&c) = chars.get(e) {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-') {
            name.push(c.to_ascii_lowercase());
            e += 1;
            if name.len() > MAX_SHORTCODE_LEN {
                return None;
            }
        } else {
            break;
        }
    }
    if name.is_empty() || chars.get(e) != Some(&':') {
        return None;
    }
    let after = chars.get(e + 1).copied().or(next);
    if after.is_some_and(char::is_alphanumeric) {
        return None;
    }
    emoji::shortcode(&name).map(|g| (g.to_string(), e + 1))
}

/// Emoticon at `k`, only as a standalone token.
fn emoticon_at(
    chars: &[char],
    k: usize,
    before: Option<char>,
    next: Option<char>,
) -> Option<(String, usize)> {
    let before_ok = match before {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\''),
    };
    if !before_ok {
        return None;
    }
    for (tok, emo) in EMOTICONS {
        let hit = tok
            .chars()
            .enumerate()
            .all(|(d, tc)| chars.get(k + d) == Some(&tc));
        if !hit {
            continue;
        }
        let len = tok.chars().count();
        let after_ok = match chars.get(k + len).copied().or(next) {
            None => true,
            Some(c) => {
                c.is_whitespace()
                    || matches!(
                        c,
                        '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '"' | '\''
                    )
            }
        };
        if after_ok {
            return Some((emo.to_string(), k + len));
        }
    }
    None
}

/// `(c)` `(r)` `(tm)` (any of the two cases) unless glued to a preceding alphanumeric (`fn(c)`).
fn paren_symbol(chars: &[char], k: usize, before: Option<char>) -> Option<(String, usize)> {
    if before.is_some_and(char::is_alphanumeric) {
        return None;
    }
    let c1 = chars.get(k + 1).copied();
    let c2 = chars.get(k + 2).copied();
    let c3 = chars.get(k + 3).copied();
    match (c1, c2, c3) {
        (Some('c' | 'C'), Some(')'), _) => Some(("©".to_string(), k + 3)),
        (Some('r' | 'R'), Some(')'), _) => Some(("®".to_string(), k + 3)),
        (Some('t'), Some('m'), Some(')')) | (Some('T'), Some('M'), Some(')')) => {
            Some(("™".to_string(), k + 4))
        }
        _ => None,
    }
}

/// A quote opens after start / whitespace / opening brackets / dashes, otherwise it closes
/// (so apostrophes inside words become `’`).
fn opens_quote(before: Option<char>) -> bool {
    match before {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, '(' | '[' | '{' | '—' | '–'),
    }
}
