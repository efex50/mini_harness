use std::path::Path;

use anyhow::Context;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::WorkspaceGuard;
use super::ignore::IgnoreMatcher;

const OMITTED_COUNT_CAP: usize = 10_000;

#[derive(Debug, Clone, Default, clap::Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LsArgs {
    /// Directory or single file path relative to the workspace root (default '.'); passing a file returns 1 entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Maximum directory traversal depth (1..=4, default 1).
    #[arg(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 4))]
    pub depth: Option<usize>,
    /// Include dotfiles and dot-directories (default false; ignored paths like .git remain excluded unless respect_ignore=false).
    #[arg(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_hidden: Option<bool>,
    /// Maximum entries to return (1..=2000, default 200).
    #[arg(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 2000))]
    pub max_entries: Option<usize>,
    /// Respect .gitignore and default ignored directories (.git, target, node_modules, __pycache__, .venv, .hg, .svn) (default true).
    #[arg(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub respect_ignore: Option<bool>,
}

struct DirChild {
    name: String,
    path: std::path::PathBuf,
    is_dir: bool,
    is_symlink: bool,
    size: u64,
}

pub fn run_ls(guard: &WorkspaceGuard, args: LsArgs) -> anyhow::Result<String> {
    let raw = args
        .path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(".");
    let max_depth = args.depth.unwrap_or(1).clamp(1, 4);
    let show_hidden = args.show_hidden.unwrap_or(false);
    let max_entries = args.max_entries.unwrap_or(200).clamp(1, 2000);
    let respect_ignore = args.respect_ignore.unwrap_or(true);

    let root_target = guard.resolve_existing(raw)?;
    let meta = std::fs::symlink_metadata(&root_target)
        .with_context(|| format!("failed to stat {}", root_target.display()))?;

    if !meta.is_dir() {
        let rel = guard.display_rel(&root_target);
        if meta.file_type().is_symlink() {
            return Ok(format!("l  {rel}"));
        }
        return Ok(format!("f  {}B  {rel}", meta.len()));
    }

    let matcher = IgnoreMatcher::from_root(guard.root(), respect_ignore);
    let mut lines: Vec<String> = Vec::new();
    let mut omitted: usize = 0;

    walk_dir(
        guard,
        &matcher,
        &root_target,
        1,
        max_depth,
        show_hidden,
        max_entries,
        &mut lines,
        &mut omitted,
    )?;

    if lines.is_empty() {
        return Ok(format!(
            "(empty directory: {})",
            guard.display_rel(&root_target)
        ));
    }

    if omitted > 0 {
        let omitted_str = if omitted >= OMITTED_COUNT_CAP {
            format!("{OMITTED_COUNT_CAP}+")
        } else {
            omitted.to_string()
        };
        lines.push(format!(
            "... (truncated at {max_entries} entries; {omitted_str} more omitted)"
        ));
    }

    Ok(lines.join("\n"))
}

#[allow(clippy::too_many_arguments)]
fn walk_dir(
    guard: &WorkspaceGuard,
    matcher: &IgnoreMatcher,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    show_hidden: bool,
    max_entries: usize,
    lines: &mut Vec<String>,
    omitted: &mut usize,
) -> anyhow::Result<()> {
    if *omitted >= OMITTED_COUNT_CAP {
        return Ok(());
    }

    let read_dir =
        std::fs::read_dir(dir).with_context(|| format!("failed to read dir {}", dir.display()))?;

    let mut children: Vec<DirChild> = Vec::new();
    for entry_res in read_dir {
        let entry =
            entry_res.with_context(|| format!("error reading entry in {}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let ft = entry
            .file_type()
            .with_context(|| format!("failed to get file type for {}", entry.path().display()))?;
        let is_symlink = ft.is_symlink();
        let is_dir = !is_symlink && ft.is_dir();

        let path = entry.path();
        // Never list or descend into the account store or telegram state (symlinks are shown, not followed).
        if crate::paths::is_account_path(&path) || crate::paths::is_telegram_path(&path) {
            continue;
        }
        let rel_for_ignore = path
            .strip_prefix(guard.root())
            .unwrap_or_else(|_| Path::new(&name));
        if matcher.is_ignored(rel_for_ignore, is_dir) {
            continue;
        }

        let size = if !is_symlink && ft.is_file() {
            entry.metadata().map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        children.push(DirChild {
            name,
            path,
            is_dir,
            is_symlink,
            size,
        });
    }

    children.sort_by(|a, b| {
        (!a.is_dir)
            .cmp(&(!b.is_dir))
            .then_with(|| a.name.cmp(&b.name))
    });

    let indent = "  ".repeat(depth.saturating_sub(1));

    for child in children {
        if *omitted >= OMITTED_COUNT_CAP {
            break;
        }

        if lines.len() >= max_entries {
            *omitted += 1;
            if child.is_dir && depth < max_depth && *omitted < OMITTED_COUNT_CAP {
                walk_dir(
                    guard,
                    matcher,
                    &child.path,
                    depth + 1,
                    max_depth,
                    show_hidden,
                    max_entries,
                    lines,
                    omitted,
                )?;
            }
            continue;
        }

        let rel = guard.display_rel(&child.path);
        if child.is_symlink {
            lines.push(format!("{indent}l  {rel}"));
        } else if child.is_dir {
            lines.push(format!("{indent}d  {rel}/"));
            if depth < max_depth {
                walk_dir(
                    guard,
                    matcher,
                    &child.path,
                    depth + 1,
                    max_depth,
                    show_hidden,
                    max_entries,
                    lines,
                    omitted,
                )?;
            }
        } else {
            lines.push(format!("{indent}f  {}B  {rel}", child.size));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ls_sorts_dirs_first_respects_hidden_depth_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("alpha/nested")).unwrap();
        std::fs::write(root.join("alpha/nested/deep.txt"), "deep").unwrap();
        std::fs::write(root.join("beta.txt"), "hello").unwrap();
        std::fs::write(root.join(".hidden"), "secret").unwrap();

        let guard = WorkspaceGuard::new(root.to_path_buf(), false).unwrap();

        let out = run_ls(&guard, LsArgs::default()).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["d  alpha/", "f  5B  beta.txt"]);

        let out_hidden = run_ls(
            &guard,
            LsArgs {
                show_hidden: Some(true),
                depth: Some(3),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out_hidden.contains(".hidden"));
        assert!(out_hidden.contains("alpha/nested/deep.txt"));
        // Verify tree indentation order: alpha/ -> alpha/nested/ -> alpha/nested/deep.txt -> .hidden -> beta.txt
        let hidden_lines: Vec<&str> = out_hidden.lines().collect();
        assert_eq!(
            hidden_lines,
            vec![
                "d  alpha/",
                "  d  alpha/nested/",
                "    f  4B  alpha/nested/deep.txt",
                "f  6B  .hidden",
                "f  5B  beta.txt",
            ]
        );

        let out_trunc = run_ls(
            &guard,
            LsArgs {
                depth: Some(3),
                max_entries: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out_trunc.contains("truncated at 2 entries; 2 more omitted"));
    }

    #[test]
    fn ls_respects_ignore_by_default_even_with_show_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(root.join("__pycache__")).unwrap();
        std::fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
        std::fs::write(root.join("scratch.tmp"), "tmp").unwrap();
        std::fs::write(root.join("keep.txt"), "ok").unwrap();

        let guard = WorkspaceGuard::new(root.to_path_buf(), false).unwrap();

        let out = run_ls(
            &guard,
            LsArgs {
                show_hidden: Some(true),
                depth: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out.contains("keep.txt"));
        assert!(out.contains(".gitignore"));
        assert!(!out.contains(".git/"));
        assert!(!out.contains("target"));
        assert!(!out.contains("node_modules"));
        assert!(!out.contains("__pycache__"));
        assert!(!out.contains("scratch.tmp"));

        let out_unignored = run_ls(
            &guard,
            LsArgs {
                show_hidden: Some(true),
                depth: Some(2),
                respect_ignore: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out_unignored.contains(".git/"));
        assert!(out_unignored.contains("target/"));
        assert!(out_unignored.contains("scratch.tmp"));
    }
}
