pub mod edit;
pub mod ignore;
pub mod ls;
pub mod read;
pub mod search;
pub mod shell;
pub mod toolset;

pub use toolset::*;

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use anyhow::{Context, bail};

pub const HARNESS_MCP_SERVER_NAME: &str = "mini-harness";
pub const HARNESS_TOOL_NAMES: &[&str] =
    &["ls", "read", "edit", "shell", "search", "subagent", "fleet"];

/// Upper bounds shared by the core file-oriented tools.
///
/// The defaults match the historical per-tool constants; callers may raise or lower
/// them through set_tool_output_limits to fit a single context budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolOutputLimits {
    /// Maximum bytes returned by the read tool.
    pub read_max_bytes: usize,
    /// Default maximum captured bytes per stream for the shell tool.
    pub shell_max_bytes: usize,
    /// Maximum characters per matched line returned by the search tool.
    pub search_max_line_chars: usize,
    /// Maximum bytes returned by the search tool.
    pub search_max_bytes: usize,
}

impl Default for ToolOutputLimits {
    fn default() -> Self {
        Self {
            read_max_bytes: 65_536,
            shell_max_bytes: 20_480,
            search_max_line_chars: 200,
            search_max_bytes: 65_536,
        }
    }
}

static TOOL_OUTPUT_LIMITS: OnceLock<RwLock<ToolOutputLimits>> = OnceLock::new();

fn tool_output_limits_lock() -> &'static RwLock<ToolOutputLimits> {
    TOOL_OUTPUT_LIMITS.get_or_init(|| RwLock::new(ToolOutputLimits::default()))
}

/// Current process-wide tool output limits.
pub fn tool_output_limits() -> ToolOutputLimits {
    *tool_output_limits_lock()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Replace the process-wide tool output limits.
pub fn set_tool_output_limits(limits: ToolOutputLimits) {
    *tool_output_limits_lock()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = limits;
}

/// Alias kept for API clarity: result of executing a harness tool.
pub type ToolOutput = ToolResult;

#[derive(Debug, Clone)]
pub struct WorkspaceGuard {
    root: PathBuf,
    allow_outside: bool,
}

impl WorkspaceGuard {
    pub fn new(root: PathBuf, allow_outside: bool) -> anyhow::Result<Self> {
        let canonical = std::fs::canonicalize(&root)
            .with_context(|| format!("failed to canonicalize workspace root {}", root.display()))?;
        Ok(Self {
            root: canonical,
            allow_outside,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn allow_outside(&self) -> bool {
        self.allow_outside
    }

    pub fn resolve_existing(&self, raw: &str) -> anyhow::Result<PathBuf> {
        if raw.trim().is_empty() {
            bail!("path cannot be empty");
        }
        let candidate = self.join_raw(raw);
        let normalized = lexical_normalize(&candidate);
        if !self.allow_outside && !normalized.starts_with(&self.root) {
            bail!("path escapes workspace root: {raw}");
        }
        let canonical = match std::fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                bail!("not found: {raw}");
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to resolve path: {raw}"));
            }
        };
        self.ensure_within_root(&canonical, raw)?;
        Ok(canonical)
    }

    pub fn resolve_for_write(&self, raw: &str) -> anyhow::Result<PathBuf> {
        if raw.trim().is_empty() {
            bail!("path cannot be empty");
        }
        let candidate = self.join_raw(raw);

        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => {
                if candidate.exists() {
                    let canonical = std::fs::canonicalize(&candidate)
                        .with_context(|| format!("failed to resolve path: {raw}"))?;
                    self.ensure_within_root(&canonical, raw)?;
                    return Ok(canonical);
                }
                bail!("refusing to write through dangling symlink: {raw}");
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect path: {raw}"));
            }
        }

        let mut tail: Vec<OsString> = Vec::new();
        let mut cur = candidate.as_path();

        while !cur.exists() {
            if cur.components().next_back() == Some(Component::ParentDir) {
                bail!("path contains '..' in non-existent tail: {raw}");
            }
            let Some(name) = cur.file_name() else {
                bail!("cannot resolve path for write: {raw}");
            };
            if name == ".." {
                bail!("path contains '..' in non-existent tail: {raw}");
            }
            tail.push(name.to_os_string());
            let Some(parent) = cur.parent() else {
                bail!("cannot find existing ancestor for path: {raw}");
            };
            cur = parent;
        }

        let canon_ancestor = std::fs::canonicalize(cur)
            .with_context(|| format!("failed to canonicalize ancestor for path: {raw}"))?;
        self.ensure_within_root(&canon_ancestor, raw)?;

        let mut resolved = canon_ancestor;
        for part in tail.into_iter().rev() {
            if part == ".." {
                bail!("path contains '..' in non-existent tail: {raw}");
            }
            resolved.push(part);
        }
        Ok(resolved)
    }

    pub fn display_rel(&self, abs: &Path) -> String {
        match abs.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
            Ok(rel) => rel.display().to_string(),
            Err(_) => abs.display().to_string(),
        }
    }

    fn join_raw(&self, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root.join(p)
        }
    }

    fn ensure_within_root(&self, canonical: &Path, raw: &str) -> anyhow::Result<()> {
        if !self.allow_outside && !canonical.starts_with(&self.root) {
            bail!(
                "path escapes workspace root ({}): {raw}",
                self.root.display()
            );
        }
        Ok(())
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            Component::RootDir | Component::Prefix(_) => {
                stack.clear();
                stack.push(comp);
            }
            Component::Normal(_) => stack.push(comp),
        }
    }
    stack.iter().collect()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolResult {
    pub output: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
        }
    }

    pub fn err(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
        }
    }
}

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// Incremental 64-bit FNV-1a content hasher producing 16 lowercase hex chars.
#[derive(Debug, Clone)]
pub struct ContentHasher(u64);

impl Default for ContentHasher {
    fn default() -> Self {
        Self(FNV1A_OFFSET_BASIS)
    }
}

impl ContentHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(FNV1A_PRIME);
        }
    }

    pub fn finish(self) -> String {
        format!("{:016x}", self.0)
    }
}

/// Compute 64-bit FNV-1a content hash formatted as 16 lowercase hex chars.
pub fn content_hash(bytes: &[u8]) -> String {
    let mut hasher = ContentHasher::new();
    hasher.update(bytes);
    hasher.finish()
}

pub fn core_tool_schemas() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "name": "ls",
            "description": "List files and directories inside the workspace in tree order (or inspect a single file, returning 1 entry), respecting .gitignore and skipping .git/target/node_modules/__pycache__ by default.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory or single file path relative to the workspace root (default '.'); passing a file returns 1 entry."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 4,
                        "description": "Maximum directory traversal depth (1..=4, default 1)."
                    },
                    "show_hidden": {
                        "type": "boolean",
                        "description": "Include dotfiles and dot-directories (default false; ignored paths like .git remain excluded unless respect_ignore=false)."
                    },
                    "max_entries": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "description": "Maximum entries to return (1..=2000, default 200)."
                    },
                    "respect_ignore": {
                        "type": "boolean",
                        "description": "Respect .gitignore and default ignored directories (.git, target, node_modules, __pycache__, .venv, .hg, .svn) (default true)."
                    }
                },
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "read",
            "description": "Read a UTF-8 text file with 1-based line numbers, CRLF/mixed line-ending header marker when applicable, hash=<hex> for edit.expected_hash, and per-line character truncation (max_line_chars).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path to read."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based starting line number (default 1)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "description": "Maximum number of lines to return (1..=2000, default 200)."
                    },
                    "max_line_chars": {
                        "type": "integer",
                        "minimum": 40,
                        "maximum": 10000,
                        "description": "Maximum characters per line before truncating with '... (+N chars)' (40..=10000, default 500)."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "edit",
            "description": "Edit an existing file via single or atomic multi-edit replacements (edits[]), or overwrite/create a file atomically (overwrite/content). Supports expected_hash staleness checks, CRLF auto-normalization/preservation, rejects no-op edits (old_text == new_text), and returns byte delta, new hash=<hex>, and a two-column unified diff preview.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path to edit or create."
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Exact existing text to replace (empty when creating with create_if_missing=true or using overwrite/edits)."
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text (or initial content when creating/overwriting if content is omitted)."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace all occurrences of old_text instead of requiring a unique match (default false)."
                    },
                    "create_if_missing": {
                        "type": "boolean",
                        "description": "Create the file with new_text when it does not exist and old_text is empty (default false)."
                    },
                    "overwrite": {
                        "type": "boolean",
                        "description": "Explicitly overwrite an existing file or create a new file atomically using content (or new_text) (default false)."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full file content to write when overwrite=true (falls back to new_text)."
                    },
                    "expected_hash": {
                        "type": "string",
                        "description": "Optional 16-char hex content hash from read (hash=<hex>) for optimistic staleness verification; fails if the file changed or is missing."
                    },
                    "edits": {
                        "type": "array",
                        "description": "Apply multiple {old_text, new_text, replace_all?} replacements atomically in sequence; fails all if any edit fails.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": { "type": "string" },
                                "new_text": { "type": "string" },
                                "replace_all": { "type": "boolean" }
                            },
                            "required": ["old_text", "new_text"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "shell",
            "description": "Run a shell command via `sh -c` with cwd inside the workspace, LC_ALL=C for predictable English errors, timeout (default 30s), and a 20 KiB per-stream head+tail line-aware output cap (configurable via max_output). When workspace confinement is enabled, sandbox defaults to true and passing sandbox=false is REJECTED unless started with --allow-outside-workspace. Under bwrap sandbox: read-only /usr, /bin, /sbin, /lib, /lib64, /etc/ssl, /etc/ca-certificates, /etc/resolv.conf, /etc/hosts, /etc/alternatives; /dev, /proc, /tmp; workspace bound read-write with .git/hooks and .git/config protected read-only; --unshare-net network isolation when supported; /home and /etc/passwd omitted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command string to execute via `sh -c`."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory relative to the workspace root (default '.')."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 300000,
                        "description": "Timeout in milliseconds (100..=300000, default 30000)."
                    },
                    "max_output": {
                        "type": "integer",
                        "minimum": 1024,
                        "maximum": 262144,
                        "description": "Maximum captured output bytes per stream (stdout and stderr each capped up to max_output; default 20480)."
                    },
                    "sandbox": {
                        "type": "boolean",
                        "description": "Confine the command via bwrap (read-only /usr, /bin, /sbin, /lib, /lib64, /etc/ssl, /etc/ca-certificates, /etc/resolv.conf, /etc/hosts, /etc/alternatives; /dev, /proc, /tmp; workspace read-write with .git/hooks and .git/config protected read-only; --unshare-net network isolation when supported; /home and /etc/passwd omitted). Defaults to true when workspace confinement is enabled; passing sandbox=false is rejected unless started with --allow-outside-workspace."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }
        }),
        serde_json::json!({
            "name": "search",
            "description": "Search workspace files by content (plain substring by default, or regular expression with regex=true) and/or relative file path glob, respecting .gitignore and default ignore rules. Supports context_lines and files_only modes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Pattern to search for inside text files (plain substring by default, or regular expression when regex=true; case-insensitive by default)."
                    },
                    "glob": {
                        "type": "string",
                        "description": "File path glob filter (e.g. '*.rs', 'src/**/*.rs')."
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory or file path relative to the workspace root (default '.')."
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Perform case-sensitive matching for query (default false)."
                    },
                    "regex": {
                        "type": "boolean",
                        "description": "Treat query as a regular expression instead of a plain substring (default false)."
                    },
                    "context_lines": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10,
                        "description": "Number of surrounding context lines to include before and after each match in grep mode (0..=10, default 0)."
                    },
                    "files_only": {
                        "type": "boolean",
                        "description": "In grep mode, return matching relative file paths with match counts instead of matching lines (default false)."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Maximum matches or files to return (1..=500, default 50)."
                    },
                    "respect_ignore": {
                        "type": "boolean",
                        "description": "Respect .gitignore and default ignored directories (default true)."
                    }
                },
                "additionalProperties": false
            }
        }),
    ]
}

pub async fn execute_core_tool(
    guard: &WorkspaceGuard,
    name: &str,
    args: serde_json::Value,
) -> ToolResult {
    let result = match name {
        "ls" => {
            let parsed: ls::LsArgs = if args.is_null() {
                ls::LsArgs::default()
            } else {
                match serde_json::from_value(args) {
                    Ok(v) => v,
                    Err(e) => return ToolResult::err(format!("invalid arguments for ls: {e}")),
                }
            };
            ls::run_ls(guard, parsed)
        }
        "read" => {
            let parsed: read::ReadArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolResult::err(format!("invalid arguments for read: {e}")),
            };
            read::run_read(guard, parsed)
        }
        "edit" => {
            let parsed: edit::EditArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolResult::err(format!("invalid arguments for edit: {e}")),
            };
            edit::run_edit(guard, parsed)
        }
        "shell" => {
            let parsed: shell::ShellArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolResult::err(format!("invalid arguments for shell: {e}")),
            };
            shell::run_shell(guard, parsed).await
        }
        "search" => {
            let parsed: search::SearchArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolResult::err(format!("invalid arguments for search: {e}")),
            };
            search::run_search(guard, parsed)
        }
        _ => return ToolResult::err(format!("unknown tool: {name}")),
    };

    match result {
        Ok(output) => ToolResult::ok(output),
        Err(err) => ToolResult::err(format!("{err:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_blocks_traversal_and_symlinks() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
        std::fs::write(ws.join("inside.txt"), "ok").unwrap();

        let guard = WorkspaceGuard::new(ws.clone(), false).unwrap();

        assert!(guard.resolve_existing("inside.txt").is_ok());
        assert!(guard.resolve_existing("../outside/secret.txt").is_err());
        assert!(
            guard
                .resolve_existing(outside.join("secret.txt").to_str().unwrap())
                .is_err()
        );

        // Traversal outside workspace must report escape even when target does not exist.
        let escape_err = guard
            .resolve_existing("../../../etc/nonexistent_mini_harness_test")
            .unwrap_err()
            .to_string();
        assert!(escape_err.contains("path escapes workspace root"));

        // Missing path inside workspace must report crisp "not found: <raw>" without raw os error.
        let missing_err = guard
            .resolve_existing("src/nope.rs")
            .unwrap_err()
            .to_string();
        assert_eq!(missing_err, "not found: src/nope.rs");

        // Non-existent traversal must be rejected.
        assert!(
            guard
                .resolve_for_write("missing/../../outside/evil.txt")
                .is_err()
        );
        assert!(
            guard
                .resolve_for_write("sub/../../outside/evil.txt")
                .is_err()
        );
        assert!(guard.resolve_for_write("missing/..").is_err());
        // Valid non-existent path inside workspace works, even via existing sub/..
        let valid_new = guard.resolve_for_write("sub/../newdir/file.txt").unwrap();
        assert_eq!(valid_new, guard.root().join("newdir/file.txt"));
        assert_eq!(guard.display_rel(&valid_new), "newdir/file.txt");
        assert_eq!(guard.display_rel(guard.root()), ".");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("file_link")).unwrap();
            std::os::unix::fs::symlink(outside.join("nonexistent.txt"), ws.join("dangling_link"))
                .unwrap();

            assert!(guard.resolve_existing("file_link").is_err());
            assert!(guard.resolve_existing("escape_link/secret.txt").is_err());
            assert!(guard.resolve_for_write("escape_link/new.txt").is_err());
            assert!(guard.resolve_for_write("file_link").is_err());
            assert!(guard.resolve_for_write("dangling_link").is_err());
        }
    }

    #[test]
    fn guard_allow_outside_permits_external_paths() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("ext.txt"), "ext").unwrap();

        let guard = WorkspaceGuard::new(ws, true).unwrap();
        assert!(guard.allow_outside());
        assert!(guard.resolve_existing("../outside/ext.txt").is_ok());
        assert!(guard.resolve_for_write("../outside/new_ext.txt").is_ok());
    }

    #[test]
    fn core_tool_schemas_cover_core_tools() {
        let schemas = core_tool_schemas();
        let names: Vec<&str> = schemas
            .iter()
            .filter_map(|s| s.get("name").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(names, ["ls", "read", "edit", "shell", "search"]);
    }

    #[test]
    fn content_hash_matches_fnv1a_64() {
        assert_eq!(content_hash(b""), "cbf29ce484222325");
        assert_eq!(content_hash(b"hello"), "a430d84680aabd0b");
        assert_eq!(content_hash(b"hello\n"), "a9bc80cca21f28b3");
        let mut h = ContentHasher::new();
        h.update(b"hel");
        h.update(b"lo\n");
        assert_eq!(h.finish(), content_hash(b"hello\n"));
    }
}
