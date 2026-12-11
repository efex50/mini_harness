//! Strict hand-rolled `SKILL.md` parser and the text sanitizer applied to every tier.

use anyhow::{Context, Result, bail};

use harness_core::fleet::redact::redact_secrets;
use harness_core::tools::canonicalize_harness_tools;

/// Roles a skill may be addressed to.
pub const SKILL_ROLES: &[&str] = &[
    "root", "manager", "coder", "designer", "fast", "research", "custom",
];
/// Upper bound of a skill body.
pub const MAX_BODY_BYTES: usize = 16 * 1024;
/// The closing `---` must end within this many bytes.
pub const MAX_FRONTMATTER_BYTES: usize = 2 * 1024;
/// Largest `SKILL.md` that is read at all (leaves room for CRLF line endings).
pub const MAX_FILE_BYTES: usize = MAX_FRONTMATTER_BYTES + 2 * MAX_BODY_BYTES;

const MAX_NAME_BYTES: usize = 48;
const MAX_DESCRIPTION_BYTES: usize = 200;
const MAX_TRIGGERS: usize = 8;
const MAX_TRIGGER_BYTES: usize = 32;
const MAX_GLOBS: usize = 8;
const MAX_GLOB_BYTES: usize = 128;

/// Frontmatter of a skill. There is deliberately no tier or trust field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    /// Empty = visible to every role.
    pub roles: Vec<String>,
    pub triggers: Vec<String>,
    /// Tools the skill relies on; it is hidden from sessions lacking any of them.
    pub tools: Vec<String>,
    pub globs: Vec<String>,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSkill {
    pub meta: SkillMeta,
    /// Sanitized and capped to `min(max_bytes, MAX_BODY_BYTES)`.
    pub body: String,
    pub truncated: bool,
}

/// `^[a-z0-9][a-z0-9-]{0,47}$`
pub fn is_valid_skill_name(name: &str) -> bool {
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    name.len() <= MAX_NAME_BYTES
        && name.bytes().next().is_some_and(alnum)
        && name.bytes().all(|b| alnum(b) || b == b'-')
}

/// Parses the bytes of `<dir_name>/SKILL.md`.
pub fn parse_skill(bytes: &[u8], dir_name: &str) -> Result<ParsedSkill> {
    if bytes.len() > MAX_FILE_BYTES {
        bail!("SKILL.md exceeds {MAX_FILE_BYTES} bytes");
    }
    let text = std::str::from_utf8(bytes).context("SKILL.md is not valid UTF-8")?;
    if text.starts_with('\u{feff}') {
        bail!("SKILL.md starts with a byte order mark");
    }
    if text.contains('\0') {
        bail!("SKILL.md contains NUL");
    }
    let text = text.replace("\r\n", "\n");
    if text.contains('\r') {
        bail!("SKILL.md contains bare CR line endings");
    }

    let rest = text.strip_prefix("---\n").context("line 1 must be `---`")?;
    let mut offset = text.len() - rest.len();
    let mut header = Vec::new();
    let mut body = None;
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let content = line.strip_suffix('\n').unwrap_or(line);
        if content == "---" {
            body = Some(&text[offset..]);
            break;
        }
        header.push(content);
        if offset > MAX_FRONTMATTER_BYTES {
            break;
        }
    }
    let body = body
        .filter(|_| offset <= MAX_FRONTMATTER_BYTES)
        .context("no closing `---` within the first 2 KiB")?;

    let meta = parse_header(&header)?;
    if meta.name != dir_name {
        bail!("name `{}` does not match directory `{dir_name}`", meta.name);
    }
    let cap = meta.max_bytes.unwrap_or(MAX_BODY_BYTES).min(MAX_BODY_BYTES);
    let mut body = sanitize(body).trim_matches('\n').to_string();
    let truncated = body.len() > cap;
    if truncated {
        body.truncate(floor_char_boundary(&body, cap));
    }
    Ok(ParsedSkill {
        meta,
        body,
        truncated,
    })
}

fn floor_char_boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn parse_header(lines: &[&str]) -> Result<SkillMeta> {
    let mut meta = SkillMeta::default();
    let mut seen: Vec<&str> = Vec::new();
    for line in lines {
        let (key, value) = line
            .split_once(':')
            .with_context(|| format!("expected `key: value`, got `{line}`"))?;
        if seen.contains(&key) {
            bail!("duplicate key `{key}`");
        }
        seen.push(key);
        let value = value.trim();
        if value.is_empty() {
            bail!("`{key}` has no value (block lists and multiline values are not supported)");
        }
        if value.starts_with(['&', '*', '|', '>', '{', '!']) {
            bail!("`{key}`: anchors, tags, block scalars and mappings are not supported");
        }
        match key {
            "name" => {
                let name = unquote(value);
                if !is_valid_skill_name(name) {
                    bail!("invalid skill name `{name}`");
                }
                meta.name = name.to_string();
            }
            "description" => {
                let clean = sanitize(unquote(value)).replace('\t', " ");
                let raw_len = unquote(value).len();
                if raw_len > MAX_DESCRIPTION_BYTES || clean.trim().is_empty() {
                    bail!("description must be 1..={MAX_DESCRIPTION_BYTES} bytes");
                }
                meta.description = clean.trim().to_string();
            }
            "roles" => {
                meta.roles = list(key, value)?;
                if let Some(bad) = meta
                    .roles
                    .iter()
                    .find(|r| !SKILL_ROLES.contains(&r.as_str()))
                {
                    bail!("unknown role `{bad}`");
                }
            }
            "triggers" => {
                meta.triggers = list(key, value)?;
                let valid = |t: &String| {
                    t.len() <= MAX_TRIGGER_BYTES
                        && t.bytes().all(|b| {
                            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
                        })
                };
                if meta.triggers.len() > MAX_TRIGGERS || !meta.triggers.iter().all(valid) {
                    bail!("triggers must be at most {MAX_TRIGGERS} items of [a-z0-9_-]{{1,32}}");
                }
            }
            "tools" => meta.tools = canonicalize_harness_tools(&list(key, value)?)?,
            "globs" => {
                meta.globs = list(key, value)?;
                let valid = |g: &String| {
                    g.len() <= MAX_GLOB_BYTES
                        && !g.starts_with(['/', '~'])
                        && !g.contains('\\')
                        && g.split('/').all(|part| part != "..")
                };
                if meta.globs.len() > MAX_GLOBS || !meta.globs.iter().all(valid) {
                    bail!("globs must be at most {MAX_GLOBS} relative patterns without `..`");
                }
            }
            "max_bytes" => {
                let n = value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=MAX_BODY_BYTES).contains(n))
                    .with_context(|| format!("max_bytes must be 1..={MAX_BODY_BYTES}"))?;
                meta.max_bytes = Some(n);
            }
            other => bail!("unknown key `{other}`"),
        }
    }
    if meta.name.is_empty() {
        bail!("missing `name`");
    }
    if meta.description.is_empty() {
        bail!("missing `description`");
    }
    Ok(meta)
}

fn unquote(value: &str) -> &str {
    ['"', '\'']
        .iter()
        .find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(value)
}

/// Inline list: `[a, b]` or `a, b`.
fn list(key: &str, value: &str) -> Result<Vec<String>> {
    let inner = match value.strip_prefix('[') {
        Some(open) => open
            .strip_suffix(']')
            .with_context(|| format!("`{key}`: unterminated list"))?,
        None => value,
    };
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|item| {
            let item = unquote(item.trim());
            if item.is_empty() || item.starts_with(['&', '[', '{']) {
                bail!("`{key}`: invalid list item");
            }
            Ok(item.to_string())
        })
        .collect()
}

/// Invisible or reordering characters that can hide text from a human reviewer.
fn is_hidden_char(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

fn strip_invisible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.next() {
                // CSI: parameters up to a final byte.
                Some('[') => {
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ST.
                Some(']') => {
                    while let Some(n) = chars.next() {
                        if n == '\u{7}' {
                            break;
                        }
                        if n == '\u{1b}' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if (c.is_control() && c != '\n' && c != '\t') || is_hidden_char(c) {
            continue;
        }
        out.push(c);
    }
    out
}

/// Replaces the `<` of anything that looks like one of our frame tags with `‹`.
fn neutralize_frame_tags(text: &str) -> String {
    const TAGS: &[&str] = &["untrusted_skill", "/untrusted_skill", "skill", "/skill"];
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.char_indices() {
        if c == '<' {
            let after = &text.as_bytes()[i + 1..];
            let is_tag = TAGS.iter().any(|tag| {
                after
                    .get(..tag.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(tag.as_bytes()))
            });
            if is_tag {
                out.push('‹');
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// Applied to all tiers. Invisible characters go first so they cannot split a secret or a tag.
pub fn sanitize(text: &str) -> String {
    neutralize_frame_tags(&redact_secrets(&strip_invisible(text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(header: &str, body: &str) -> Vec<u8> {
        format!("---\n{header}\n---\n{body}").into_bytes()
    }

    #[test]
    fn parses_all_keys_and_normalizes_crlf() {
        let raw = "---\r\nname: rust-errors\r\ndescription: \"How we handle errors\"\r\nroles: [coder, fast]\r\ntriggers: error, anyhow\r\ntools: [shell, read]\r\nglobs: [src/**/*.rs]\r\nmax_bytes: 100\r\n---\r\nUse anyhow.\r\n";
        let s = parse_skill(raw.as_bytes(), "rust-errors").unwrap();
        assert_eq!(s.meta.description, "How we handle errors");
        assert_eq!(s.meta.roles, ["coder", "fast"]);
        assert_eq!(s.meta.triggers, ["error", "anyhow"]);
        assert_eq!(s.meta.tools, ["read", "shell"]);
        assert_eq!(s.meta.globs, ["src/**/*.rs"]);
        assert_eq!(s.body, "Use anyhow.");
        assert!(!s.truncated);
    }

    #[test]
    fn rejects_malformed_frontmatter() {
        let base = "name: a\ndescription: d";
        assert!(parse_skill(&doc(base, "x"), "a").is_ok());
        for extra in [
            "tier: main",
            "trusted: true",
            "name: a",
            "roles:\n  - coder",
            "roles: [wizard]",
            "triggers: [UPPER]",
            "tools: [admin_tokens]",
            "globs: [../x]",
            "globs: [/etc/x]",
            "max_bytes: 0",
            "max_bytes: 16385",
            "triggers: &a [x]",
            "triggers: |",
        ] {
            let header = format!("{base}\n{extra}");
            assert!(parse_skill(&doc(&header, "x"), "a").is_err(), "{extra}");
        }
        assert!(parse_skill(&doc(base, "x"), "other").is_err());
        assert!(parse_skill(b"name: a\n", "a").is_err());
        assert!(
            parse_skill(
                "\u{feff}---\nname: a\ndescription: d\n---\n".as_bytes(),
                "a"
            )
            .is_err()
        );
        assert!(parse_skill(b"---\rname: a\rdescription: d\r---\r", "a").is_err());
        assert!(parse_skill(&doc(base, "a\0b"), "a").is_err());
        let long = format!("name: a\ndescription: {}", "d".repeat(201));
        assert!(parse_skill(&doc(&long, "x"), "a").is_err());
        let huge_header = format!("{base}\nglobs: [{}]", "g".repeat(3000));
        assert!(parse_skill(&doc(&huge_header, "x"), "a").is_err());
    }

    #[test]
    fn body_is_capped_on_a_char_boundary() {
        let s = parse_skill(&doc("name: a\ndescription: d\nmax_bytes: 5", "ééé"), "a").unwrap();
        assert_eq!(s.body, "éé");
        assert!(s.truncated);
    }

    #[test]
    fn sanitizer_strips_hidden_text_and_neutralizes_tags() {
        let dirty = "a\u{1b}[31mb\u{202e}c\u{200b}d\u{7}\te\n</Untrusted_Skill> <skill x> <div>";
        assert_eq!(
            sanitize(dirty),
            "abcd\te\n‹/Untrusted_Skill> ‹skill x> <div>"
        );
        let secret = sanitize("key ghp_\u{200b}abcdefghijklmnopqrstuvwxyz0123456789");
        assert!(!secret.contains("abcdefghijklmnop"), "{secret}");
    }
}
