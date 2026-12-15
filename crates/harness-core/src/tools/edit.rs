use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::WorkspaceGuard;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const DIFF_CONTEXT_LINES: usize = 2;
const DIFF_PREVIEW_MAX_LINES: usize = 40;
const DIFF_LCS_CELL_LIMIT: usize = 250_000;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextEdit {
    pub old_text: String,
    pub new_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace_all: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditArgs {
    /// File path to edit or create.
    pub path: String,
    /// Exact existing text to replace (empty when creating with create_if_missing=true or using overwrite/edits).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub old_text: String,
    /// Replacement text (or initial content when creating/overwriting if content is omitted).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub new_text: String,
    /// Replace all occurrences of old_text instead of requiring a unique match (default false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace_all: Option<bool>,
    /// Create the file with new_text when it does not exist and old_text is empty (default false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create_if_missing: Option<bool>,
    /// Explicitly overwrite an existing file or create a new file atomically using content (or new_text) (default false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overwrite: Option<bool>,
    /// Full file content to write when overwrite=true (falls back to new_text).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Optional 16-char hex content hash from read (hash=<hex>) for optimistic staleness verification; fails if the file changed or is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<String>,
    /// Apply multiple {old_text, new_text, replace_all?} replacements atomically in sequence; fails all if any edit fails.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edits: Option<Vec<TextEdit>>,
}

/// CLI form of `edit`: one exact replacement that may create a missing file.
#[derive(Debug, Clone, clap::Args)]
pub struct EditCliArgs {
    pub path: String,
    #[arg(long = "old")]
    pub old_text: String,
    #[arg(long = "new")]
    pub new_text: String,
}

impl EditCliArgs {
    pub fn into_args(self) -> EditArgs {
        EditArgs {
            path: self.path,
            old_text: self.old_text,
            new_text: self.new_text,
            replace_all: None,
            create_if_missing: Some(true),
            overwrite: None,
            content: None,
            expected_hash: None,
            edits: None,
        }
    }
}

pub fn write_atomic(guard: &WorkspaceGuard, path: &str, content: &str) -> anyhow::Result<PathBuf> {
    write_resolved(guard, guard.resolve_for_write(path)?, content)
}

/// Like [`write_atomic`], for skill paths after explicit human approval.
pub fn write_atomic_skill(
    guard: &WorkspaceGuard,
    path: &str,
    content: &str,
) -> anyhow::Result<PathBuf> {
    write_resolved(guard, guard.resolve_for_skill_write(path)?, content)
}

/// Write step of [`run_edit`], whose `resolve_for_write` already authorized `target` (and spent
/// any scope-grant use): only verifies that no symlink has been swapped into the path since.
fn rewrite_atomic(
    guard: &WorkspaceGuard,
    target: &std::path::Path,
    content: &str,
) -> anyhow::Result<PathBuf> {
    let existing = target.ancestors().find(|p| p.symlink_metadata().is_ok());
    if !existing.is_some_and(|p| std::fs::canonicalize(p).is_ok_and(|c| c == p)) {
        bail!("path changed while editing: {}", guard.display_rel(target));
    }
    write_resolved(guard, target.to_path_buf(), content)
}

fn write_resolved(
    guard: &WorkspaceGuard,
    target: PathBuf,
    content: &str,
) -> anyhow::Result<PathBuf> {
    if std::fs::metadata(&target).is_ok_and(|meta| meta.is_dir()) {
        bail!("target path is a directory: {}", guard.display_rel(&target));
    }

    let parent = target
        .parent()
        .context("target path has no parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create parent directory {}", parent.display()))?;

    let existing_perms = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");

    let pid = std::process::id();
    let (tmp_path, mut tmp_file) = loop {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to create temporary file {}", candidate.display())
                });
            }
        }
    };

    let write_res = (|| -> anyhow::Result<()> {
        if let Some(perms) = existing_perms {
            let _ = std::fs::set_permissions(&tmp_path, perms);
        }
        tmp_file
            .write_all(content.as_bytes())
            .context("failed to write temporary file")?;
        tmp_file.flush().context("failed to flush temporary file")?;
        tmp_file
            .sync_all()
            .context("failed to sync temporary file")?;
        Ok(())
    })();

    drop(tmp_file);

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, &target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to rename {} to {}",
                tmp_path.display(),
                target.display()
            )
        });
    }

    Ok(target)
}

fn line_unit(count: usize) -> &'static str {
    if count == 1 { "line" } else { "lines" }
}

pub fn run_edit(guard: &WorkspaceGuard, args: EditArgs) -> anyhow::Result<String> {
    run_edit_inner(guard, args, false)
}

/// Like [`run_edit`], for skill paths after explicit human approval.
pub fn run_edit_skill(guard: &WorkspaceGuard, args: EditArgs) -> anyhow::Result<String> {
    run_edit_inner(guard, args, true)
}

fn run_edit_inner(
    guard: &WorkspaceGuard,
    args: EditArgs,
    allow_skill_write: bool,
) -> anyhow::Result<String> {
    let target = if allow_skill_write {
        guard.resolve_for_skill_write(&args.path)?
    } else {
        guard.resolve_for_write(&args.path)?
    };
    let rel = guard.display_rel(&target);
    ensure_not_protected_git_path(guard, &rel)?;
    let expected_hash = args.expected_hash.as_deref();

    if args.overwrite == Some(true) {
        if args.edits.as_ref().is_some_and(|e| !e.is_empty()) {
            bail!("cannot combine overwrite=true with edits");
        }
        let new_content = args.content.as_deref().unwrap_or(&args.new_text);
        if !target.exists() {
            check_expected_hash(expected_hash, None, &rel)?;
            let written = rewrite_atomic(guard, &target, new_content)?;
            let new_hash = crate::tools::content_hash(new_content.as_bytes());
            let line_count = new_content.lines().count();
            let line_unit = line_unit(line_count);
            let preview = format_context_diff("", new_content);
            return Ok(format!(
                "Created {} ({} bytes, {line_count} {line_unit}) hash={new_hash}\n{preview}",
                guard.display_rel(&written),
                new_content.len()
            ));
        }

        let existing_bytes = std::fs::read(&target)
            .with_context(|| format!("failed to read existing file: {rel}"))?;
        check_expected_hash(expected_hash, Some(&existing_bytes), &rel)?;
        let old_len = existing_bytes.len();
        rewrite_atomic(guard, &target, new_content)?;
        let new_hash = crate::tools::content_hash(new_content.as_bytes());
        let line_count = new_content.lines().count();
        let line_unit = line_unit(line_count);
        let delta = new_content.len() as isize - old_len as isize;
        let preview = match std::str::from_utf8(&existing_bytes) {
            Ok(old_text) => format_context_diff(old_text, new_content),
            Err(_) => "(existing file was non-UTF-8; diff preview omitted)".to_string(),
        };
        return Ok(format!(
            "Overwrote {rel}: {delta:+} bytes ({old_len} -> {} bytes, {line_count} {line_unit}) hash={new_hash}\n{preview}",
            new_content.len()
        ));
    }

    if let Some(edits) = args.edits {
        if edits.is_empty() {
            bail!("edits array cannot be empty");
        }
        if !args.old_text.is_empty() {
            bail!("cannot combine old_text with edits; place all replacements inside edits");
        }
        if !target.exists() {
            check_expected_hash(expected_hash, None, &rel)?;
            bail!("file does not exist: {rel}");
        }

        let original = read_editable_utf8(&target, expected_hash, &rel)?;
        let has_crlf = original.contains("\r\n");
        let orig_bare_lf = has_bare_lf(&original);

        let mut current = original.clone();
        let mut total_replaced = 0usize;

        for (idx, edit) in edits.iter().enumerate() {
            if edit.old_text.is_empty() {
                bail!("edits[{idx}].old_text cannot be empty");
            }
            if edit.old_text == edit.new_text {
                bail!("no-op edit at index {idx}: old_text and new_text are identical");
            }
            let (next, count) = apply_single_replacement(
                &current,
                &edit.old_text,
                &edit.new_text,
                edit.replace_all == Some(true),
                has_crlf,
                &rel,
                Some(idx),
            )?;
            current = next;
            total_replaced += count;
        }

        rewrite_atomic(guard, &target, &current)?;
        let new_hash = crate::tools::content_hash(current.as_bytes());
        let delta = current.len() as isize - original.len() as isize;
        let preview = format_context_diff(&original, &current);
        let preserved_crlf =
            has_crlf && current.contains("\r\n") && (orig_bare_lf || !has_bare_lf(&current));
        let crlf_note = if preserved_crlf {
            " (preserved CRLF)"
        } else {
            ""
        };
        return Ok(format!(
            "Edited {rel}: {total_replaced} replacement(s) across {} edit(s), {delta:+} bytes ({} -> {} bytes){crlf_note} hash={new_hash}\n{preview}",
            edits.len(),
            original.len(),
            current.len()
        ));
    }

    if !target.exists() {
        check_expected_hash(expected_hash, None, &rel)?;
        if args.create_if_missing == Some(true) && args.old_text.is_empty() {
            let written = rewrite_atomic(guard, &target, &args.new_text)?;
            let new_hash = crate::tools::content_hash(args.new_text.as_bytes());
            let line_count = args.new_text.lines().count();
            let line_unit = line_unit(line_count);
            let preview = format_context_diff("", &args.new_text);
            return Ok(format!(
                "Created {} ({} bytes, {line_count} {line_unit}) hash={new_hash}\n{preview}",
                guard.display_rel(&written),
                args.new_text.len()
            ));
        }
        if args.create_if_missing == Some(true) {
            bail!("cannot create missing file {rel} with non-empty old_text");
        }
        bail!(
            "file does not exist: {rel} (set overwrite=true or create_if_missing=true with empty old_text to create it)"
        );
    }

    if args.old_text.is_empty() {
        bail!(
            "old_text cannot be empty when editing an existing file: {rel} (use overwrite=true to replace the whole file)"
        );
    }
    if args.old_text == args.new_text {
        bail!("no-op edit: old_text and new_text are identical");
    }

    let original = read_editable_utf8(&target, expected_hash, &rel)?;
    let has_crlf = original.contains("\r\n");
    let orig_bare_lf = has_bare_lf(&original);

    let (updated, replaced) = apply_single_replacement(
        &original,
        &args.old_text,
        &args.new_text,
        args.replace_all == Some(true),
        has_crlf,
        &rel,
        None,
    )?;

    rewrite_atomic(guard, &target, &updated)?;
    let new_hash = crate::tools::content_hash(updated.as_bytes());

    let delta = updated.len() as isize - original.len() as isize;
    let preview = format_context_diff(&original, &updated);
    let preserved_crlf =
        has_crlf && updated.contains("\r\n") && (orig_bare_lf || !has_bare_lf(&updated));
    let crlf_note = if preserved_crlf {
        " (preserved CRLF)"
    } else {
        ""
    };
    Ok(format!(
        "Edited {rel}: {replaced} replacement(s), {delta:+} bytes ({} -> {} bytes){crlf_note} hash={new_hash}\n{preview}",
        original.len(),
        updated.len()
    ))
}

fn ensure_not_protected_git_path(guard: &WorkspaceGuard, rel: &str) -> anyhow::Result<()> {
    if guard.allow_outside() {
        return Ok(());
    }
    let normalized = rel.replace('\\', "/");
    if normalized == ".git/config"
        || normalized == ".git/hooks"
        || normalized.starts_with(".git/hooks/")
    {
        bail!(
            "refusing to edit protected git path '{rel}' while workspace confinement is enabled (start mini_harness with --allow-outside-workspace to allow)"
        );
    }
    Ok(())
}

fn read_editable_utf8(
    target: &std::path::Path,
    expected_hash: Option<&str>,
    rel: &str,
) -> anyhow::Result<String> {
    let raw_bytes = std::fs::read(target).with_context(|| format!("failed to read file: {rel}"))?;
    check_expected_hash(expected_hash, Some(&raw_bytes), rel)?;
    let len = raw_bytes.len();
    if raw_bytes.contains(&0u8) {
        bail!("cannot edit binary file '{rel}' (contains NUL bytes, {len} bytes)");
    }
    String::from_utf8(raw_bytes)
        .map_err(|_| anyhow::anyhow!("cannot edit non-UTF-8 file '{rel}' ({len} bytes)"))
}

fn has_bare_lf(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.first() == Some(&b'\n') || bytes.windows(2).any(|w| w[1] == b'\n' && w[0] != b'\r')
}

fn check_expected_hash(
    expected_hash: Option<&str>,
    raw_bytes: Option<&[u8]>,
    rel: &str,
) -> anyhow::Result<()> {
    let Some(exp) = expected_hash.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if exp.len() != 16 || !exp.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(
            "invalid expected_hash '{exp}': expected 16 hex characters (from read header hash=...)"
        );
    }
    let Some(bytes) = raw_bytes else {
        bail!("staleness check failed for `{rel}`: file does not exist (expected hash {exp})");
    };
    let actual = crate::tools::content_hash(bytes);
    if !actual.eq_ignore_ascii_case(exp) {
        bail!(
            "staleness check failed for `{rel}`: file changed since last read (expected hash {exp}, actual {actual})"
        );
    }
    Ok(())
}

fn apply_single_replacement(
    source: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    has_crlf: bool,
    rel: &str,
    edit_idx: Option<usize>,
) -> anyhow::Result<(String, usize)> {
    let prefix = match edit_idx {
        Some(idx) => format!("edits[{idx}].old_text"),
        None => "old_text".to_string(),
    };
    let direct_count = source.matches(old_text).count();
    if direct_count > 0 {
        if direct_count > 1 && !replace_all {
            bail!(
                "{prefix} matched {direct_count} times in {rel}; set replace_all=true or provide more context"
            );
        }
        let next = if replace_all {
            source.replace(old_text, new_text)
        } else {
            source.replacen(old_text, new_text, 1)
        };
        return Ok((next, direct_count));
    }

    if has_crlf && !old_text.contains("\r\n") && old_text.contains('\n') {
        let norm_old = old_text.replace('\n', "\r\n");
        let norm_new = new_text.replace("\r\n", "\n").replace('\n', "\r\n");
        let norm_count = source.matches(&norm_old).count();
        if norm_count > 0 {
            if norm_count > 1 && !replace_all {
                bail!(
                    "{prefix} matched {norm_count} times in {rel}; set replace_all=true or provide more context"
                );
            }
            let next = if replace_all {
                source.replace(&norm_old, &norm_new)
            } else {
                source.replacen(&norm_old, &norm_new, 1)
            };
            return Ok((next, norm_count));
        }
    }

    bail!("{prefix} not found in {rel}");
}

#[derive(Debug, Clone, Copy)]
enum DiffOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

fn format_context_diff(old: &str, new: &str) -> String {
    if old == new {
        return "(no content changes)".to_string();
    }

    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();

    if old_lines == new_lines {
        return "(only trailing newline changed)".to_string();
    }

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid_end = old_lines.len() - suffix;
    let new_mid_end = new_lines.len() - suffix;
    let old_mid_len = old_mid_end - prefix;
    let new_mid_len = new_mid_end - prefix;

    let mut ops: Vec<DiffOp> = Vec::with_capacity(old_lines.len().max(new_lines.len()));
    for i in 0..prefix {
        ops.push(DiffOp::Equal(i, i));
    }

    if old_mid_len.saturating_mul(new_mid_len) <= DIFF_LCS_CELL_LIMIT {
        ops.extend(lcs_diff_ops(
            &old_lines,
            &new_lines,
            prefix,
            old_mid_end,
            new_mid_end,
        ));
    } else {
        for i in prefix..old_mid_end {
            ops.push(DiffOp::Delete(i));
        }
        for j in prefix..new_mid_end {
            ops.push(DiffOp::Insert(j));
        }
    }

    for k in 0..suffix {
        ops.push(DiffOp::Equal(old_mid_end + k, new_mid_end + k));
    }

    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| match op {
            DiffOp::Equal(_, _) => None,
            DiffOp::Delete(_) | DiffOp::Insert(_) => Some(idx),
        })
        .collect();

    if change_indices.is_empty() {
        return "(no content changes)".to_string();
    }

    // Group changes within 2*CONTEXT lines of each other into unified hunks.
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(DIFF_CONTEXT_LINES);
        let end = (idx + DIFF_CONTEXT_LINES + 1).min(ops.len());
        if let Some((_, prev_end)) = hunks.last_mut()
            && start <= *prev_end
        {
            *prev_end = (*prev_end).max(end);
            continue;
        }
        hunks.push((start, end));
    }

    let mut diff_lines: Vec<String> = Vec::new();
    for (h_start, h_end) in hunks {
        let slice = &ops[h_start..h_end];
        let old_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(_, _) | DiffOp::Delete(_)))
            .count();
        let new_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(_, _) | DiffOp::Insert(_)))
            .count();
        let old_start = slice
            .iter()
            .find_map(|op| match op {
                DiffOp::Equal(oi, _) | DiffOp::Delete(oi) => Some(oi + 1),
                DiffOp::Insert(_) => None,
            })
            .unwrap_or(1);
        let new_start = slice
            .iter()
            .find_map(|op| match op {
                DiffOp::Equal(_, ni) | DiffOp::Insert(ni) => Some(ni + 1),
                DiffOp::Delete(_) => None,
            })
            .unwrap_or(1);

        diff_lines.push(format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        ));

        for op in slice {
            match *op {
                DiffOp::Equal(oi, ni) => {
                    let line = old_lines[oi].strip_suffix('\r').unwrap_or(old_lines[oi]);
                    diff_lines.push(format!("{:>4} | {:>3}   {line}", oi + 1, ni + 1));
                }
                DiffOp::Delete(oi) => {
                    let line = old_lines[oi].strip_suffix('\r').unwrap_or(old_lines[oi]);
                    diff_lines.push(format!("{:>4} | {:>3} - {line}", oi + 1, ""));
                }
                DiffOp::Insert(ni) => {
                    let line = new_lines[ni].strip_suffix('\r').unwrap_or(new_lines[ni]);
                    diff_lines.push(format!("{:>4} | {:>3} + {line}", "", ni + 1));
                }
            }
        }
    }

    if diff_lines.len() > DIFF_PREVIEW_MAX_LINES {
        let omitted = diff_lines.len() - DIFF_PREVIEW_MAX_LINES;
        diff_lines.truncate(DIFF_PREVIEW_MAX_LINES);
        diff_lines.push(format!("... (diff truncated; {omitted} more diff lines)"));
    }

    diff_lines.join("\n")
}

fn lcs_diff_ops(
    old_lines: &[&str],
    new_lines: &[&str],
    prefix: usize,
    old_end: usize,
    new_end: usize,
) -> Vec<DiffOp> {
    let m = old_end - prefix;
    let n = new_end - prefix;
    let stride = n + 1;
    let mut dp = vec![0u32; (m + 1) * stride];

    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * stride + j] = if old_lines[prefix + i] == new_lines[prefix + j] {
                dp[(i + 1) * stride + (j + 1)] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
            };
        }
    }

    let mut ops = Vec::with_capacity(m + n);
    let mut i = 0;
    let mut j = 0;
    while i < m && j < n {
        if old_lines[prefix + i] == new_lines[prefix + j] {
            ops.push(DiffOp::Equal(prefix + i, prefix + j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
            ops.push(DiffOp::Delete(prefix + i));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(prefix + j));
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Delete(prefix + i));
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Insert(prefix + j));
        j += 1;
    }

    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_create_replace_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        // Creating without flag fails.
        assert!(
            run_edit(
                &guard,
                EditArgs {
                    path: "sub/new.txt".into(),
                    old_text: String::new(),
                    new_text: "hello world\nhello world\n".into(),
                    ..Default::default()
                },
            )
            .is_err()
        );

        // Creating with create_if_missing=true succeeds.
        let created = run_edit(
            &guard,
            EditArgs {
                path: "sub/new.txt".into(),
                new_text: "hello world\nhello world\n".into(),
                create_if_missing: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(created.contains("Created sub/new.txt"));
        assert!(created.contains("1 + hello world"));

        // Ambiguous match without replace_all fails.
        assert!(
            run_edit(
                &guard,
                EditArgs {
                    path: "sub/new.txt".into(),
                    old_text: "hello".into(),
                    new_text: "hi".into(),
                    ..Default::default()
                },
            )
            .is_err()
        );

        // replace_all=true succeeds and returns diff preview.
        let edited = run_edit(
            &guard,
            EditArgs {
                path: "sub/new.txt".into(),
                old_text: "hello".into(),
                new_text: "hi".into(),
                replace_all: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(edited.contains("2 replacement(s)"));
        assert!(edited.contains("   1 |     - hello world"));
        assert!(edited.contains("     |   1 + hi world"));
        assert!(edited.contains("hash="));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/new.txt")).unwrap(),
            "hi world\nhi world\n"
        );

        // Empty old_text on existing file fails without overwrite=true.
        assert!(
            run_edit(
                &guard,
                EditArgs {
                    path: "sub/new.txt".into(),
                    new_text: "overwrite".into(),
                    create_if_missing: Some(true),
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn edit_supports_atomic_multi_edits_and_overwrite_with_context_diff() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        // Overwrite creates missing file with content.
        let created = run_edit(
            &guard,
            EditArgs {
                path: "code.rs".into(),
                overwrite: Some(true),
                content: Some("line1\nline2\nalpha\nline4\nline5\nline6\nbeta\nline8\n".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(created.contains("Created code.rs"));

        // Atomic edits: if the second edit fails, file must remain untouched.
        let failed = run_edit(
            &guard,
            EditArgs {
                path: "code.rs".into(),
                edits: Some(vec![
                    TextEdit {
                        old_text: "alpha".into(),
                        new_text: "ALPHA".into(),
                        replace_all: None,
                    },
                    TextEdit {
                        old_text: "does_not_exist".into(),
                        new_text: "X".into(),
                        replace_all: None,
                    },
                ]),
                ..Default::default()
            },
        );
        assert!(failed.is_err());
        assert!(
            std::fs::read_to_string(dir.path().join("code.rs"))
                .unwrap()
                .contains("alpha")
        );

        // Successful multi-edit produces context diff with 2 lines of surrounding context.
        let ok = run_edit(
            &guard,
            EditArgs {
                path: "code.rs".into(),
                edits: Some(vec![
                    TextEdit {
                        old_text: "alpha".into(),
                        new_text: "ALPHA".into(),
                        replace_all: None,
                    },
                    TextEdit {
                        old_text: "beta".into(),
                        new_text: "BETA".into(),
                        replace_all: None,
                    },
                ]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ok.contains("2 replacement(s) across 2 edit(s)"));
        assert!(ok.contains("   1 |   1   line1"));
        assert!(ok.contains("   3 |     - alpha"));
        assert!(ok.contains("     |   3 + ALPHA"));
        assert!(ok.contains("   7 |     - beta"));
        assert!(ok.contains("     |   7 + BETA"));
        assert!(ok.contains("hash="));

        // Overwrite existing file works cleanly.
        let overwritten = run_edit(
            &guard,
            EditArgs {
                path: "code.rs".into(),
                overwrite: Some(true),
                content: Some("fresh\n".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(overwritten.contains("Overwrote code.rs"));
        assert!(overwritten.contains(&format!("hash={}", crate::tools::content_hash(b"fresh\n"))));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("code.rs")).unwrap(),
            "fresh\n"
        );
    }

    #[test]
    fn edit_crlf_preservation_and_two_column_diff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("win.txt");
        std::fs::write(&path, "one\r\ntwo\r\nthree\r\n").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let out = run_edit(
            &guard,
            EditArgs {
                path: "win.txt".into(),
                old_text: "one\ntwo".into(),
                new_text: "one\nTWO\nEXTRA".into(),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(out.contains("(preserved CRLF)"));
        assert!(out.contains(&format!(
            "hash={}",
            crate::tools::content_hash(b"one\r\nTWO\r\nEXTRA\r\nthree\r\n")
        )));
        assert!(out.contains("   1 |   1   one"));
        assert!(out.contains("   2 |     - two"));
        assert!(out.contains("     |   2 + TWO"));
        assert!(out.contains("     |   3 + EXTRA"));
        assert!(out.contains("   3 |   4   three"));
        assert!(!out.contains('\r'));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"one\r\nTWO\r\nEXTRA\r\nthree\r\n"
        );
    }

    #[test]
    fn edit_rejects_noop_and_checks_expected_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let initial_hash = crate::tools::content_hash(b"alpha\nbeta\n");

        // No-op single edit rejected.
        let noop = run_edit(
            &guard,
            EditArgs {
                path: "data.txt".into(),
                old_text: "alpha".into(),
                new_text: "alpha".into(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(noop.contains("no-op edit: old_text and new_text are identical"));

        // No-op in edits[] rejected.
        let noop_multi = run_edit(
            &guard,
            EditArgs {
                path: "data.txt".into(),
                edits: Some(vec![TextEdit {
                    old_text: "beta".into(),
                    new_text: "beta".into(),
                    replace_all: None,
                }]),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(noop_multi.contains("no-op edit at index 0"));

        // Stale expected_hash rejected.
        let stale = run_edit(
            &guard,
            EditArgs {
                path: "data.txt".into(),
                old_text: "alpha".into(),
                new_text: "ALPHA".into(),
                expected_hash: Some("0000000000000000".into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(stale.contains("staleness check failed for `data.txt`"));
        assert!(stale.contains(&format!("actual {initial_hash}")));

        // expected_hash on missing file rejected.
        let missing = run_edit(
            &guard,
            EditArgs {
                path: "missing.txt".into(),
                create_if_missing: Some(true),
                new_text: "x".into(),
                expected_hash: Some(initial_hash.clone()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(missing.contains("staleness check failed for `missing.txt`"));

        // Matching expected_hash (case-insensitive) succeeds.
        let ok = run_edit(
            &guard,
            EditArgs {
                path: "data.txt".into(),
                old_text: "alpha".into(),
                new_text: "ALPHA".into(),
                expected_hash: Some(initial_hash.to_ascii_uppercase()),
                ..Default::default()
            },
        )
        .unwrap();
        let updated_hash = crate::tools::content_hash(b"ALPHA\nbeta\n");
        assert!(ok.contains(&format!("hash={updated_hash}")));
    }

    #[test]
    fn edit_blocks_protected_git_paths_when_confined() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git/hooks")).unwrap();
        std::fs::write(dir.path().join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        std::fs::write(
            dir.path().join(".git/hooks/pre-commit"),
            "#!/bin/sh\nexit 0\n",
        )
        .unwrap();

        let confined = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        // Single edit on .git/config rejected.
        let err_cfg = run_edit(
            &confined,
            EditArgs {
                path: ".git/config".into(),
                old_text: "bare = false".into(),
                new_text: "bare = true".into(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_cfg.contains("refusing to edit protected git path '.git/config'"));
        assert!(err_cfg.contains("--allow-outside-workspace"));

        // Overwrite on .git/hooks/pre-commit rejected.
        let err_hook_overwrite = run_edit(
            &confined,
            EditArgs {
                path: ".git/hooks/pre-commit".into(),
                overwrite: Some(true),
                content: Some("#!/bin/sh\nid\n".into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_hook_overwrite
                .contains("refusing to edit protected git path '.git/hooks/pre-commit'")
        );

        // Create under .git/hooks/ rejected.
        let err_hook_create = run_edit(
            &confined,
            EditArgs {
                path: ".git/hooks/post-checkout".into(),
                create_if_missing: Some(true),
                new_text: "#!/bin/sh\n".into(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_hook_create
                .contains("refusing to edit protected git path '.git/hooks/post-checkout'")
        );

        // Batch edits on .git/config rejected.
        let err_batch = run_edit(
            &confined,
            EditArgs {
                path: ".git/config".into(),
                edits: Some(vec![TextEdit {
                    old_text: "bare = false".into(),
                    new_text: "bare = true".into(),
                    replace_all: None,
                }]),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_batch.contains("refusing to edit protected git path '.git/config'"));

        // Direct .git/hooks path rejected.
        let err_hooks_dir = run_edit(
            &confined,
            EditArgs {
                path: ".git/hooks".into(),
                overwrite: Some(true),
                content: Some("x".into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_hooks_dir.contains("refusing to edit protected git path '.git/hooks'"));

        // Allowed when allow_outside=true.
        let unconfined = WorkspaceGuard::new(dir.path().to_path_buf(), true).unwrap();
        let ok = run_edit(
            &unconfined,
            EditArgs {
                path: ".git/config".into(),
                old_text: "bare = false".into(),
                new_text: "bare = true".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ok.contains("Edited .git/config"));
    }

    #[test]
    fn edit_single_line_crlf_always_reports_preserved_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single_crlf.txt");
        std::fs::write(&path, "alpha\r\nbeta\r\ngamma\r\n").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let out = run_edit(
            &guard,
            EditArgs {
                path: "single_crlf.txt".into(),
                old_text: "beta".into(),
                new_text: "BETA".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out.contains("(preserved CRLF)"));
        assert_eq!(std::fs::read(&path).unwrap(), b"alpha\r\nBETA\r\ngamma\r\n");

        let batch_out = run_edit(
            &guard,
            EditArgs {
                path: "single_crlf.txt".into(),
                edits: Some(vec![TextEdit {
                    old_text: "gamma".into(),
                    new_text: "GAMMA".into(),
                    replace_all: None,
                }]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(batch_out.contains("(preserved CRLF)"));
        assert_eq!(std::fs::read(&path).unwrap(), b"alpha\r\nBETA\r\nGAMMA\r\n");
    }

    #[test]
    fn edit_rejects_binary_and_non_utf8_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"abc\0def").unwrap();
        std::fs::write(dir.path().join("latin1.txt"), b"caf\xe9\n").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let bin_err = run_edit(
            &guard,
            EditArgs {
                path: "bin.dat".into(),
                old_text: "abc".into(),
                new_text: "xyz".into(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            bin_err,
            "cannot edit binary file 'bin.dat' (contains NUL bytes, 7 bytes)"
        );

        let utf8_err = run_edit(
            &guard,
            EditArgs {
                path: "latin1.txt".into(),
                edits: Some(vec![TextEdit {
                    old_text: "caf".into(),
                    new_text: "tea".into(),
                    replace_all: None,
                }]),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            utf8_err,
            "cannot edit non-UTF-8 file 'latin1.txt' (5 bytes)"
        );
    }

    #[test]
    fn edit_validates_expected_hash_format_and_formats_hash_consistently() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        for bad in ["abc", "0123456789abcdef0", "zzzzzzzzzzzzzzzz"] {
            let err = run_edit(
                &guard,
                EditArgs {
                    path: "new.txt".into(),
                    create_if_missing: Some(true),
                    new_text: "hi\n".into(),
                    expected_hash: Some(bad.into()),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
            assert_eq!(
                err,
                format!(
                    "invalid expected_hash '{bad}': expected 16 hex characters (from read header hash=...)"
                )
            );
        }

        let created = run_edit(
            &guard,
            EditArgs {
                path: "fmt.txt".into(),
                create_if_missing: Some(true),
                new_text: "one\ntwo\n".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let h1 = crate::tools::content_hash(b"one\ntwo\n");
        assert!(created.starts_with(&format!("Created fmt.txt (8 bytes, 2 lines) hash={h1}\n")));

        let edited = run_edit(
            &guard,
            EditArgs {
                path: "fmt.txt".into(),
                old_text: "one".into(),
                new_text: "ONE".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let h2 = crate::tools::content_hash(b"ONE\ntwo\n");
        assert!(edited.starts_with(&format!(
            "Edited fmt.txt: 1 replacement(s), +0 bytes (8 -> 8 bytes) hash={h2}\n"
        )));

        let overwrote = run_edit(
            &guard,
            EditArgs {
                path: "fmt.txt".into(),
                overwrite: Some(true),
                content: Some("a\nb\nc\n".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let h3 = crate::tools::content_hash(b"a\nb\nc\n");
        assert!(overwrote.starts_with(&format!(
            "Overwrote fmt.txt: -2 bytes (8 -> 6 bytes, 3 lines) hash={h3}\n"
        )));

        let single_created = run_edit(
            &guard,
            EditArgs {
                path: "single.txt".into(),
                create_if_missing: Some(true),
                new_text: "only\n".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let h4 = crate::tools::content_hash(b"only\n");
        assert!(
            single_created
                .starts_with(&format!("Created single.txt (5 bytes, 1 line) hash={h4}\n"))
        );

        let single_overwrote = run_edit(
            &guard,
            EditArgs {
                path: "single.txt".into(),
                overwrite: Some(true),
                content: Some("solo\n".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let h5 = crate::tools::content_hash(b"solo\n");
        assert!(single_overwrote.starts_with(&format!(
            "Overwrote single.txt: +0 bytes (5 -> 5 bytes, 1 line) hash={h5}\n"
        )));
    }
}
