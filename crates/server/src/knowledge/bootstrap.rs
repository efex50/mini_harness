//! Safe local architecture documentation scanner for bootstrapping a project's wiki.
//!
//! Scans the root `architecture.md`, crate overview and API docs (including legacy docs),
//! and module `ARCH.md` and `API.md` files. Reads enforce `O_NOFOLLOW`, regular-file verification,
//! a 256 KiB per-file limit, a 64-file cap, and hard refusal of `<data>/accounts`.
//! SHA-256 hashes let refresh skip unchanged pages.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::path::Path;

use harness_core::paths::is_account_path;
use serde::Serialize;

use super::chunk::chunk_page;
use super::sanitize::{sanitize_text, sanitize_title, validate_project_id, validate_slug};
use super::store::{EvictedPage, KnowledgeStore, PageLinkInput, UpsertPage, UpsertPageMeta};
use super::{AuthorRole, KbError, LinkKind, LinkRelation, PageKind, PageSource};

/// Maximum size of a single documentation file read during bootstrap (256 KiB).
pub const MAX_BOOTSTRAP_FILE_BYTES: u64 = 256 * 1024;
/// Maximum number of documentation files scanned per bootstrap pass.
pub const MAX_BOOTSTRAP_FILES: usize = 64;

pub(crate) const ROOT_DOC_NAME: &str = "architecture.md";
pub(crate) const CRATE_DOC_NAMES: &[&str] = &["architecture.md", "ARCHITECTURE.md", "API.md"];
pub(crate) const MODULE_DOC_NAME: &str = "ARCH.md";
pub(crate) const MODULE_DOC_NAMES: &[&str] = &[MODULE_DOC_NAME, "API.md"];
/// Maximum number of directories below a crate's `src` to descend.
pub(crate) const MAX_MODULE_DOC_DEPTH: usize = 4;
/// Bound directory listings even when a module tree contains few or no docs.
pub(crate) const MAX_MODULE_DOC_DIRS: usize = 256;

/// Summary of one [`bootstrap_project_docs`] pass (metadata only; never carries file contents).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BootstrapReport {
    pub scanned: usize,
    pub ingested: usize,
    pub unchanged: usize,
    pub rejected: Vec<String>,
    pub pages: Vec<UpsertPageMeta>,
    pub evicted: Vec<EvictedPage>,
}

/// Pre-fetched architecture document for [`ingest_bootstrap_docs`] (used for both local scans
/// and remote worker fetches via `files/list` + `files/read`).
#[derive(Debug, Clone)]
pub struct BootstrapDocInput {
    pub base_slug: String,
    pub rel_path: String,
    pub raw_text: String,
}

/// Scans root, crate, and module documentation under `project_root` into `store`.
pub fn bootstrap_project_docs(
    store: &KnowledgeStore,
    project_id: &str,
    project_root: &Path,
) -> Result<BootstrapReport, KbError> {
    bootstrap_project_docs_inner(store, project_id, project_root, None)
}

/// Ingests pre-fetched architecture documents into `store`, applying the exact same sanitization,
/// chunking, SHA-256 skip, and stale-child pruning as [`bootstrap_project_docs`].
pub fn ingest_bootstrap_docs(
    store: &KnowledgeStore,
    project_id: &str,
    docs: Vec<BootstrapDocInput>,
    rejected: Vec<String>,
    extra_scanned: usize,
) -> Result<BootstrapReport, KbError> {
    validate_project_id(project_id)?;
    let mut report = BootstrapReport {
        scanned: extra_scanned,
        rejected,
        ..Default::default()
    };

    for doc in docs.into_iter().take(MAX_BOOTSTRAP_FILES) {
        report.scanned += 1;
        let sanitized = sanitize_text(&doc.raw_text);
        let title =
            extract_heading_title(&sanitized).unwrap_or_else(|| sanitize_title(&doc.rel_path));
        let chunks = chunk_page(&doc.base_slug, &title, &sanitized);

        // Check if every chunk already matches its stored SHA-256.
        let mut all_unchanged = true;
        let mut keep_slugs = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            keep_slugs.push(chunk.slug.clone());
            let want_sha = workflow_core::sha256_hex(chunk.body.as_bytes());
            if store.get_page_sha256(project_id, &chunk.slug)? != Some(want_sha) {
                all_unchanged = false;
            }
        }
        if all_unchanged {
            let pruned = store.prune_stale_children(project_id, &doc.base_slug, &keep_slugs)?;
            if pruned.is_empty() {
                report.unchanged += 1;
                continue;
            }
        }

        let mut doc_changed = false;
        let child_links: Option<Vec<PageLinkInput>> = if chunks.len() > 1 {
            Some(
                chunks[1..]
                    .iter()
                    .map(|c| PageLinkInput {
                        link_kind: LinkKind::Page,
                        relation: LinkRelation::Child,
                        target_project_id: Some(project_id.to_string()),
                        target_slug: Some(c.slug.clone()),
                        target_ref: None,
                        label: Some(c.title.clone()),
                    })
                    .collect(),
            )
        } else {
            None
        };
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let outcome = store.upsert_page(UpsertPage {
                project_id: project_id.to_string(),
                slug: chunk.slug,
                parent_slug: chunk.parent_slug,
                kind: PageKind::Architecture,
                title: chunk.title,
                body: chunk.body,
                source: PageSource::Bootstrap,
                source_ref: Some(doc.rel_path.clone()),
                actor_id: Some("system:bootstrap".to_string()),
                actor_role: Some(AuthorRole::System),
                links: if idx == 0 { child_links.clone() } else { None },
            })?;
            if !outcome.unchanged {
                doc_changed = true;
                report.pages.push(outcome.page);
            }
            report.evicted.extend(outcome.evicted);
        }
        let _ = store.prune_stale_children(project_id, &doc.base_slug, &keep_slugs)?;
        if doc_changed {
            report.ingested += 1;
        } else {
            report.unchanged += 1;
        }
    }

    Ok(report)
}

fn bootstrap_project_docs_inner(
    store: &KnowledgeStore,
    project_id: &str,
    project_root: &Path,
    extra_denied_dir: Option<&Path>,
) -> Result<BootstrapReport, KbError> {
    validate_project_id(project_id)?;
    refuse_accounts_path(project_root, extra_denied_dir)?;

    let root_meta = std::fs::symlink_metadata(project_root)?;
    if root_meta.file_type().is_symlink() {
        return Err(KbError::InvalidInput(
            "refusing symlinked project root for knowledge bootstrap".into(),
        ));
    }
    if !root_meta.is_dir() {
        return Err(KbError::InvalidInput(
            "project root for knowledge bootstrap is not a directory".into(),
        ));
    }
    let canon_root = std::fs::canonicalize(project_root)?;
    refuse_accounts_path(&canon_root, extra_denied_dir)?;

    let mut rejected = Vec::new();
    let mut candidates = Vec::new();
    if std::fs::symlink_metadata(canon_root.join(ROOT_DOC_NAME)).is_ok() {
        candidates.push(ROOT_DOC_NAME.to_string());
    }

    let crates_dir = canon_root.join("crates");
    match std::fs::symlink_metadata(&crates_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            rejected.push("crates: refusing symlink directory".to_string());
        }
        Ok(meta) if meta.is_dir() => {
            let mut module_dirs_left = MAX_MODULE_DOC_DIRS;
            for (name, kind) in local_bootstrap_entries(&crates_dir)? {
                if candidates.len() >= MAX_BOOTSTRAP_FILES {
                    break;
                }
                let crate_rel = format!("crates/{name}");
                if kind.is_symlink() {
                    rejected.push(format!("{crate_rel}: refusing symlink directory"));
                    continue;
                }
                if !kind.is_dir() || !valid_bootstrap_dir_name(&name) {
                    continue;
                }

                let crate_path = canon_root.join(&crate_rel);
                let Ok(entries) = local_bootstrap_entries(&crate_path) else {
                    continue;
                };
                collect_local_docs(&crate_rel, &entries, CRATE_DOC_NAMES, &mut candidates);
                if entries.iter().any(|(name, _)| name == "src") {
                    collect_local_module_docs(
                        &canon_root,
                        &format!("{crate_rel}/src"),
                        0,
                        &mut module_dirs_left,
                        &mut candidates,
                        &mut rejected,
                    );
                }
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(KbError::Io(e)),
    }

    let mut extra_scanned = 0usize;
    let mut docs = Vec::new();
    for rel_path in candidates {
        let base_slug = match bootstrap_doc_slug(&rel_path) {
            Ok(slug) => slug,
            Err(err) => {
                extra_scanned += 1;
                rejected.push(format!("{rel_path}: {err}"));
                continue;
            }
        };
        match read_safe_doc(&canon_root, &canon_root.join(&rel_path), extra_denied_dir) {
            Ok(raw_text) => docs.push(BootstrapDocInput {
                base_slug,
                rel_path,
                raw_text,
            }),
            Err(err) => {
                extra_scanned += 1;
                rejected.push(format!("{rel_path}: {err}"));
            }
        }
    }

    ingest_bootstrap_docs(store, project_id, docs, rejected, extra_scanned)
}

fn local_bootstrap_entries(dir: &Path) -> std::io::Result<Vec<(String, std::fs::FileType)>> {
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(std::io::Error::other("not a regular directory"));
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string() {
            entries.push((name, entry.file_type()?));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn collect_local_docs(
    rel_dir: &str,
    entries: &[(String, std::fs::FileType)],
    names: &[&str],
    candidates: &mut Vec<String>,
) {
    for &name in names {
        if candidates.len() >= MAX_BOOTSTRAP_FILES {
            break;
        }
        if entries
            .iter()
            .any(|(entry_name, _)| entry_name.as_str() == name)
        {
            candidates.push(format!("{rel_dir}/{name}"));
        }
    }
}

fn collect_local_module_docs(
    root: &Path,
    rel_dir: &str,
    depth: usize,
    dirs_left: &mut usize,
    candidates: &mut Vec<String>,
    rejected: &mut Vec<String>,
) {
    if *dirs_left == 0 || candidates.len() >= MAX_BOOTSTRAP_FILES {
        return;
    }
    let dir = root.join(rel_dir);
    let Ok(meta) = std::fs::symlink_metadata(&dir) else {
        return;
    };
    if meta.file_type().is_symlink() {
        rejected.push(format!("{rel_dir}: refusing symlink directory"));
        return;
    }
    if !meta.is_dir() {
        return;
    }

    *dirs_left -= 1;
    let Ok(entries) = local_bootstrap_entries(&dir) else {
        return;
    };
    collect_local_docs(rel_dir, &entries, MODULE_DOC_NAMES, candidates);
    if depth == MAX_MODULE_DOC_DEPTH {
        return;
    }
    for (name, kind) in entries {
        if *dirs_left == 0 || candidates.len() >= MAX_BOOTSTRAP_FILES {
            break;
        }
        if !MODULE_DOC_NAMES.contains(&name.as_str())
            && (kind.is_dir() || kind.is_symlink())
            && valid_bootstrap_dir_name(&name)
        {
            collect_local_module_docs(
                root,
                &format!("{rel_dir}/{name}"),
                depth + 1,
                dirs_left,
                candidates,
                rejected,
            );
        }
    }
}

pub(crate) fn valid_bootstrap_dir_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && !name.contains('/')
        && validate_slug(&format!("crates/{}", name.to_ascii_lowercase())).is_ok()
}

pub(crate) fn bootstrap_doc_slug(rel_path: &str) -> Result<String, KbError> {
    let (dir, name) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
    let slug = if name == "ARCHITECTURE.md" {
        // Wiki slugs are lowercase. Give the overview its own slug alongside legacy docs.
        format!("{}/architecture-overview", dir.to_ascii_lowercase())
    } else {
        rel_path
            .strip_suffix(".md")
            .unwrap_or(rel_path)
            .to_ascii_lowercase()
    };
    validate_slug(&slug)?;
    Ok(slug)
}

fn refuse_accounts_path(path: &Path, extra_denied_dir: Option<&Path>) -> Result<(), KbError> {
    if is_account_path(path) {
        return Err(KbError::InvalidInput(
            "refusing to scan accounts credential directory".into(),
        ));
    }
    if let Some(denied) = extra_denied_dir {
        if path.starts_with(denied) {
            return Err(KbError::InvalidInput(
                "refusing to scan protected accounts directory".into(),
            ));
        }
        if let Ok(canon_denied) = std::fs::canonicalize(denied)
            && path.starts_with(&canon_denied)
        {
            return Err(KbError::InvalidInput(
                "refusing to scan protected accounts directory".into(),
            ));
        }
    }
    Ok(())
}

pub fn crate_doc_slug(crate_name: &str) -> Result<String, KbError> {
    bootstrap_doc_slug(&format!("crates/{crate_name}/architecture.md"))
}

fn read_safe_doc(
    canon_root: &Path,
    file_path: &Path,
    extra_denied_dir: Option<&Path>,
) -> Result<String, KbError> {
    refuse_accounts_path(file_path, extra_denied_dir)?;

    let meta = std::fs::symlink_metadata(file_path)?;
    if meta.file_type().is_symlink() {
        return Err(KbError::InvalidInput(
            "refusing symlinked architecture doc".into(),
        ));
    }
    if !meta.file_type().is_file() {
        return Err(KbError::InvalidInput(
            "architecture doc is not a regular file".into(),
        ));
    }

    let canon_file = std::fs::canonicalize(file_path)?;
    if !canon_file.starts_with(canon_root) {
        return Err(KbError::InvalidInput(
            "architecture doc escapes project root".into(),
        ));
    }
    refuse_accounts_path(&canon_file, extra_denied_dir)?;

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(file_path)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Err(KbError::InvalidInput(
            "opened architecture doc is not a regular file".into(),
        ));
    }
    if fmeta.len() > MAX_BOOTSTRAP_FILE_BYTES {
        return Err(KbError::InvalidInput(format!(
            "architecture doc exceeds max size ({} > {} bytes)",
            fmeta.len(),
            MAX_BOOTSTRAP_FILE_BYTES
        )));
    }

    let cap = usize::try_from(fmeta.len()).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(MAX_BOOTSTRAP_FILE_BYTES + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_BOOTSTRAP_FILE_BYTES {
        return Err(KbError::InvalidInput(format!(
            "architecture doc exceeds max size ({MAX_BOOTSTRAP_FILE_BYTES} bytes)"
        )));
    }

    String::from_utf8(buf)
        .map_err(|_| KbError::InvalidInput("architecture doc is not valid UTF-8".into()))
}

fn extract_heading_title(markdown: &str) -> Option<String> {
    for line in markdown.lines().take(20) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let title = sanitize_title(rest);
            if !title.is_empty() {
                return Some(title);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_architecture_docs_and_skips_unchanged_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("crates/server")).unwrap();
        std::fs::write(
            root.join("architecture.md"),
            "# Root Architecture\n\nTop-level overview.\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/server/architecture.md"),
            "# Server Crate\n\nHandles fleet and admin APIs.\n",
        )
        .unwrap();

        let store = KnowledgeStore::open_in_memory().unwrap();
        let first = bootstrap_project_docs(&store, "mini_harness", &root).unwrap();
        assert_eq!(first.scanned, 2);
        assert_eq!(first.ingested, 2);
        assert_eq!(first.unchanged, 0);
        assert!(first.rejected.is_empty());

        let page = store
            .get_page("mini_harness", "crates/server/architecture")
            .unwrap()
            .unwrap();
        assert_eq!(page.title, "Server Crate");
        assert_eq!(page.kind, PageKind::Architecture);
        assert_eq!(page.source, PageSource::Bootstrap);
        assert_eq!(page.added_by, "system:bootstrap");
        assert_eq!(page.author_role, AuthorRole::System);

        // Second pass skips unchanged files via SHA-256.
        let second = bootstrap_project_docs(&store, "mini_harness", &root).unwrap();
        assert_eq!(second.scanned, 2);
        assert_eq!(second.ingested, 0);
        assert_eq!(second.unchanged, 2);
    }

    #[test]
    fn scans_crate_overview_api_and_modules_to_the_depth_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("crates/server/src/a/b/c/d/e")).unwrap();
        let fixtures = [
            (
                "crates/server/ARCHITECTURE.md",
                "crates/server/architecture-overview",
                "# Server Overview\n",
            ),
            (
                "crates/server/API.md",
                "crates/server/api",
                "<!-- synced_at: deadbeef -->\n# Server API\n",
            ),
            (
                "crates/server/src/a/b/c/d/ARCH.md",
                "crates/server/src/a/b/c/d/arch",
                "# Nested Module\n",
            ),
            (
                "crates/server/src/a/b/c/d/API.md",
                "crates/server/src/a/b/c/d/api",
                "# Nested Module API\n",
            ),
        ];
        for (path, _, content) in fixtures {
            std::fs::write(root.join(path), content).unwrap();
        }
        for name in MODULE_DOC_NAMES {
            std::fs::write(
                root.join("crates/server/src/a/b/c/d/e").join(name),
                "# Beyond Depth Limit\n",
            )
            .unwrap();
        }

        let store = KnowledgeStore::open_in_memory().unwrap();
        let report = bootstrap_project_docs(&store, "proj-docs", root).unwrap();
        assert_eq!(report.scanned, fixtures.len());
        assert_eq!(report.ingested, fixtures.len());
        assert!(report.rejected.is_empty());
        for (path, slug, content) in fixtures {
            let page = store.get_page("proj-docs", slug).unwrap().unwrap();
            assert_eq!(page.source_ref.as_deref(), Some(path));
            assert_eq!(page.body.trim_end(), content.trim_end());
        }
        let page = store
            .get_page("proj-docs", "crates/server/api")
            .unwrap()
            .unwrap();
        assert_eq!(page.title, "Server API");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_and_accounts_dir() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret_file = outside.path().join("secret.md");
        std::fs::write(&secret_file, "# Secret\nNEVER_READ_THIS_CONTENT\n").unwrap();

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("crates/ok")).unwrap();
        std::fs::create_dir_all(root.join("crates/evil/src/module")).unwrap();
        std::fs::write(root.join("crates/ok/architecture.md"), "# OK\nSafe doc.\n").unwrap();
        std::fs::write(outside.path().join("ARCH.md"), "# Outside Module\n").unwrap();
        symlink(&secret_file, root.join("crates/evil/API.md")).unwrap();
        symlink(&secret_file, root.join("crates/evil/src/module/ARCH.md")).unwrap();
        symlink(&secret_file, root.join("crates/evil/src/module/API.md")).unwrap();
        symlink(outside.path(), root.join("crates/evil/src/linked")).unwrap();
        symlink(outside.path(), root.join("crates/ok/src")).unwrap();
        symlink(&secret_file, root.join("architecture.md")).unwrap();
        symlink(&secret_file, root.join("crates/evil/architecture.md")).unwrap();
        symlink(outside.path(), root.join("crates/linked_dir")).unwrap();

        let store = KnowledgeStore::open_in_memory().unwrap();
        let report = bootstrap_project_docs(&store, "proj-sym", &root).unwrap();
        assert_eq!(report.ingested, 1);
        assert_eq!(report.rejected.len(), 8);
        for path in [
            "crates/evil/API.md",
            "crates/evil/src/module/ARCH.md",
            "crates/evil/src/module/API.md",
            "crates/evil/src/linked",
            "crates/ok/src",
        ] {
            assert!(
                report.rejected.iter().any(|reason| {
                    reason.starts_with(&format!("{path}:")) && reason.contains("symlink")
                }),
                "{path}: {:?}",
                report.rejected
            );
        }
        assert!(
            store
                .get_page("proj-sym", "architecture")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_page("proj-sym", "crates/evil/architecture")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .search("NEVER_READ_THIS_CONTENT", Some("proj-sym"), 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .get_page("proj-sym", "crates/ok/architecture")
                .unwrap()
                .is_some()
        );

        // Hard-refuses protected accounts directory.
        let accounts = dir.path().join("accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        std::fs::write(accounts.join("architecture.md"), "# Should Never Scan\n").unwrap();
        let err = bootstrap_project_docs_inner(&store, "proj-acc", &accounts, Some(&accounts))
            .unwrap_err();
        assert!(matches!(err, KbError::InvalidInput(_)));
    }

    #[test]
    fn rejects_oversized_non_regular_and_non_utf8_docs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("crates/server/src/telegram")).unwrap();
        let oversized = vec![b'a'; MAX_BOOTSTRAP_FILE_BYTES as usize + 1];
        std::fs::write(root.join("architecture.md"), &oversized).unwrap();
        std::fs::write(root.join("crates/server/API.md"), oversized).unwrap();
        std::fs::create_dir(root.join("crates/server/ARCHITECTURE.md")).unwrap();
        std::fs::write(root.join("crates/server/src/telegram/ARCH.md"), [0xff]).unwrap();

        let store = KnowledgeStore::open_in_memory().unwrap();
        let report = bootstrap_project_docs(&store, "proj-big", root).unwrap();
        assert_eq!(report.scanned, 4);
        assert_eq!(report.ingested, 0);
        assert_eq!(report.rejected.len(), 4);
        for (path, error) in [
            ("architecture.md", "exceeds max size"),
            ("crates/server/API.md", "exceeds max size"),
            ("crates/server/ARCHITECTURE.md", "not a regular file"),
            ("crates/server/src/telegram/ARCH.md", "not valid UTF-8"),
        ] {
            assert!(
                report.rejected.iter().any(|reason| {
                    reason.starts_with(&format!("{path}:")) && reason.contains(error)
                }),
                "{path}: {:?}",
                report.rejected
            );
        }
    }

    #[test]
    fn links_first_chunk_to_continuation_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let mut doc = String::from("# Big Architecture\n\n");
        for i in 1..=12 {
            doc.push_str(&format!("## Section {i}\n\n"));
            doc.push_str(&"Detailed architecture notes for section.\n".repeat(60));
        }
        std::fs::write(root.join("architecture.md"), doc).unwrap();

        let store = KnowledgeStore::open_in_memory().unwrap();
        let report = bootstrap_project_docs(&store, "proj-chunk", &root).unwrap();
        assert_eq!(report.ingested, 1);
        assert!(report.pages.len() >= 2);

        let links = store.get_page_links("proj-chunk", "architecture").unwrap();
        assert_eq!(links.children.len(), report.pages.len() - 1);
        assert!(
            links
                .outgoing
                .iter()
                .any(|l| l.relation == LinkRelation::Child
                    && l.target_slug.as_deref() == Some("architecture/p2")
                    && l.target_exists == Some(true))
        );
    }
}
