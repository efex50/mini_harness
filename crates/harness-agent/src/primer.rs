//! Project primer (C15): a deterministic, byte-for-byte stable project summary that is prepended
//! to every subagent prompt so all of them share a long provider-cacheable prefix.
//!
//! Determinism rules: LF only, no trailing whitespace, one final newline, bytewise sorted paths,
//! no timestamps / absolute paths / VCS state.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::tools::WorkspaceGuard;
use crate::tools::edit::write_atomic;
use crate::tools::ignore::IgnoreMatcher;

pub const PRIMER_REL_PATH: &str = ".mini_harness/primer.md";
const PRIMER_DIR: &str = ".mini_harness";
const GENERATOR_VERSION: &str = "1";
const HEADER_PREFIX: &str = "<!-- mini_harness primer v1 src=sha256:";

const LAYOUT_DEPTH: usize = 3;
const LAYOUT_MAX_ENTRIES: usize = 400;
const FILE_MAX_BYTES: usize = 8 * 1024;
const TOTAL_FILES_MAX_BYTES: usize = 32 * 1024;

/// Source files embedded in the primer, in output order.
const SOURCE_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "CONTRIBUTING.md",
    "Cargo.toml",
    "GEMINI.md",
    "README.md",
    "go.mod",
    "graphify-out/GRAPH_REPORT.md",
    "package.json",
    "pyproject.toml",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Primer {
    pub text: String,
    /// Hex sha256 over the generator version and all sources.
    pub hash: String,
    /// True when this call (re)wrote the primer file.
    pub regenerated: bool,
}

struct Sources {
    layout: Vec<String>,
    files: Vec<(&'static str, String)>,
}

fn normalize(text: &str) -> String {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(unified.len());
    for line in unified.lines() {
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.truncate(out.trim_end_matches('\n').len());
    out.push('\n');
    out
}

fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .iter()
        .fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Reads a source file; symlinks (which could point outside the workspace) are skipped.
fn read_source(root: &Path, rel: &str) -> Option<String> {
    let mut path = root.to_path_buf();
    for part in rel.split('/') {
        path.push(part);
        if std::fs::symlink_metadata(&path)
            .ok()?
            .file_type()
            .is_symlink()
        {
            return None;
        }
    }
    let bytes = std::fs::read(&path).ok()?;
    Some(normalize(&String::from_utf8_lossy(&bytes)))
}

/// Sorted relative paths (directories end in `/`), honouring the workspace ignore rules.
/// Dot entries (including `.mini_harness` itself) and symlinks are left out.
fn layout(root: &Path) -> Result<Vec<String>> {
    let ignore = IgnoreMatcher::from_root(root, true);
    let mut out = Vec::new();
    walk(root, &ignore, Path::new(""), 1, &mut out)?;
    out.sort();
    out.truncate(LAYOUT_MAX_ENTRIES);
    Ok(out)
}

fn walk(
    root: &Path,
    ignore: &IgnoreMatcher,
    rel: &Path,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<()> {
    let mut entries: Vec<(String, std::fs::FileType)> = std::fs::read_dir(root.join(rel))?
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.file_type().ok()?)))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, ft) in entries {
        let child = rel.join(&name);
        if name.starts_with('.') || ft.is_symlink() || ignore.is_ignored(&child, ft.is_dir()) {
            continue;
        }
        let shown = child.to_string_lossy().replace('\\', "/");
        if ft.is_dir() {
            out.push(format!("{shown}/"));
            if depth < LAYOUT_DEPTH && out.len() < LAYOUT_MAX_ENTRIES * 4 {
                // An unreadable sub-directory only loses its own listing.
                let _ = walk(root, ignore, &child, depth + 1, out);
            }
        } else {
            out.push(shown);
        }
    }
    Ok(())
}

fn collect_sources(root: &Path) -> Result<Sources> {
    Ok(Sources {
        layout: layout(root)?,
        files: SOURCE_FILES
            .iter()
            .filter_map(|rel| Some((*rel, read_source(root, rel)?)))
            .collect(),
    })
}

fn source_hash(src: &Sources) -> String {
    let mut buf = format!("v{GENERATOR_VERSION}\n");
    for entry in &src.layout {
        let _ = writeln!(buf, "L {entry}");
    }
    for (rel, content) in &src.files {
        let _ = writeln!(buf, "F {rel} {}", sha256_hex(content.as_bytes()));
    }
    sha256_hex(buf.as_bytes())
}

fn render(src: &Sources, hash: &str) -> String {
    let mut out = format!("{HEADER_PREFIX}{hash} -->\n# Project primer\n\n## Layout\n\n");
    for entry in &src.layout {
        out.push_str(entry);
        out.push('\n');
    }
    let mut budget = TOTAL_FILES_MAX_BYTES;
    for (rel, content) in &src.files {
        let mut end = content.len().min(FILE_MAX_BYTES).min(budget);
        while !content.is_char_boundary(end) {
            end -= 1;
        }
        let _ = write!(out, "\n## {rel}\n\n{}", &content[..end]);
        if end < content.len() {
            out.push_str("\n[truncated; read the file for the rest]\n");
        }
        budget -= end;
    }
    normalize(&out)
}

/// Workspace has something worth priming: at least one known manifest or convention file.
pub fn has_sources(root: &Path) -> bool {
    SOURCE_FILES
        .iter()
        .any(|rel| read_source(root, rel).is_some())
}

pub fn primer_path(root: &Path) -> PathBuf {
    root.join(PRIMER_REL_PATH)
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Returns the current primer, regenerating the file when the source hash changed or `force`.
pub fn ensure(root: &Path, force: bool) -> Result<Primer> {
    let root = std::fs::canonicalize(root).context("failed to resolve primer root")?;
    let dir = root.join(PRIMER_DIR);
    let path = primer_path(&root);
    if is_symlink(&dir) || is_symlink(&path) {
        bail!("refusing to use a symlinked {PRIMER_REL_PATH}");
    }
    let sources = collect_sources(&root)?;
    let hash = source_hash(&sources);
    if !force
        && let Ok(existing) = std::fs::read_to_string(&path)
        && existing.starts_with(&format!("{HEADER_PREFIX}{hash} -->\n"))
    {
        return Ok(Primer {
            text: existing,
            hash,
            regenerated: false,
        });
    }
    let text = render(&sources, &hash);
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {PRIMER_DIR}"))?;
    let guard = WorkspaceGuard::new(root, false)?;
    let ignore = dir.join(".gitignore");
    if std::fs::symlink_metadata(&ignore).is_err() {
        write_atomic(
            &guard,
            &format!("{PRIMER_DIR}/.gitignore"),
            ".gitignore\nprimer.md\n",
        )?;
    }
    write_atomic(&guard, PRIMER_REL_PATH, &text)?;
    Ok(Primer {
        text,
        hash,
        regenerated: true,
    })
}

/// Primer to prepend to subagent prompts, or `None` when disabled or there is nothing to prime.
/// Failures are non-fatal: a primer is only an optimization.
pub fn for_prompt(root: &Path, enabled: bool) -> Option<Primer> {
    if !enabled || !(primer_path(root).is_file() || has_sources(root)) {
        return None;
    }
    ensure(root, false).ok()
}

/// The exact block placed in front of the role/task text.
pub fn prompt_block(primer: &Primer) -> String {
    format!("{}\n", primer.text)
}

/// Implements `/primer [refresh|show|off|on]` and `subagent(action="primer")`.
pub fn command(root: &Path, arg: &str) -> Result<String> {
    let set_enabled = |on: bool| -> Result<String> {
        let mut settings = crate::settings::load_settings();
        settings.primer_enabled = Some(on);
        crate::settings::save_settings(&settings)?;
        Ok(format!("primer {}", if on { "on" } else { "off" }))
    };
    let describe = |p: &Primer| {
        format!(
            "{PRIMER_REL_PATH}: {} bytes, src=sha256:{}{}",
            p.text.len(),
            p.hash,
            if p.regenerated { " (regenerated)" } else { "" }
        )
    };
    match arg.trim().to_ascii_lowercase().as_str() {
        "" | "status" => {
            let enabled = crate::settings::load_settings().primer_enabled();
            let state = if primer_path(root).is_file() {
                "file present"
            } else {
                "not generated yet"
            };
            Ok(format!(
                "primer {} · {state} ({PRIMER_REL_PATH})",
                if enabled { "on" } else { "off" }
            ))
        }
        "refresh" => Ok(describe(&ensure(root, true)?)),
        "show" => {
            let p = ensure(root, false)?;
            Ok(format!("{}\n\n{}", describe(&p), p.text))
        }
        "on" => set_enabled(true),
        "off" => set_enabled(false),
        _ => bail!("Usage: /primer [refresh|show|off|on]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\r\nname = \"x\"  \r\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("README.md"), "# X\n").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("target/junk"), "").unwrap();
        dir
    }

    #[test]
    fn two_generations_are_byte_identical_and_normalized() {
        let dir = fixture();
        let first = ensure(dir.path(), false).unwrap();
        assert!(first.regenerated);
        let forced = ensure(dir.path(), true).unwrap();
        assert_eq!(first.text, forced.text);
        assert_eq!(first.hash, forced.hash);
        let cached = ensure(dir.path(), false).unwrap();
        assert!(!cached.regenerated);
        assert_eq!(cached.text, first.text);

        assert!(
            first
                .text
                .starts_with(&format!("{HEADER_PREFIX}{} -->\n", first.hash))
        );
        assert!(!first.text.contains('\r'));
        assert!(first.text.lines().all(|l| l == l.trim_end()));
        assert!(first.text.ends_with('\n') && !first.text.ends_with("\n\n"));
        let a = first.text.find("src/a.rs").unwrap();
        assert!(a < first.text.find("src/b.rs").unwrap());
        assert!(!first.text.contains("target/"));
        assert!(!first.text.contains(&*dir.path().to_string_lossy()));
    }

    #[test]
    fn source_change_invalidates() {
        let dir = fixture();
        let first = ensure(dir.path(), false).unwrap();
        std::fs::write(dir.path().join("README.md"), "# Y\n").unwrap();
        let second = ensure(dir.path(), false).unwrap();
        assert!(second.regenerated);
        assert_ne!(first.hash, second.hash);
        std::fs::write(dir.path().join("src/c.rs"), "").unwrap();
        assert_ne!(ensure(dir.path(), false).unwrap().hash, second.hash);
    }

    #[test]
    fn empty_workspace_or_disabled_has_no_primer() {
        let empty = tempfile::tempdir().unwrap();
        assert!(for_prompt(empty.path(), true).is_none());
        assert!(!empty.path().join(PRIMER_DIR).exists());
        assert!(for_prompt(fixture().path(), false).is_none());
    }
}
