//! `mini_harness docs check`: validates the in-repo documentation scheme.
//!
//! Scheme: root `architecture.md`; per crate `crates/<c>/ARCHITECTURE.md` + `API.md`;
//! optional `crates/<c>/src/**/ARCH.md` and `src/**/API.md`. Every scheme doc starts with
//! `<!-- synced_at: <git sha> -->`. Docs are untrusted data and must never contain secrets.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;

/// Soft limit for a crate `ARCHITECTURE.md` (warning above).
const ARCH_SOFT_BYTES: usize = 8 * 1024;
/// Hard limit for a crate `ARCHITECTURE.md` (error above).
const ARCH_HARD_BYTES: usize = 10 * 1024;
/// Knowledge-bank limit for any doc (error above).
const DOC_MAX_BYTES: usize = 256 * 1024;
/// Module `API.md` / `ARCH.md` warning threshold.
const MODULE_WARN_BYTES: usize = 120 * 1024;

const SKIP_DIRS: &[&str] = &["target", "node_modules", ".git"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocIssue {
    /// Path relative to the checked root.
    pub path: PathBuf,
    pub severity: Severity,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct DocsCheckOptions {
    pub root: PathBuf,
    pub check_staleness: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocKind {
    Root,
    CrateArch,
    CrateApi,
    ModArch,
    ModApi,
}

#[derive(Debug, Clone)]
struct Doc {
    /// Absolute (root-joined) path.
    path: PathBuf,
    kind: DocKind,
}

fn issue(path: &Path, severity: Severity, message: impl Into<String>) -> DocIssue {
    DocIssue {
        path: path.to_path_buf(),
        severity,
        message: message.into(),
    }
}

fn rel(root: &Path, p: &Path) -> PathBuf {
    p.strip_prefix(root).unwrap_or(p).to_path_buf()
}

fn is_skipped(name: &str) -> bool {
    SKIP_DIRS.contains(&name)
}

/// Sorted child entries `(name, path, is_dir)`; symlinks are not followed.
fn list_dir(dir: &Path) -> Vec<(String, PathBuf, bool)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(ft) = entry.file_type() else { continue };
        out.push((name, entry.path(), ft.is_dir()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn collect_module_docs(dir: &Path, docs: &mut Vec<Doc>) {
    for (name, path, is_dir) in list_dir(dir) {
        if is_dir {
            if !is_skipped(&name) {
                collect_module_docs(&path, docs);
            }
        } else if name == "ARCH.md" {
            docs.push(Doc {
                path,
                kind: DocKind::ModArch,
            });
        } else if name == "API.md" {
            docs.push(Doc {
                path,
                kind: DocKind::ModApi,
            });
        }
    }
}

/// Discovers scheme docs and structural problems (missing/legacy files).
fn discover(root: &Path, issues: &mut Vec<DocIssue>) -> Vec<Doc> {
    let mut docs = Vec::new();

    let root_arch = root.join("architecture.md");
    if root_arch.is_file() {
        docs.push(Doc {
            path: root_arch,
            kind: DocKind::Root,
        });
    } else {
        issues.push(issue(
            Path::new("architecture.md"),
            Severity::Warning,
            "root architecture.md is missing",
        ));
    }

    let crates_dir = root.join("crates");
    for (name, cdir, is_dir) in list_dir(&crates_dir) {
        if !is_dir || is_skipped(&name) || name.starts_with('.') {
            continue;
        }
        let names: HashSet<String> = list_dir(&cdir).into_iter().map(|e| e.0).collect();
        if names.contains("architecture.md") {
            issues.push(issue(
                &rel(root, &cdir.join("architecture.md")),
                Severity::Error,
                "legacy architecture.md, split it into ARCHITECTURE.md + API.md",
            ));
        }
        if names.contains("ARCHITECTURE.md") {
            docs.push(Doc {
                path: cdir.join("ARCHITECTURE.md"),
                kind: DocKind::CrateArch,
            });
        } else {
            issues.push(issue(
                &rel(root, &cdir),
                Severity::Error,
                "missing ARCHITECTURE.md",
            ));
        }
        if names.contains("API.md") {
            docs.push(Doc {
                path: cdir.join("API.md"),
                kind: DocKind::CrateApi,
            });
        } else {
            issues.push(issue(&rel(root, &cdir), Severity::Error, "missing API.md"));
        }
        collect_module_docs(&cdir.join("src"), &mut docs);
    }
    docs
}

/// Parses the first line `<!-- synced_at: <hex 7-40> -->`; returns the sha.
fn parse_synced_at(text: &str) -> Option<String> {
    let first = text.trim_start_matches('\u{feff}').lines().next()?.trim();
    let inner = first.strip_prefix("<!--")?.strip_suffix("-->")?.trim();
    let sha = inner.strip_prefix("synced_at:")?.trim();
    let ok = (7..=40).contains(&sha.len()) && sha.chars().all(|c| c.is_ascii_hexdigit());
    ok.then(|| sha.to_string())
}

fn is_fence(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```") || t.starts_with("~~~")
}

/// GitHub-style slug of a heading text.
fn slugify(heading: &str) -> String {
    // Reduce `[text](url)` to `text`.
    let mut plain = String::new();
    let mut rest = heading;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        if let Some(close) = after.find("](")
            && let Some(end) = after[close + 2..].find(')')
        {
            plain.push_str(&rest[..open]);
            plain.push_str(&after[..close]);
            rest = &after[close + 2 + end + 1..];
            continue;
        }
        break;
    }
    plain.push_str(rest);

    let mut slug = String::new();
    for c in plain.to_lowercase().chars() {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            slug.push(c);
        } else if c == ' ' {
            slug.push('-');
        }
    }
    slug
}

/// All heading anchors of a markdown text (duplicates get `-1`, `-2`, ...).
fn heading_slugs(text: &str) -> HashSet<String> {
    let mut slugs = HashSet::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut in_fence = false;
    for line in text.lines() {
        if is_fence(line) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let t = line.trim_start();
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if !(1..=6).contains(&hashes) {
            continue;
        }
        let Some(title) = t[hashes..].strip_prefix(' ') else {
            continue;
        };
        let title = title.trim().trim_end_matches('#').trim();
        let base = slugify(title);
        let n = counts.entry(base.clone()).or_insert(0);
        let slug = if *n == 0 { base } else { format!("{base}-{n}") };
        *n += 1;
        slugs.insert(slug);
    }
    slugs
}

/// Replaces inline code spans with spaces so links inside them are ignored.
fn blank_inline_code(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_code = false;
    for c in line.chars() {
        if c == '`' {
            in_code = !in_code;
            out.push(' ');
        } else if in_code {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

/// Markdown link targets `[..](target)` as `(line_number, target)`; skips code.
fn extract_links(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, line) in text.lines().enumerate() {
        if is_fence(line) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let line = blank_inline_code(line);
        let mut rest = line.as_str();
        while let Some(pos) = rest.find("](") {
            let after = &rest[pos + 2..];
            let Some(end) = after.find(')') else { break };
            let inner = after[..end].trim();
            let target = if let Some(stripped) = inner.strip_prefix('<') {
                stripped.split('>').next().unwrap_or("")
            } else {
                inner.split_whitespace().next().unwrap_or("")
            };
            if !target.is_empty() {
                out.push((idx + 1, target.to_string()));
            }
            rest = &after[end + 1..];
        }
    }
    out
}

fn is_tok_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// Length of the run starting at `from` whose bytes satisfy `pred`.
fn run_len(b: &[u8], from: usize, pred: impl Fn(u8) -> bool) -> usize {
    b[from..].iter().take_while(|c| pred(**c)).count()
}

/// True when `line` contains a real credential FORMAT (not a key/value heuristic):
/// `mht_` tokens, Telegram bot tokens, `sk-` keys, GitHub tokens, AWS access key ids,
/// Google API keys, PEM private key headers and JWTs.
fn has_credential(line: &str) -> bool {
    // PEM private key header: `-----BEGIN [A-Z ]*PRIVATE KEY-----`
    for (p, _) in line.match_indices("-----BEGIN ") {
        let after = &line[p + "-----BEGIN ".len()..];
        if let Some(q) = after.find("PRIVATE KEY-----")
            && after[..q]
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c == b' ')
        {
            return true;
        }
    }

    let b = line.as_bytes();
    for i in 0..b.len() {
        let rest = &b[i..];
        let left_ok = i == 0 || !is_tok_byte(b[i - 1]);

        // Telegram bot token: \d{8,10}:[A-Za-z0-9_-]{35}
        if rest[0].is_ascii_digit() && (i == 0 || !b[i - 1].is_ascii_digit()) {
            let n = run_len(b, i, |c| c.is_ascii_digit());
            if n >= 8 && b.get(i + n) == Some(&b':') && run_len(b, i + n + 1, is_tok_byte) >= 35 {
                return true;
            }
        }
        if !left_ok {
            continue;
        }
        // mht_ + >=20 [A-Za-z0-9_-]
        if rest.starts_with(b"mht_") && run_len(b, i + 4, is_tok_byte) >= 20 {
            return true;
        }
        // sk- / sk-ant- / sk-proj- + >=20 chars
        if rest.starts_with(b"sk-") && run_len(b, i + 3, is_tok_byte) >= 20 {
            return true;
        }
        // GitHub: gh[pousr]_[A-Za-z0-9]{30,}
        if rest.len() > 3
            && rest.starts_with(b"gh")
            && b"pousr".contains(&rest[2])
            && rest[3] == b'_'
            && run_len(b, i + 4, |c| c.is_ascii_alphanumeric()) >= 30
        {
            return true;
        }
        // AWS: AKIA[0-9A-Z]{16}
        if rest.starts_with(b"AKIA")
            && run_len(b, i + 4, |c| c.is_ascii_digit() || c.is_ascii_uppercase()) >= 16
        {
            return true;
        }
        // Google: AIza[0-9A-Za-z_-]{35}
        if rest.starts_with(b"AIza") && run_len(b, i + 4, is_tok_byte) >= 35 {
            return true;
        }
        // JWT: eyJ<10+>.<10+>.<10+>
        if rest.starts_with(b"eyJ") {
            let mut pos = i + 3;
            let mut ok = true;
            for part in 0..3 {
                let n = run_len(b, pos, is_tok_byte);
                // The first segment already consumed the `eyJ` prefix.
                if n < 10 {
                    ok = false;
                    break;
                }
                pos += n;
                if part < 2 {
                    if b.get(pos) != Some(&b'.') {
                        ok = false;
                        break;
                    }
                    pos += 1;
                }
            }
            if ok {
                return true;
            }
        }
    }
    false
}

/// Line number encoded as `line N` at the start of an issue message.
fn message_line(msg: &str) -> Option<usize> {
    msg.strip_prefix("line ")?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn is_external(target: &str) -> bool {
    target.starts_with('/') || target.contains("://") || target.starts_with("mailto:")
}

struct Checker<'a> {
    root: &'a Path,
    issues: Vec<DocIssue>,
    slug_cache: HashMap<PathBuf, Option<HashSet<String>>>,
}

impl Checker<'_> {
    fn slugs_of(&mut self, path: &Path) -> Option<&HashSet<String>> {
        self.slug_cache
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                fs::read(path)
                    .ok()
                    .map(|b| heading_slugs(&String::from_utf8_lossy(&b)))
            })
            .as_ref()
    }

    fn push(&mut self, doc: &Doc, severity: Severity, msg: impl Into<String>) {
        self.issues
            .push(issue(&rel(self.root, &doc.path), severity, msg));
    }

    /// Checks one doc; returns its valid `synced_at` sha when present.
    fn check_doc(&mut self, doc: &Doc) -> Option<String> {
        let bytes = match fs::read(&doc.path) {
            Ok(b) => b,
            Err(e) => {
                self.push(doc, Severity::Error, format!("cannot read: {e}"));
                return None;
            }
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();

        // synced_at header
        let sha = parse_synced_at(&text);
        if sha.is_none() {
            self.push(
                doc,
                Severity::Error,
                "first line must be `<!-- synced_at: <git sha> -->` (hex, 7-40 chars)",
            );
        }

        // sizes
        let len = bytes.len();
        if len > DOC_MAX_BYTES {
            self.push(
                doc,
                Severity::Error,
                format!(
                    "{} KiB exceeds the 256 KiB knowledge-bank limit",
                    len.div_ceil(1024)
                ),
            );
        } else if doc.kind == DocKind::CrateArch && len > ARCH_HARD_BYTES {
            self.push(
                doc,
                Severity::Error,
                format!("ARCHITECTURE.md is {len} bytes, hard limit is 10 KiB"),
            );
        } else if doc.kind == DocKind::CrateArch && len > ARCH_SOFT_BYTES {
            self.push(
                doc,
                Severity::Warning,
                format!("ARCHITECTURE.md is {len} bytes, target is <= 8 KiB"),
            );
        } else if matches!(doc.kind, DocKind::ModArch | DocKind::ModApi) && len > MODULE_WARN_BYTES
        {
            self.push(
                doc,
                Severity::Warning,
                format!("{len} bytes exceeds the 120 KiB module doc guideline"),
            );
        }

        self.check_links(doc, &text);
        self.check_secrets(doc, &text);
        sha
    }

    fn check_links(&mut self, doc: &Doc, text: &str) {
        let dir = doc.path.parent().unwrap_or(self.root).to_path_buf();
        for (line, target) in extract_links(text) {
            if is_external(&target) {
                continue;
            }
            let (path_part, anchor) = match target.split_once('#') {
                Some((p, a)) => (p, Some(a)),
                None => (target.as_str(), None),
            };
            let path_part = path_part.split('?').next().unwrap_or("");
            let resolved = if path_part.is_empty() {
                doc.path.clone()
            } else {
                dir.join(path_part)
            };
            if !resolved.exists() {
                self.push(
                    doc,
                    Severity::Error,
                    format!("line {line}: broken link, target not found: {target}"),
                );
                continue;
            }
            let Some(anchor) = anchor.filter(|a| !a.is_empty()) else {
                continue;
            };
            let is_md = resolved.is_file()
                && resolved
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"));
            if !is_md {
                continue;
            }
            let wanted = anchor.to_lowercase();
            let found = self
                .slugs_of(&resolved)
                .is_some_and(|slugs| slugs.contains(&wanted));
            if !found {
                self.push(
                    doc,
                    Severity::Error,
                    format!("line {line}: broken anchor, heading not found: {target}"),
                );
            }
        }
    }

    fn check_secrets(&mut self, doc: &Doc, text: &str) {
        // Never print the matched content, only line numbers.
        for (idx, line) in text.lines().enumerate() {
            if has_credential(line) {
                self.push(
                    doc,
                    Severity::Error,
                    format!("line {}: secret-looking content", idx + 1),
                );
            }
        }
    }
}

/// Owner dirs strictly below `doc_dir` (they carry their own architecture doc).
fn excluded_subdirs(doc_dir: &Path, owner_dirs: &HashSet<PathBuf>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = owner_dirs
        .iter()
        .filter(|d| d.starts_with(doc_dir) && *d != doc_dir)
        .cloned()
        .collect();
    v.sort();
    v
}

fn git_ok(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn check_staleness(
    root: &Path,
    docs: &[(Doc, String)],
    owner_dirs: &HashSet<PathBuf>,
    issues: &mut Vec<DocIssue>,
) {
    if docs.is_empty() {
        return;
    }
    if !git_ok(root, &["rev-parse", "--is-inside-work-tree"]) {
        issues.push(issue(
            Path::new("."),
            Severity::Warning,
            "git unavailable or not a work tree: staleness check skipped",
        ));
        return;
    }
    for (doc, sha) in docs {
        let doc_dir = doc.path.parent().unwrap_or(root);
        let rel_dir = rel(root, doc_dir);
        let dir_spec = if rel_dir.as_os_str().is_empty() {
            ".".to_string()
        } else {
            rel_dir.to_string_lossy().into_owned()
        };
        let mut args: Vec<String> = vec![
            "log".into(),
            "-1".into(),
            "--format=%H".into(),
            format!("{sha}..HEAD"),
            "--".into(),
            dir_spec,
        ];
        for sub in excluded_subdirs(doc_dir, owner_dirs) {
            args.push(format!(":(exclude,literal){}", rel(root, &sub).display()));
        }
        // Editing the docs themselves must not make docs stale.
        for name in ["ARCHITECTURE.md", "API.md", "ARCH.md", "architecture.md"] {
            args.push(format!(":(exclude,glob)**/{name}"));
        }
        let out = Command::new("git").args(&args).current_dir(root).output();
        let doc_rel = rel(root, &doc.path);
        match out {
            Ok(o) if o.status.success() => {
                let commit = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !commit.is_empty() {
                    let short: String = commit.chars().take(12).collect();
                    issues.push(issue(
                        &doc_rel,
                        Severity::Warning,
                        format!("stale since {sha}: covered files changed in {short}"),
                    ));
                }
            }
            Ok(_) => issues.push(issue(
                &doc_rel,
                Severity::Warning,
                format!("cannot resolve synced_at {sha} in git history"),
            )),
            Err(e) => {
                issues.push(issue(
                    Path::new("."),
                    Severity::Warning,
                    format!("git unavailable ({e}): staleness check skipped"),
                ));
                return;
            }
        }
    }
}

pub fn check_docs(opts: &DocsCheckOptions) -> Result<Vec<DocIssue>> {
    let root = opts.root.as_path();
    let mut issues = Vec::new();
    let docs = discover(root, &mut issues);

    let mut checker = Checker {
        root,
        issues: Vec::new(),
        slug_cache: HashMap::new(),
    };
    let mut synced: Vec<(Doc, String)> = Vec::new();
    for doc in &docs {
        if let Some(sha) = checker.check_doc(doc) {
            synced.push((doc.clone(), sha));
        }
    }
    issues.append(&mut checker.issues);

    if opts.check_staleness {
        let owner_dirs: HashSet<PathBuf> = docs
            .iter()
            .filter(|d| {
                matches!(
                    d.kind,
                    DocKind::Root | DocKind::CrateArch | DocKind::ModArch
                )
            })
            .filter_map(|d| d.path.parent().map(Path::to_path_buf))
            .collect();
        check_staleness(root, &synced, &owner_dirs, &mut issues);
    }

    issues.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| message_line(&a.message).cmp(&message_line(&b.message)))
            .then_with(|| a.severity.cmp(&b.severity))
            .then_with(|| a.message.cmp(&b.message))
    });
    issues.dedup();
    Ok(issues)
}

/// Runs the check (with staleness), prints a report and returns the exit code:
/// 0 ok, 1 errors (or warnings when `strict`).
pub fn run_docs_check(root: &Path, strict: bool) -> Result<i32> {
    let issues = check_docs(&DocsCheckOptions {
        root: root.to_path_buf(),
        check_staleness: true,
    })?;
    let errors = issues
        .iter()
        .filter(|i| i.severity == Severity::Error)
        .count();
    let warnings = issues.len() - errors;
    for i in &issues {
        let label = match i.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        println!("{label}: {}: {}", i.path.display(), i.message);
    }
    println!("docs check: {errors} error(s), {warnings} warning(s)");
    Ok(if errors > 0 || (strict && warnings > 0) {
        1
    } else {
        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HDR: &str = "<!-- synced_at: abc1234 -->\n";

    fn write(root: &Path, relp: &str, content: &str) {
        let p = root.join(relp);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn doc(body: &str) -> String {
        format!("{HDR}{body}")
    }

    /// A clean fixture: root doc + one crate with both docs.
    fn fixture() -> tempfile::TempDir {
        let td = tempfile::tempdir().unwrap();
        write(td.path(), "architecture.md", &doc("# Root\n"));
        write(td.path(), "crates/foo/ARCHITECTURE.md", &doc("# Foo\n"));
        write(td.path(), "crates/foo/API.md", &doc("# API\n\n## Thing\n"));
        td
    }

    fn check(root: &Path) -> Vec<DocIssue> {
        check_docs(&DocsCheckOptions {
            root: root.to_path_buf(),
            check_staleness: false,
        })
        .unwrap()
    }

    fn has(issues: &[DocIssue], sev: Severity, path: &str, needle: &str) -> bool {
        issues
            .iter()
            .any(|i| i.severity == sev && i.path == Path::new(path) && i.message.contains(needle))
    }

    #[test]
    fn clean_tree_has_no_issues() {
        let td = fixture();
        assert_eq!(check(td.path()), vec![]);
    }

    #[test]
    fn missing_files_are_errors() {
        let td = fixture();
        fs::create_dir_all(td.path().join("crates/bar")).unwrap();
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Error,
            "crates/bar",
            "missing ARCHITECTURE.md"
        ));
        assert!(has(
            &issues,
            Severity::Error,
            "crates/bar",
            "missing API.md"
        ));
        assert_eq!(issues.len(), 2);
    }

    #[test]
    fn legacy_lowercase_architecture_is_error() {
        let td = fixture();
        write(td.path(), "crates/foo/architecture.md", "# old\n");
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Error,
            "crates/foo/architecture.md",
            "legacy architecture.md, split it"
        ));
    }

    #[test]
    fn bad_synced_at_is_error() {
        let td = fixture();
        write(td.path(), "crates/foo/ARCHITECTURE.md", "# no header\n");
        write(
            td.path(),
            "crates/foo/API.md",
            "<!-- synced_at: xyz -->\n# bad hex\n",
        );
        write(
            td.path(),
            "crates/foo/src/m/ARCH.md",
            "<!-- synced_at: abc12 -->\n# too short\n",
        );
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Error,
            "crates/foo/ARCHITECTURE.md",
            "synced_at"
        ));
        assert!(has(
            &issues,
            Severity::Error,
            "crates/foo/API.md",
            "synced_at"
        ));
        assert!(has(
            &issues,
            Severity::Error,
            "crates/foo/src/m/ARCH.md",
            "synced_at"
        ));
    }

    #[test]
    fn parse_synced_at_forms() {
        assert_eq!(
            parse_synced_at("<!-- synced_at: abcdef0 -->\nx"),
            Some("abcdef0".into())
        );
        assert_eq!(
            parse_synced_at("<!--synced_at:ABCDEF0-->"),
            Some("ABCDEF0".into())
        );
        assert_eq!(
            parse_synced_at("# title\n<!-- synced_at: abcdef0 -->"),
            None
        );
        assert_eq!(
            parse_synced_at(&format!("<!-- synced_at: {} -->", "a".repeat(41))),
            None
        );
        assert_eq!(parse_synced_at(""), None);
    }

    #[test]
    fn size_limits() {
        let td = fixture();
        let pad = |kib: usize| doc(&format!("# T\n{}\n", "x".repeat(kib * 1024)));

        write(td.path(), "crates/foo/ARCHITECTURE.md", &pad(9));
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Warning,
            "crates/foo/ARCHITECTURE.md",
            "8 KiB"
        ));
        assert!(!issues.iter().any(|i| i.severity == Severity::Error));

        write(td.path(), "crates/foo/ARCHITECTURE.md", &pad(11));
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Error,
            "crates/foo/ARCHITECTURE.md",
            "10 KiB"
        ));

        write(td.path(), "crates/foo/ARCHITECTURE.md", &doc("# ok\n"));
        write(td.path(), "crates/foo/API.md", &pad(257));
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Error,
            "crates/foo/API.md",
            "256 KiB"
        ));

        write(td.path(), "crates/foo/API.md", &doc("# ok\n"));
        write(td.path(), "crates/foo/src/m/API.md", &pad(121));
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Warning,
            "crates/foo/src/m/API.md",
            "120 KiB"
        ));
        assert!(!issues.iter().any(|i| i.severity == Severity::Error));
    }

    #[test]
    fn broken_links_and_anchors() {
        let td = fixture();
        write(
            td.path(),
            "crates/foo/ARCHITECTURE.md",
            &doc("# Foo\n\n## Local Heading\n\n\
                 [ok](API.md) [ok anchor](API.md#thing) [self](#local-heading)\n\
                 [web](https://example.com/x.md#nope) [abs](/etc/passwd)\n\
                 [missing](nope.md)\n\
                 [bad anchor](API.md#absent)\n\
                 [bad self](#nothing-here)\n\
                 `[in code](ghost.md)`\n\
                 ```\n[fenced](ghost2.md)\n```\n"),
        );
        let issues = check(td.path());
        let p = "crates/foo/ARCHITECTURE.md";
        assert!(has(
            &issues,
            Severity::Error,
            p,
            "target not found: nope.md"
        ));
        assert!(has(
            &issues,
            Severity::Error,
            p,
            "heading not found: API.md#absent"
        ));
        assert!(has(
            &issues,
            Severity::Error,
            p,
            "heading not found: #nothing-here"
        ));
        assert_eq!(issues.len(), 3, "{issues:?}");
    }

    #[test]
    fn duplicate_headings_get_numbered_slugs() {
        let slugs = heading_slugs("# A b\n## A b\n```\n# fenced\n```\n## C++ & D_e\n");
        assert!(slugs.contains("a-b"));
        assert!(slugs.contains("a-b-1"));
        assert!(slugs.contains("c--d_e"));
        assert!(!slugs.contains("fenced"));
    }

    #[test]
    fn secrets_are_reported_by_line_only() {
        let td = fixture();
        let secret = format!("{}{}", "mht_", "abcdefghijklmnopqrstuvwx");
        write(
            td.path(),
            "crates/foo/API.md",
            &doc(&format!("# API\n\nleaked {secret} here\n")),
        );
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Error,
            "crates/foo/API.md",
            "line 4: secret"
        ));
        assert!(issues.iter().all(|i| !i.message.contains(&secret)));
    }

    #[test]
    fn normal_api_docs_are_not_secrets() {
        let td = fixture();
        write(
            td.path(),
            "crates/foo/API.md",
            &doc(
                "# API\n\n```rust\npub token: Option<String>,\npub tokens_in: u64,\npub api_key: String,\n```\npassword: none, task-management-with-long-hyphenated-name\n",
            ),
        );
        assert_eq!(check(td.path()), vec![]);
    }

    #[test]
    fn credential_formats_are_detected() {
        let bot = format!("{}:{}", "123456789", "A".repeat(35));
        assert!(has_credential(&format!("token {bot} x")));
        assert!(has_credential(&format!("{}{}", "mht_", "a1_-".repeat(5))));
        assert!(has_credential(&format!("k=sk-ant-{}", "x".repeat(24))));
        assert!(has_credential(&format!("{}{}", "ghp_", "A1".repeat(15))));
        assert!(has_credential(&format!("{}{}", "AKIA", "A1".repeat(8))));
        assert!(has_credential(&format!("{}{}", "AIza", "a".repeat(35))));
        assert!(has_credential(&format!(
            "-----BEGIN RSA {}-----",
            "PRIVATE KEY"
        )));
        assert!(has_credential(&format!(
            "-----BEGIN {}-----",
            "PRIVATE KEY"
        )));
        assert!(has_credential(&format!(
            "eyJ{}.{}.{}",
            "a".repeat(10),
            "b".repeat(10),
            "c".repeat(10)
        )));
        // Too short / wrong shape.
        assert!(!has_credential("mht_short"));
        assert!(!has_credential("pub token: Option<String>,"));
        assert!(!has_credential("12345678:short"));
        assert!(!has_credential("-----BEGIN CERTIFICATE-----"));
    }

    #[test]
    fn bot_token_in_doc_is_reported_by_line_only() {
        let td = fixture();
        let secret = format!("{}:{}", "123456789", "B".repeat(35));
        write(
            td.path(),
            "crates/foo/API.md",
            &doc(&format!("# API\n\nbot {secret}\n")),
        );
        let issues = check(td.path());
        assert!(has(
            &issues,
            Severity::Error,
            "crates/foo/API.md",
            "line 4: secret"
        ));
        assert!(issues.iter().all(|i| !i.message.contains(&secret)));
    }

    #[test]
    fn issues_sort_by_numeric_line() {
        let td = fixture();
        let secret = format!("{}{}", "mht_", "abcdefghijklmnopqrstuvwx");
        let mut body = String::from("# API\n");
        for n in 3..=12 {
            body.push_str(&if n == 3 || n == 12 {
                format!("{secret}\n")
            } else {
                "x\n".to_string()
            });
        }
        write(td.path(), "crates/foo/API.md", &doc(&body));
        let issues = check(td.path());
        let lines: Vec<usize> = issues
            .iter()
            .filter_map(|i| message_line(&i.message))
            .collect();
        assert_eq!(lines, vec![3, 12]);
    }

    #[test]
    fn owner_dirs_are_excluded_from_parent_coverage() {
        let root = Path::new("/r");
        let owners: HashSet<PathBuf> = [
            "/r",
            "/r/crates/foo",
            "/r/crates/foo/src/m",
            "/r/crates/bar",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(
            excluded_subdirs(Path::new("/r/crates/foo"), &owners),
            vec![PathBuf::from("/r/crates/foo/src/m")]
        );
        assert_eq!(
            excluded_subdirs(Path::new("/r/crates/foo/src/m"), &owners),
            Vec::<PathBuf>::new()
        );
        assert_eq!(excluded_subdirs(root, &owners).len(), 3);
    }

    #[test]
    fn exit_codes() {
        let td = fixture();
        // No git history for `abc1234` in a temp dir => at most warnings.
        assert_eq!(run_docs_check(td.path(), false).unwrap(), 0);
        fs::create_dir_all(td.path().join("crates/bar")).unwrap();
        assert_eq!(run_docs_check(td.path(), false).unwrap(), 1);
    }
}
