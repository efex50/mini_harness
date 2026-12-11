//! Input validation, secret redaction, FTS5 query neutralization, and `<data>` framing for the
//! project knowledge base.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::HashSet;

use harness_core::fleet::redact::redact_secrets;

use super::{
    KbError, LinkKind, MAX_FTS_QUERY_BYTES, MAX_FTS_QUERY_TERMS, MAX_LINKS_PER_PAGE,
    MAX_TITLE_CHARS, PageLinksView, WikiPage,
};

/// Validates a wiki slug against `^[a-z0-9][a-z0-9._/-]{0,127}$` with no `..` and no `//`.
pub fn validate_slug(slug: &str) -> Result<(), KbError> {
    let bytes = slug.as_bytes();
    if !(1..=128).contains(&bytes.len()) {
        return Err(KbError::InvalidSlug(
            "slug must be 1..=128 ASCII characters".into(),
        ));
    }
    let Some(&first) = bytes.first() else {
        return Err(KbError::InvalidSlug("slug must not be empty".into()));
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(KbError::InvalidSlug("slug must start with [a-z0-9]".into()));
    }
    if !bytes.iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'/' | b'-')
    }) {
        return Err(KbError::InvalidSlug(
            "slug may only contain [a-z0-9._/-]".into(),
        ));
    }
    if slug.contains("..") {
        return Err(KbError::InvalidSlug("slug must not contain `..`".into()));
    }
    if slug.contains("//") {
        return Err(KbError::InvalidSlug("slug must not contain `//`".into()));
    }
    Ok(())
}

/// Validates a project identifier used as a knowledge-base partition key.
pub fn validate_project_id(project_id: &str) -> Result<(), KbError> {
    let bytes = project_id.as_bytes();
    if !(1..=64).contains(&bytes.len()) {
        return Err(KbError::InvalidInput(
            "project_id must be 1..=64 ASCII characters".into(),
        ));
    }
    let Some(&first) = bytes.first() else {
        return Err(KbError::InvalidInput("project_id must not be empty".into()));
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit() || first == b'_') {
        return Err(KbError::InvalidInput(
            "project_id must start with [a-z0-9_]".into(),
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(KbError::InvalidInput(
            "project_id may only contain [a-z0-9._-]".into(),
        ));
    }
    if project_id.contains("..") {
        return Err(KbError::InvalidInput(
            "project_id must not contain `..`".into(),
        ));
    }
    Ok(())
}

/// Truncates `s` to at most `max_bytes` along a valid UTF-8 character boundary.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Strips NUL and control characters (keeping `\n` and `\t`) and redacts secrets.
pub fn sanitize_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || (!c.is_control() && c != '\0'))
        .collect();
    redact_secrets(&cleaned)
}

/// Sanitizes a single-line title and caps it to [`MAX_TITLE_CHARS`] Unicode scalar values.
pub fn sanitize_title(raw: &str) -> String {
    let scrubbed = sanitize_text(raw);
    let single_line: String = scrubbed
        .chars()
        .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
        .collect();
    single_line.trim().chars().take(MAX_TITLE_CHARS).collect()
}

/// Sanitizes an attribution actor identifier into a single line (<= 128 chars), redacting secrets.
pub fn sanitize_actor_id(raw: &str) -> String {
    let single_line: String = raw
        .chars()
        .filter_map(|c| match c {
            '\n' | '\t' => Some(' '),
            '\0' => None,
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let redacted = redact_secrets(&single_line);
    let out: String = redacted.trim().chars().take(128).collect();
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

/// Validates a relative repository file path reference for a knowledge link.
pub fn validate_repo_file_ref(raw: &str) -> Result<String, KbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(KbError::InvalidInput(
            "repo file reference must not be empty".into(),
        ));
    }
    if trimmed.len() > 256 {
        return Err(KbError::InvalidInput(
            "repo file reference must be <= 256 bytes".into(),
        ));
    }
    if trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(KbError::InvalidInput(
            "repo file reference must not contain control characters".into(),
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(KbError::InvalidInput(
            "repo file reference must be a relative path".into(),
        ));
    }
    if trimmed.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(KbError::InvalidInput(
            "repo file reference must not contain `..` path segments".into(),
        ));
    }
    Ok(redact_secrets(trimmed))
}

/// Validates an HTTP(S) URL reference for a knowledge link.
pub fn validate_url_ref(raw: &str) -> Result<String, KbError> {
    let trimmed = raw.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(KbError::InvalidInput(
            "URL reference must start with http:// or https://".into(),
        ));
    }
    if trimmed.len() > 512 {
        return Err(KbError::InvalidInput(
            "URL reference must be <= 512 bytes".into(),
        ));
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || c.is_control() || c.is_whitespace())
    {
        return Err(KbError::InvalidInput(
            "URL reference must not contain whitespace or control characters".into(),
        ));
    }
    Ok(redact_secrets(trimmed))
}

fn fence_delimiter(line: &str) -> Option<(u8, usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count >= 3 {
        Some((first, count, &trimmed[count..]))
    } else {
        None
    }
}

/// Extracts `[[target]]` and `[[target|label]]` wiki-links from markdown outside fenced code blocks.
pub fn extract_wiki_links(
    default_project_id: &str,
    body: &str,
) -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for line in body.lines() {
        if let Some((delim, count, rest)) = fence_delimiter(line) {
            match active_fence {
                None => {
                    // Backtick opening fences cannot contain backticks in the info string.
                    if !(delim == b'`' && rest.contains('`')) {
                        active_fence = Some((delim, count));
                        continue;
                    }
                }
                Some((open_delim, open_count))
                    if open_delim == delim && count >= open_count && rest.trim().is_empty() =>
                {
                    active_fence = None;
                    continue;
                }
                Some(_) => continue,
            }
        }
        if active_fence.is_some() {
            continue;
        }

        let mut cursor = 0;
        while cursor < line.len() {
            let Some(rel_start) = line[cursor..].find("[[") else {
                break;
            };
            let after_open = cursor + rel_start + 2;
            let Some(rel_end) = line[after_open..].find("]]") else {
                break;
            };
            let inner = &line[after_open..after_open + rel_end];
            if let Some(nested) = inner.find("[[") {
                cursor = after_open + nested;
                continue;
            }
            cursor = after_open + rel_end + 2;

            let (raw_target, raw_label) = match inner.split_once('|') {
                Some((t, l)) => (t.trim(), Some(l)),
                None => (inner.trim(), None),
            };
            let (proj, slug) = match raw_target.split_once(':') {
                Some((p, s)) => (p.trim(), s.trim()),
                None => (default_project_id, raw_target),
            };
            if validate_project_id(proj).is_err() || validate_slug(slug).is_err() {
                continue;
            }
            let key = (proj.to_string(), slug.to_string());
            if !seen.insert(key.clone()) {
                continue;
            }
            let label = raw_label
                .map(sanitize_title)
                .map(|s| s.chars().take(120).collect::<String>())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            out.push((key.0, key.1, label));
            if out.len() >= MAX_LINKS_PER_PAGE {
                return out;
            }
        }
    }

    out
}

/// Folds Turkish dotless `ı` (U+0131) and dotted `İ` (U+0130) to ASCII `i` so SQLite's
/// `unicode61 remove_diacritics 2` tokenizer matches `calisma` <-> `çalışma` symmetrically.
pub(crate) fn fold_turkish_i(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            'ı' | 'İ' => out.push('i'),
            other => out.push(other),
        }
    }
    out
}

/// Neutralizes an untrusted user/model query string for SQLite FTS5 `MATCH`.
///
/// Caps input to 256 UTF-8 bytes and at most 16 whitespace-separated terms, wrapping each term
/// in `"..."` and doubling any inner `"` so FTS5 operators (`NEAR`, `col:`, `*`, `^`, `AND`,
/// `OR`, `NOT`) are parsed strictly as literal text.
pub fn sanitize_fts_query(raw: &str) -> Option<String> {
    let bounded = truncate_utf8_bytes(raw, MAX_FTS_QUERY_BYTES);
    let cleaned: String = bounded
        .chars()
        .map(|c| if c.is_control() || c == '\0' { ' ' } else { c })
        .collect();
    let folded = fold_turkish_i(&cleaned);
    let terms: Vec<String> = folded
        .split_whitespace()
        .take(MAX_FTS_QUERY_TERMS)
        .map(|term| {
            let escaped = term.replace('"', "\"\"");
            format!("\"{escaped}\"")
        })
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

/// Escapes every ASCII case-insensitive occurrence of `</data` as `<\/data` while preserving the
/// original casing (e.g. `</DaTa>` becomes `<\/DaTa>`).
pub fn escape_data_close(content: &str) -> String {
    let bytes = content.as_bytes();
    let needle = b"</data";
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    let mut last = 0;
    while i + needle.len() <= bytes.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            out.push_str(&content[last..i]);
            out.push_str("<\\/");
            out.push_str(&content[i + 2..i + needle.len()]);
            i += needle.len();
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&content[last..]);
    out
}

fn clean_attr(value: &str) -> String {
    value
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '"' | '<' | '>'))
        .collect()
}

/// Wraps a knowledge base page body inside a `<data source="knowledge" ...>` envelope with
/// secret redaction and ASCII case-insensitive `</data` escaping.
pub fn format_knowledge_data_block(
    project: &str,
    slug: &str,
    kind: &str,
    sha: &str,
    body: &str,
) -> String {
    let project = clean_attr(project);
    let slug = clean_attr(slug);
    let kind = clean_attr(kind);
    let sha = clean_attr(sha);
    let escaped = escape_data_close(&sanitize_text(body));
    format!(
        "<data source=\"knowledge\" project=\"{project}\" slug=\"{slug}\" kind=\"{kind}\" sha256=\"{sha}\">\n{escaped}\n</data>"
    )
}

/// Wraps a full knowledge page (with attribution metadata and linked references) inside a
/// `<data source="knowledge" ...>` envelope with secret redaction and case-insensitive `</data`
/// escaping.
pub fn format_knowledge_page_block(page: &WikiPage, links: &PageLinksView) -> String {
    let project = clean_attr(&page.project_id);
    let slug = clean_attr(&page.slug);
    let parent_attr = page
        .parent_slug
        .as_deref()
        .map(|p| format!(" parent_slug=\"{}\"", clean_attr(p)))
        .unwrap_or_default();
    let kind = clean_attr(page.kind.as_str());
    let sha = clean_attr(&page.sha256);
    let added_by = clean_attr(&sanitize_actor_id(&page.added_by));
    let author_role = clean_attr(page.author_role.as_str());
    let updated_by = clean_attr(&sanitize_actor_id(&page.updated_by));
    let updated_role = clean_attr(page.updated_role.as_str());
    let escaped_body = escape_data_close(&sanitize_text(&page.body));

    let mut footer = String::new();
    if links.parent.is_some()
        || !links.outgoing.is_empty()
        || !links.backlinks.is_empty()
        || !links.children.is_empty()
    {
        footer.push_str("\n\n---\nLinks & References:");
        if let Some(ref parent) = links.parent {
            footer.push_str(&format!(
                "\n- Parent: {}:{} ({})",
                parent.project_id, parent.slug, parent.title
            ));
        }
        if !links.children.is_empty() {
            footer.push_str("\n- Children:");
            for child in &links.children {
                footer.push_str(&format!(
                    "\n  - {}:{} ({})",
                    child.project_id, child.slug, child.title
                ));
            }
        }
        if !links.outgoing.is_empty() {
            footer.push_str("\n- Outgoing:");
            for link in &links.outgoing {
                let rel = link.relation.as_str();
                let label_suffix = link
                    .label
                    .as_deref()
                    .map(|l| format!(" — {l}"))
                    .unwrap_or_default();
                match link.link_kind {
                    LinkKind::Page => {
                        let tp = link
                            .target_project_id
                            .as_deref()
                            .unwrap_or(&page.project_id);
                        let ts = link.target_slug.as_deref().unwrap_or("");
                        let status = match (link.target_exists, link.target_title.as_deref()) {
                            (Some(true), Some(t)) => t.to_string(),
                            (Some(true), None) => "exists".to_string(),
                            (Some(false), _) => "[missing]".to_string(),
                            (None, _) => "[unknown]".to_string(),
                        };
                        footer.push_str(&format!(
                            "\n  - [{rel}] page {tp}:{ts}: {status}{label_suffix}"
                        ));
                    }
                    LinkKind::RepoFile => {
                        let rf = link.target_ref.as_deref().unwrap_or("");
                        footer.push_str(&format!("\n  - [{rel}] repo_file {rf}{label_suffix}"));
                    }
                    LinkKind::Url => {
                        let url = link.target_ref.as_deref().unwrap_or("");
                        footer.push_str(&format!("\n  - [{rel}] url {url}{label_suffix}"));
                    }
                }
            }
        }
        if !links.backlinks.is_empty() {
            footer.push_str("\n- Backlinks:");
            for bl in &links.backlinks {
                let label_suffix = bl
                    .label
                    .as_deref()
                    .map(|l| format!(" — {l}"))
                    .unwrap_or_default();
                footer.push_str(&format!(
                    "\n  - [{}] {}:{} ({}, {}) by {} ({}){label_suffix}",
                    bl.relation.as_str(),
                    bl.source_project_id,
                    bl.source_slug,
                    bl.source_title,
                    bl.source_kind.as_str(),
                    bl.added_by,
                    bl.author_role.as_str(),
                ));
            }
        }
    }
    let escaped_footer = if footer.is_empty() {
        String::new()
    } else {
        escape_data_close(&sanitize_text(&footer))
    };

    format!(
        "<data source=\"knowledge\" project=\"{project}\" slug=\"{slug}\"{parent_attr} kind=\"{kind}\" sha256=\"{sha}\" added_by=\"{added_by}\" author_role=\"{author_role}\" updated_by=\"{updated_by}\" updated_role=\"{updated_role}\" created_at=\"{}\" updated_at=\"{}\">\n{escaped_body}{escaped_footer}\n</data>",
        page.created_at, page.updated_at
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_slug_rules() {
        for ok in [
            "architecture",
            "crates/server/architecture",
            "handoff/2026-12-11-abc1234-1",
            "a.b_c-d/0",
            &"a".repeat(128),
        ] {
            assert!(validate_slug(ok).is_ok(), "expected ok for `{ok}`");
        }
        for bad in [
            "",
            ".hidden",
            "-leading-dash",
            "/leading-slash",
            "_leading-underscore",
            "UpperCase",
            "has space",
            "a/../b",
            "a//b",
            "a..b",
            &"a".repeat(129),
        ] {
            assert!(validate_slug(bad).is_err(), "expected err for `{bad}`");
        }
    }

    #[test]
    fn sanitize_text_strips_controls_and_redacts_secrets() {
        let input = "line1\x00\x07\r\n\tsecret mht_0123456789abcdef0123456789abcdef end";
        let out = sanitize_text(input);
        assert!(!out.contains('\0'));
        assert!(!out.contains('\x07'));
        assert!(!out.contains('\r'));
        assert!(out.contains('\n'));
        assert!(out.contains('\t'));
        assert!(!out.contains("mht_0123456789abcdef"));
        assert!(out.contains("[REDACTED]"));
    }

    #[test]
    fn escape_data_close_preserves_case() {
        assert_eq!(
            escape_data_close("a </DaTa> b </DATA> c </data> d"),
            r"a <\/DaTa> b <\/DATA> c <\/data> d"
        );
        let block = format_knowledge_data_block(
            "proj",
            "note/x",
            "note",
            "deadbeef",
            "before </DaTa> after",
        );
        assert!(block.contains(r"<\/DaTa>"));
        assert!(!block.contains("</DaTa>"));
        assert!(block.starts_with("<data source=\"knowledge\" "));
        assert!(block.ends_with("\n</data>"));
    }

    #[test]
    fn sanitize_fts_query_neutralizes_operators_and_enforces_limits() {
        assert_eq!(sanitize_fts_query("   \x00\n\t  "), None);
        assert_eq!(
            sanitize_fts_query(r#"NEAR title:foo bar* ^baz "quoted""#),
            Some(r#""NEAR" "title:foo" "bar*" "^baz" """quoted""""#.to_string())
        );
        let many_terms = (0..30)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let out = sanitize_fts_query(&many_terms).unwrap();
        assert_eq!(out.split_whitespace().count(), MAX_FTS_QUERY_TERMS);

        let long_utf8 = "ç".repeat(200); // 400 bytes
        let out_long = sanitize_fts_query(&long_utf8).unwrap();
        assert!(out_long.len() <= MAX_FTS_QUERY_BYTES + 2);
    }

    #[test]
    fn sanitize_actor_id_cleans_redacts_and_caps() {
        assert_eq!(sanitize_actor_id("  \n\t\x00\x07  "), "unknown");
        assert_eq!(sanitize_actor_id("mgr\nid\t1\x07"), "mgr id 1");
        let redacted = sanitize_actor_id("tok mht_0123456789abcdef0123456789abcdef");
        assert!(!redacted.contains("mht_0123456789abcdef"));
        assert!(redacted.contains("[REDACTED]"));
        let long = "a".repeat(200);
        assert_eq!(sanitize_actor_id(&long).chars().count(), 128);
    }

    #[test]
    fn validate_repo_file_and_url_refs() {
        assert_eq!(
            validate_repo_file_ref("  crates/server/src/lib.rs ").unwrap(),
            "crates/server/src/lib.rs"
        );
        assert_eq!(
            validate_repo_file_ref("src/foo..bar.rs").unwrap(),
            "src/foo..bar.rs"
        );
        for bad in [
            "",
            "   ",
            "/etc/passwd",
            "\\windows\\system32",
            "..",
            "../secret",
            "a/../b",
            "a\\..\\b",
            "a\x00b",
            &"a".repeat(257),
        ] {
            assert!(
                validate_repo_file_ref(bad).is_err(),
                "expected err for `{bad}`"
            );
        }

        assert_eq!(
            validate_url_ref("  https://example.com/docs/v1 ").unwrap(),
            "https://example.com/docs/v1"
        );
        assert_eq!(
            validate_url_ref("http://localhost:8080/health").unwrap(),
            "http://localhost:8080/health"
        );
        for bad_url in [
            "",
            "ftp://example.com/a",
            "javascript:alert(1)",
            "https://example.com/has space",
            "https://example.com/\nnewline",
            &format!("https://example.com/{}", "a".repeat(500)),
        ] {
            assert!(
                validate_url_ref(bad_url).is_err(),
                "expected err for `{bad_url}`"
            );
        }
    }

    #[test]
    fn extract_wiki_links_parses_cross_project_skips_fences_and_dedups() {
        let body = "\
See [[arch/overview]] and [[other-proj:api/v2 | API Contract]] and [[arch/overview|Dup]].
Broken [[unclosed and [[nested/ok|Nested]] here.
Invalid [[Bad Upper]] [[BADPROJ:ok]] [[a:b:c]] [[empty_label|   ]].
```rust
let ignored = \"[[inside/backtick-fence]]\";
```
~~~markdown
[[inside/tilde-fence|Ignored]]
~~~
Back outside [[final/page]].
";
        let links = extract_wiki_links("proj-a", body);
        assert_eq!(
            links,
            vec![
                ("proj-a".to_string(), "arch/overview".to_string(), None),
                (
                    "other-proj".to_string(),
                    "api/v2".to_string(),
                    Some("API Contract".to_string())
                ),
                (
                    "proj-a".to_string(),
                    "nested/ok".to_string(),
                    Some("Nested".to_string())
                ),
                ("proj-a".to_string(), "empty_label".to_string(), None),
                ("proj-a".to_string(), "final/page".to_string(), None),
            ]
        );
    }

    #[test]
    fn format_knowledge_page_block_escapes_body_and_footer() {
        use super::super::store::{BacklinkEntry, ResolvedLink, WikiIndexEntry};
        use super::super::{AuthorRole, LinkRelation, PageKind, PageSource};

        let page = WikiPage {
            project_id: "proj-a".into(),
            slug: "arch/root".into(),
            parent_slug: Some("arch".into()),
            kind: PageKind::Architecture,
            title: "Root".into(),
            body: "Body </DaTa> mht_0123456789abcdef0123456789abcdef".into(),
            sha256: "abc".into(),
            byte_len: 10,
            source: PageSource::Manual,
            source_ref: None,
            added_by: "main".into(),
            author_role: AuthorRole::Main,
            updated_by: "manager:proj-a".into(),
            updated_role: AuthorRole::Manager,
            created_at: 100,
            updated_at: 200,
        };
        let links = PageLinksView {
            project_id: "proj-a".into(),
            slug: "arch/root".into(),
            parent: Some(WikiIndexEntry {
                project_id: "proj-a".into(),
                slug: "arch".into(),
                parent_slug: None,
                kind: PageKind::Architecture,
                title: "Parent </data>".into(),
                sha256: "p".into(),
                byte_len: 1,
                source: PageSource::Manual,
                added_by: "main".into(),
                author_role: AuthorRole::Main,
                updated_by: "main".into(),
                updated_role: AuthorRole::Main,
                created_at: 50,
                updated_at: 50,
                link_count: 1,
            }),
            children: Vec::new(),
            outgoing: vec![
                ResolvedLink {
                    link_kind: LinkKind::Page,
                    relation: LinkRelation::Related,
                    target_project_id: Some("proj-a".into()),
                    target_slug: Some("missing/page".into()),
                    target_ref: None,
                    label: Some("See </DaTa>".into()),
                    auto_extracted: false,
                    added_by: "main".into(),
                    author_role: AuthorRole::Main,
                    target_exists: Some(false),
                    target_title: None,
                },
                ResolvedLink {
                    link_kind: LinkKind::RepoFile,
                    relation: LinkRelation::Reference,
                    target_project_id: None,
                    target_slug: None,
                    target_ref: Some("src/main.rs".into()),
                    label: None,
                    auto_extracted: false,
                    added_by: "main".into(),
                    author_role: AuthorRole::Main,
                    target_exists: None,
                    target_title: None,
                },
            ],
            backlinks: vec![BacklinkEntry {
                source_project_id: "proj-a".into(),
                source_slug: "notes/ref".into(),
                source_title: "Ref </DATA>".into(),
                source_kind: PageKind::Note,
                relation: LinkRelation::SeeAlso,
                label: None,
                added_by: "manager:proj-a".into(),
                author_role: AuthorRole::Manager,
            }],
        };

        let block = format_knowledge_page_block(&page, &links);
        assert!(block.starts_with("<data source=\"knowledge\" "));
        assert!(block.contains("parent_slug=\"arch\""));
        assert!(block.contains("added_by=\"main\""));
        assert!(block.contains("updated_by=\"manager:proj-a\""));
        assert!(block.contains("updated_role=\"manager\""));
        assert!(block.contains("[missing]"));
        assert!(block.contains("repo_file src/main.rs"));
        assert!(!block.contains("mht_0123456789abcdef"));
        assert!(block.contains("[REDACTED]"));
        assert_eq!(block.to_ascii_lowercase().matches("</data").count(), 1);
        assert!(block.ends_with("\n</data>"));
    }
}
