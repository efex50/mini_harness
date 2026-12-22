//! `tg_send` MCP tool and shared file validation/loading helpers for Telegram uploads.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use harness_core::fleet::proto::{FILE_CHUNK_BYTES, b64_decode};
use harness_core::fleet::redact::redact_secrets;
use harness_core::paths::{
    accounts_dir, config_dir, data_dir, is_role_candidates_path, telegram_dir,
};
use harness_core::tools::secrets::{SecretPolicy, is_protected_secret_policy_path};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::bugs::BUGS_DB_FILE_NAME;
use crate::db::DB_FILE_NAME;
use crate::fleet::server::AdminCore;
use crate::server_settings::settings_path_for;
use crate::telegram::client::{MAX_DOCUMENT_BYTES, sanitize_filename};
use crate::telegram::render::redact_for_telegram;

pub const TG_SEND_TOOL_NAME: &str = "tg_send";

pub(crate) const TG_SEND_MAX_FILES: usize = 10;
pub(crate) const TG_SEND_MIN_TIMEOUT_SECS: u64 = 5;
pub(crate) const TG_SEND_MAX_TIMEOUT_SECS: u64 = 120;
pub(crate) const TG_SEND_DEFAULT_TIMEOUT_SECS: u64 = 60;
const TG_SEND_OUTER_GRACE_SECS: u64 = 10;
const TG_SEND_MAX_OUTPUT_BYTES: usize = 8 * 1024;
const TG_SEND_READ_LIMIT_BYTES: usize = 64 * 1024;
const MAX_PATH_BYTES: usize = 4096;
pub(crate) const TG_SEND_PARSE_MODES: &[&str] = &["Markdown", "MarkdownV2", "HTML"];

/// JSON schema for the `tg_send` MCP tool.
pub fn tg_send_tool_schema() -> Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA
        .get_or_init(|| {
            json!({
                "name": TG_SEND_TOOL_NAME,
                "description": "Send Telegram messages, files, media albums, or documents via the host `tg-send` CLI. Supports user aliases (`to`), numeric `chat_id`, formatting (`parse_mode`), and optional `worker_id` to download files from a connected fleet worker before sending. A recipient that is not registered in `tg-send` needs human approval.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "to": {
                            "type": "string",
                            "description": "Target user alias (e.g. 'efe', '@username', comma-separated aliases, 'all', or numeric chat_id; maps to --user=<v>). Mutually exclusive with `chat_id`."
                        },
                        "chat_id": {
                            "type": "integer",
                            "description": "Target numeric Telegram chat ID (maps to --chat-id=<v>). Mutually exclusive with `to`."
                        },
                        "message": {
                            "type": "string",
                            "description": "Text message or caption to send (maps to --message=<v>)."
                        },
                        "files": {
                            "type": "array",
                            "items": { "type": "string" },
                            "maxItems": TG_SEND_MAX_FILES,
                            "description": "Local server file paths (or worker paths when `worker_id` is set) to send as documents/media (max 10 files, 50 MiB each)."
                        },
                        "worker_id": {
                            "type": "string",
                            "description": "Optional connected fleet worker ID to download `files` from before sending."
                        },
                        "parse_mode": {
                            "type": "string",
                            "enum": TG_SEND_PARSE_MODES,
                            "description": "Formatting mode (--parse-mode=<v>): 'Markdown', 'MarkdownV2', or 'HTML'."
                        },
                        "no_group": {
                            "type": "boolean",
                            "description": "Send each file as a separate document instead of a grouped media album (--no-group)."
                        },
                        "separate_message": {
                            "type": "boolean",
                            "description": "Send `message` separately from `files` (--separate-message)."
                        },
                        "silent": {
                            "type": "boolean",
                            "description": "Send silently without notification sound (--silent)."
                        },
                        "dry_run": {
                            "type": "boolean",
                            "description": "Validate sizes, targets, and plan without sending (--dry-run)."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "minimum": TG_SEND_MIN_TIMEOUT_SECS,
                            "maximum": TG_SEND_MAX_TIMEOUT_SECS,
                            "description": format!(
                                "Timeout in seconds ({TG_SEND_MIN_TIMEOUT_SECS}..={TG_SEND_MAX_TIMEOUT_SECS}, default {TG_SEND_DEFAULT_TIMEOUT_SECS}; maps to --timeout=<v>)."
                            )
                        }
                    },
                    "additionalProperties": false
                }
            })
        })
        .clone()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTgSendArgs {
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    chat_id: Option<i64>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    worker_id: Option<String>,
    #[serde(default)]
    parse_mode: Option<String>,
    #[serde(default)]
    no_group: Option<bool>,
    #[serde(default)]
    separate_message: Option<bool>,
    #[serde(default)]
    silent: Option<bool>,
    #[serde(default)]
    dry_run: Option<bool>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug)]
struct ValidatedTgSendArgs {
    to: Option<String>,
    chat_id: Option<i64>,
    message: Option<String>,
    files: Vec<String>,
    worker_id: Option<String>,
    parse_mode: Option<String>,
    no_group: bool,
    separate_message: bool,
    silent: bool,
    dry_run: bool,
    timeout_secs: u64,
}

fn validate_raw_path(raw: &str) -> anyhow::Result<&str> {
    if raw.contains('\0') {
        bail!("path must not contain NUL bytes");
    }
    if raw.trim().is_empty() {
        bail!("path must not be empty");
    }
    if raw.len() > MAX_PATH_BYTES {
        bail!("path exceeds maximum length ({MAX_PATH_BYTES} bytes)");
    }
    Ok(raw)
}

fn parse_tg_send_args(args: &Value) -> anyhow::Result<ValidatedTgSendArgs> {
    let raw: RawTgSendArgs = serde_json::from_value(args.clone())?;

    if raw.to.is_some() && raw.chat_id.is_some() {
        bail!("`to` and `chat_id` are mutually exclusive");
    }

    let to = match raw.to {
        Some(s) => {
            if s.contains('\0') || s.contains('\r') || s.contains('\n') {
                bail!("`to` contains invalid control characters");
            }
            let trimmed = s.trim();
            if trimmed.is_empty() {
                bail!("`to` must not be empty");
            }
            if trimmed.starts_with('-') && trimmed.parse::<i64>().is_err() {
                bail!("`to` starting with '-' must be a numeric chat_id");
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    let message = match raw.message {
        Some(m) => {
            if m.contains('\0') {
                bail!("`message` must not contain NUL bytes");
            }
            if m == "-" || m.trim() == "-" {
                bail!("`message` cannot be '-'");
            }
            if m.trim().is_empty() { None } else { Some(m) }
        }
        None => None,
    };

    let files = raw.files.unwrap_or_default();
    if files.len() > TG_SEND_MAX_FILES {
        bail!("`files` cannot exceed {TG_SEND_MAX_FILES} items");
    }
    for file in &files {
        validate_raw_path(file)?;
    }

    if message.is_none() && files.is_empty() {
        bail!("tg_send requires non-empty `message` or at least one file in `files`");
    }

    let worker_id = match raw.worker_id {
        Some(w) => {
            if w.contains('\0') {
                bail!("`worker_id` must not contain NUL bytes");
            }
            let trimmed = w.trim();
            if trimmed.is_empty() {
                bail!("`worker_id` must not be empty");
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    let parse_mode = match raw.parse_mode {
        Some(pm) => {
            if pm.contains('\0') {
                bail!("`parse_mode` must not contain NUL bytes");
            }
            if !TG_SEND_PARSE_MODES.contains(&pm.as_str()) {
                bail!("invalid `parse_mode`; expected 'Markdown', 'MarkdownV2', or 'HTML'");
            }
            Some(pm)
        }
        None => None,
    };

    let timeout_secs = raw
        .timeout_secs
        .unwrap_or(TG_SEND_DEFAULT_TIMEOUT_SECS)
        .clamp(TG_SEND_MIN_TIMEOUT_SECS, TG_SEND_MAX_TIMEOUT_SECS);

    Ok(ValidatedTgSendArgs {
        to,
        chat_id: raw.chat_id,
        message,
        files,
        worker_id,
        parse_mode,
        no_group: raw.no_group.unwrap_or(false),
        separate_message: raw.separate_message.unwrap_or(false),
        silent: raw.silent.unwrap_or(false),
        dry_run: raw.dry_run.unwrap_or(false),
        timeout_secs,
    })
}

/// Validates `tg_send` arguments purely (without filesystem/worker I/O) before approval gates.
pub(crate) fn validate_tg_send_args(args: &Value) -> anyhow::Result<()> {
    parse_tg_send_args(args).map(|_| ())
}

/// Validates `telegram(action="send_document")` arguments purely before approval gates.
pub(crate) fn validate_telegram_send_document_args(args: &Value) -> anyhow::Result<()> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("`path` is required for send_document"))?;
    validate_raw_path(path)?;

    match args.get("worker_id") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => {
            if s.contains('\0') || s.trim().is_empty() {
                bail!("`worker_id` must be a non-empty string without NUL bytes");
            }
        }
        Some(_) => bail!("`worker_id` must be a string"),
    }
    match args.get("caption") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => {
            if s.contains('\0') {
                bail!("`caption` must not contain NUL bytes");
            }
        }
        Some(_) => bail!("`caption` must be a string"),
    }
    match args.get("filename") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => {
            if s.contains('\0') {
                bail!("`filename` must not contain NUL bytes");
            }
        }
        Some(_) => bail!("`filename` must be a string"),
    }
    match args.get("chat_id") {
        None | Some(Value::Null) => {}
        Some(v) if v.as_i64().is_some() => {}
        Some(_) => bail!("`chat_id` must be an integer"),
    }
    Ok(())
}

/// Address book of the `tg-send` CLI, resolved the way the CLI does.
pub(super) fn tg_send_config_path() -> Option<PathBuf> {
    let var = |key| std::env::var_os(key).filter(|v| !v.is_empty());
    if let Some(path) = var("TG_SEND_CONFIG") {
        return Some(path.into());
    }
    let data = match var("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(var("HOME")?).join(".local/share"),
    };
    Some(data.join("tg-send/config.json"))
}

/// True when a call can only reach recipients a human registered in `tg-send`.
pub(crate) fn recipients_are_registered(args: &Value) -> bool {
    let load = || {
        // Tests must not depend on the developer's own address book.
        if cfg!(test) {
            return None;
        }
        serde_json::from_slice(&std::fs::read(tg_send_config_path()?).ok()?).ok()
    };
    recipients_registered_in(args, load)
}

fn recipients_registered_in(args: &Value, load: impl FnOnce() -> Option<Value>) -> bool {
    let present = |key: &str| args.get(key).filter(|v| !v.is_null());
    let targets: Vec<String> = match (present("chat_id"), present("to")) {
        // No recipient: the CLI uses its configured default user.
        (None, None) => return true,
        (Some(id), None) => vec![id.to_string()],
        (None, Some(Value::String(to))) => to
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
        _ => return false,
    };
    let Some(config) = load() else {
        return false;
    };
    let Some(users) = config.get("users").and_then(Value::as_object) else {
        return false;
    };
    let is_registered_id = |id: &str| {
        users.values().any(|user| match user.get("chat_id") {
            Some(Value::String(s)) => s == id,
            Some(Value::Number(n)) => n.to_string() == id,
            _ => false,
        })
    };
    !targets.is_empty()
        && targets
            .iter()
            .all(|t| t.to_lowercase() == "all" || users.contains_key(t) || is_registered_id(t))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let popped = out.pop();
                if !popped && !path.is_absolute() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn canonicalize_lenient(dir: &Path) -> Option<PathBuf> {
    let mut tail = Vec::new();
    let mut cur = dir;
    loop {
        if let Ok(mut canonical) = std::fs::canonicalize(cur) {
            canonical.extend(tail.iter().rev());
            return Some(canonical);
        }
        tail.push(cur.file_name()?);
        cur = cur.parent()?;
    }
}

fn any_within_dir_or_canonical(candidates: &[&Path], dir: Option<PathBuf>) -> bool {
    let Some(dir) = dir else {
        return false;
    };
    let resolved = canonicalize_lenient(&dir);
    candidates.iter().any(|cand| {
        cand.starts_with(&dir) || resolved.as_ref().is_some_and(|res| cand.starts_with(res))
    })
}

fn any_matches_file_or_canonical(candidates: &[&Path], target: Option<PathBuf>) -> bool {
    let Some(target) = target else {
        return false;
    };
    let resolved = canonicalize_lenient(&target);
    candidates.iter().any(|cand| {
        *cand == target.as_path() || resolved.as_ref().is_some_and(|res| *cand == res.as_path())
    })
}

fn is_secret_or_policy_path(path: &Path) -> bool {
    let policy = SecretPolicy::defaults_only();
    let check_one = |p: &Path| {
        let root = if p.is_absolute() {
            Path::new("/")
        } else {
            Path::new("")
        };
        policy.is_secret(root, p)
            || is_protected_secret_policy_path(p)
            || is_role_candidates_path(p)
    };
    if check_one(path) {
        return true;
    }
    let norm = lexical_normalize(path);
    norm != path && check_one(&norm)
}

fn has_sensitive_dot_segment(path: &Path) -> bool {
    path.components().any(|comp| {
        matches!(
            comp,
            Component::Normal(seg)
                if matches!(seg.to_str(), Some(".ssh" | ".aws" | ".gnupg"))
        )
    })
}

fn is_virtual_system_path(path: &Path) -> bool {
    path.starts_with("/proc") || path.starts_with("/sys") || path.starts_with("/dev")
}

/// Login files and directories of other tools, as path tails or directory runs anywhere in a path.
const CREDENTIAL_PATHS: &[&[&str]] = &[
    &[".codex", "auth.json"],
    &["codex", "auth.json"],
    &["opencode", "auth.json"],
    &["opencode", "mcp-auth.json"],
    &[".claude.json"],
    &[".gemini"],
    &[".config", "gh"],
    &[".config", "gcloud"],
    &[".config", "google-chrome"],
    &[".config", "chromium"],
    &[".mozilla"],
    &[".docker", "config.json"],
    &[".kube"],
    &[".cargo", "credentials"],
    &[".cargo", "credentials.toml"],
    &[".git-credentials"],
    &[".netrc"],
    &[".npmrc"],
    &[".pypirc"],
    &[".password-store"],
    &[".local", "share", "keyrings"],
    &[".bash_history"],
    &[".zsh_history"],
];

fn has_credential_path(path: &Path) -> bool {
    let segs: Vec<&std::ffi::OsStr> = path.components().map(|c| c.as_os_str()).collect();
    CREDENTIAL_PATHS.iter().any(|pat| {
        segs.windows(pat.len())
            .any(|w| w.iter().zip(*pat).all(|(seg, want)| *seg == *want))
    })
}

fn has_sensitive_app_segment(path: &Path) -> bool {
    if has_credential_path(path) {
        return true;
    }
    let segs: Vec<&std::ffi::OsStr> = path.components().map(|c| c.as_os_str()).collect();
    segs.windows(3).any(|w| {
        w[0] == ".local" && w[1] == "share" && (w[2] == "tg-send" || w[2] == "mini_harness")
    }) || segs
        .windows(2)
        .any(|w| w[0] == ".config" && (w[1] == "mini_harness" || w[1] == "tg-send"))
}

fn lexical_abs(path: &Path) -> PathBuf {
    let norm = lexical_normalize(path);
    if norm.is_absolute() {
        norm
    } else if let Ok(cwd) = std::env::current_dir() {
        lexical_normalize(&cwd.join(&norm))
    } else {
        norm
    }
}

fn same_path_or_canonical(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (canonicalize_lenient(a), canonicalize_lenient(b)) {
        (Some(ca), Some(cb)) => ca == cb,
        _ => false,
    }
}

fn is_temp_root_dir(canon_dir: &Path) -> bool {
    let tmp_env = std::env::temp_dir();
    if same_path_or_canonical(canon_dir, &tmp_env)
        || same_path_or_canonical(canon_dir, Path::new("/tmp"))
        || same_path_or_canonical(canon_dir, Path::new("/var/tmp"))
    {
        return true;
    }
    // `tempfile::tempdir()` creates `/tmp/.tmpXXXXXX` directly under `temp_dir()`.
    // Treat that direct child as a shared test tempdir root rather than a dedicated state dir,
    // so tests putting both `tokens.json` and fixture docs in one `TempDir` keep working.
    if let Some(parent) = canon_dir.parent()
        && (same_path_or_canonical(parent, &tmp_env)
            || same_path_or_canonical(parent, Path::new("/tmp"))
            || same_path_or_canonical(parent, Path::new("/var/tmp")))
    {
        return true;
    }
    false
}

fn is_dedicated_state_dir(parent: &Path) -> bool {
    let Some(canon_parent) = canonicalize_lenient(parent) else {
        return false;
    };
    if canon_parent.components().count() < 3 {
        return false;
    }
    if is_temp_root_dir(&canon_parent) {
        return false;
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
        && same_path_or_canonical(&canon_parent, Path::new(&home))
    {
        return false;
    }
    if let Ok(cwd) = std::env::current_dir()
        && same_path_or_canonical(&canon_parent, &cwd)
    {
        return false;
    }
    true
}

fn is_blocked_local_path(core: &AdminCore, raw: &Path, canon: &Path) -> bool {
    let norm_raw = lexical_normalize(raw);
    let abs_raw = lexical_abs(raw);
    let parent_canon = raw
        .parent()
        .map(|p| {
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            }
        })
        .and_then(|p| std::fs::canonicalize(p).ok())
        .and_then(|p| raw.file_name().map(|f| p.join(f)));

    let mut candidates: Vec<&Path> = vec![raw, &norm_raw, &abs_raw, canon];
    if let Some(ref pc) = parent_canon {
        candidates.push(pc.as_path());
    }

    if candidates.iter().any(|p| {
        is_secret_or_policy_path(p)
            || is_virtual_system_path(p)
            || has_sensitive_dot_segment(p)
            || has_sensitive_app_segment(p)
    }) {
        return true;
    }

    for dir in [data_dir(), config_dir(), accounts_dir(), telegram_dir()] {
        if any_within_dir_or_canonical(&candidates, dir) {
            return true;
        }
    }

    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        && any_within_dir_or_canonical(&candidates, Some(xdg_data.join("tg-send")))
    {
        return true;
    }
    if let Some(xdg_cfg) = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        && any_within_dir_or_canonical(&candidates, Some(xdg_cfg.join("tg-send")))
    {
        return true;
    }

    if let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        for rel in [
            ".local/share/tg-send",
            ".config/tg-send",
            ".ssh",
            ".aws",
            ".gnupg",
        ] {
            if any_within_dir_or_canonical(&candidates, Some(home.join(rel))) {
                return true;
            }
        }
    }

    if any_matches_file_or_canonical(&candidates, core.fleet.cfg.audit_log_path.clone()) {
        return true;
    }

    if let Some(token_path) = core.fleet.cfg.token_store_path.as_deref() {
        if any_matches_file_or_canonical(&candidates, Some(token_path.to_path_buf())) {
            return true;
        }
        if any_matches_file_or_canonical(&candidates, Some(settings_path_for(token_path)))
            || any_matches_file_or_canonical(
                &candidates,
                Some(token_path.with_file_name("lease-key.pk8")),
            )
        {
            return true;
        }
        if let Some(parent) = token_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if is_dedicated_state_dir(parent) {
                if any_within_dir_or_canonical(&candidates, Some(parent.to_path_buf())) {
                    return true;
                }
            } else {
                // Inside a shared test tempdir root (`/tmp/.tmpXXXXXX`), still block
                // sensitive sibling store files/dirs without blocking unrelated fixtures.
                let is_direct_tmp = canonicalize_lenient(parent)
                    .is_some_and(|cp| same_path_or_canonical(&cp, &std::env::temp_dir()));
                if !is_direct_tmp {
                    for name in [
                        DB_FILE_NAME,
                        "mini_harness.db-wal",
                        "mini_harness.db-shm",
                        BUGS_DB_FILE_NAME,
                        "projects.json",
                        "provision.json",
                    ] {
                        if any_matches_file_or_canonical(&candidates, Some(parent.join(name))) {
                            return true;
                        }
                    }
                    if any_within_dir_or_canonical(&candidates, Some(parent.join("main_agent"))) {
                        return true;
                    }
                }
            }
        }
    }

    false
}

pub(crate) async fn validate_local_file(core: &AdminCore, raw: &str) -> anyhow::Result<PathBuf> {
    validate_raw_path(raw)?;
    let raw_owned = raw.to_string();
    let core_cloned = core.clone();
    tokio::task::spawn_blocking(move || validate_local_file_sync(&core_cloned, &raw_owned))
        .await
        .context("local path validation task failed")?
}

fn validate_local_file_sync(core: &AdminCore, raw: &str) -> anyhow::Result<PathBuf> {
    let raw_path = Path::new(raw);
    let abs_raw = lexical_abs(raw_path);
    if is_blocked_local_path(core, raw_path, &abs_raw) {
        bail!("refusing to access protected or secret path");
    }
    let canon = std::fs::canonicalize(raw_path)
        .with_context(|| format!("failed to resolve local path `{raw}`"))?;
    if is_blocked_local_path(core, raw_path, &canon) {
        bail!("refusing to access protected or secret path");
    }
    let meta =
        std::fs::metadata(&canon).with_context(|| format!("failed to stat local path `{raw}`"))?;
    if !meta.is_file() {
        bail!("path is not a regular file");
    }
    if meta.len() > MAX_DOCUMENT_BYTES as u64 {
        bail!("document exceeds {} byte cap", MAX_DOCUMENT_BYTES);
    }
    Ok(canon)
}

pub(crate) async fn load_local_document_bytes(
    core: &AdminCore,
    raw: &str,
) -> anyhow::Result<Vec<u8>> {
    validate_raw_path(raw)?;
    let raw_owned = raw.to_string();
    let core_cloned = core.clone();
    tokio::task::spawn_blocking(move || {
        let canon = validate_local_file_sync(&core_cloned, &raw_owned)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = opts.open(&canon)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            bail!("path is not a regular file");
        }
        if meta.len() > MAX_DOCUMENT_BYTES as u64 {
            bail!("document exceeds {} byte cap", MAX_DOCUMENT_BYTES);
        }
        let mut bytes = Vec::new();
        file.take((MAX_DOCUMENT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_DOCUMENT_BYTES {
            bail!("document exceeds {} byte cap", MAX_DOCUMENT_BYTES);
        }
        if bytes.is_empty() {
            bail!("document file is empty");
        }
        Ok(bytes)
    })
    .await
    .context("local document read task failed")?
}

fn is_blocked_worker_path(raw: &Path) -> bool {
    let norm = lexical_normalize(raw);
    is_secret_or_policy_path(raw)
        || is_virtual_system_path(raw)
        || is_virtual_system_path(&norm)
        || has_sensitive_dot_segment(raw)
        || has_sensitive_dot_segment(&norm)
        || has_sensitive_app_segment(raw)
        || has_sensitive_app_segment(&norm)
}

fn validate_worker_path(raw: &str) -> anyhow::Result<&str> {
    validate_raw_path(raw)?;
    if is_blocked_worker_path(Path::new(raw)) {
        bail!("refusing to access protected or secret worker path");
    }
    Ok(raw)
}

async fn stream_worker_file<F>(
    core: &AdminCore,
    worker_id: &str,
    raw_path: &str,
    mut on_chunk: F,
) -> anyhow::Result<usize>
where
    F: FnMut(&[u8]) -> anyhow::Result<()>,
{
    let path = validate_worker_path(raw_path)?;
    let mut total: usize = 0;
    let mut offset: u64 = 0;
    loop {
        let remaining = (MAX_DOCUMENT_BYTES + 1).saturating_sub(total);
        if remaining == 0 {
            bail!("document exceeds {} byte cap", MAX_DOCUMENT_BYTES);
        }
        let chunk_len = remaining.min(FILE_CHUNK_BYTES);
        let res = core
            .worker_file_read(worker_id, path, offset, chunk_len)
            .await
            .map_err(|(_, msg)| anyhow!("files/read failed: {msg}"))?;
        if let Some(reported_size) = res.get("size").and_then(Value::as_u64)
            && reported_size > MAX_DOCUMENT_BYTES as u64
        {
            bail!("document exceeds {} byte cap", MAX_DOCUMENT_BYTES);
        }
        let b64 = res
            .get("b64")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing b64 in files/read response"))?;
        let chunk =
            b64_decode(b64).ok_or_else(|| anyhow!("invalid base64 in files/read response"))?;
        if chunk.len() > FILE_CHUNK_BYTES {
            bail!("worker returned oversized chunk");
        }
        if total.saturating_add(chunk.len()) > MAX_DOCUMENT_BYTES {
            bail!("document exceeds {} byte cap", MAX_DOCUMENT_BYTES);
        }
        if !chunk.is_empty() {
            on_chunk(&chunk)?;
            total = total.saturating_add(chunk.len());
        }
        let eof = res.get("eof").and_then(Value::as_bool).unwrap_or(false);
        if eof {
            break;
        }
        if chunk.is_empty() {
            bail!("worker returned empty non-eof chunk");
        }
        offset = offset.saturating_add(chunk.len() as u64);
    }
    Ok(total)
}

pub(crate) async fn load_worker_document_bytes(
    core: &AdminCore,
    worker_id: &str,
    raw_path: &str,
) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream_worker_file(core, worker_id, raw_path, |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    if bytes.is_empty() {
        bail!("document file is empty");
    }
    Ok(bytes)
}

fn set_private_dir_mode(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let _ = path;
    Ok(())
}

fn open_private_staged_file(path: &Path) -> anyhow::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    Ok(opts.open(path)?)
}

async fn stage_worker_files(
    core: &AdminCore,
    worker_id: &str,
    files: &[String],
) -> anyhow::Result<(tempfile::TempDir, Vec<PathBuf>)> {
    let dir = tempfile::Builder::new()
        .prefix("mh-tg-send-")
        .tempdir()
        .context("failed to create temporary staging directory")?;
    set_private_dir_mode(dir.path())?;

    let mut staged = Vec::with_capacity(files.len());
    for (idx, worker_path) in files.iter().enumerate() {
        let raw_base = Path::new(worker_path)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("file");
        let safe_name = sanitize_filename(raw_base);
        let subdir = dir.path().join(idx.to_string());
        std::fs::create_dir(&subdir)?;
        set_private_dir_mode(&subdir)?;
        let target = subdir.join(&safe_name);
        let mut out = open_private_staged_file(&target)?;
        stream_worker_file(core, worker_id, worker_path, |chunk| {
            out.write_all(chunk)?;
            Ok(())
        })
        .await?;
        out.flush()?;
        drop(out);
        staged.push(target);
    }

    Ok((dir, staged))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(crate) fn resolve_tg_send_bin() -> PathBuf {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("tg-send");
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let fallback = PathBuf::from(home).join(".local/bin/tg-send");
        if is_executable_file(&fallback) {
            return fallback;
        }
    }
    PathBuf::from("tg-send")
}

async fn read_capped_stream<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
) -> anyhow::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if buf.len() < TG_SEND_READ_LIMIT_BYTES {
            let take = (TG_SEND_READ_LIMIT_BYTES - buf.len()).min(n);
            buf.extend_from_slice(&chunk[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((buf, truncated))
}

fn format_capped_output(bytes: &[u8], stream_truncated: bool, bot_token: Option<&str>) -> String {
    let raw = String::from_utf8_lossy(bytes);
    let redacted = redact_for_telegram(&raw, bot_token);
    if !stream_truncated && redacted.len() <= TG_SEND_MAX_OUTPUT_BYTES {
        return redacted;
    }
    const MARKER: &str = "\n[output truncated]";
    let budget = TG_SEND_MAX_OUTPUT_BYTES.saturating_sub(MARKER.len());
    let mut end = redacted.len().min(budget);
    while end > 0 && !redacted.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MARKER}", &redacted[..end])
}

/// Executes the `tg_send` MCP tool using the host `tg-send` binary.
pub(crate) async fn exec_tg_send(core: &AdminCore, args: &Value) -> anyhow::Result<String> {
    let bin = resolve_tg_send_bin();
    exec_tg_send_with_bin(core, args, &bin).await
}

/// Testable entry point allowing an explicit binary path for `tg-send`.
pub(crate) async fn exec_tg_send_with_bin(
    core: &AdminCore,
    args: &Value,
    bin: &Path,
) -> anyhow::Result<String> {
    exec_tg_send_inner(core, args, bin, None).await
}

#[cfg(test)]
pub(crate) async fn exec_tg_send_with_timeout_for_test(
    core: &AdminCore,
    args: &Value,
    bin: &Path,
    outer_timeout: Duration,
) -> anyhow::Result<String> {
    exec_tg_send_inner(core, args, bin, Some(outer_timeout)).await
}

async fn exec_tg_send_inner(
    core: &AdminCore,
    args: &Value,
    bin: &Path,
    outer_timeout_override: Option<Duration>,
) -> anyhow::Result<String> {
    let parsed = parse_tg_send_args(args)?;
    let bot_token_owned = core
        .telegram_hub()
        .and_then(|hub| hub.token_str().map(str::to_string));
    let bot_token = bot_token_owned.as_deref();

    let (_staging_dir, resolved_files) = if parsed.files.is_empty() {
        (None, Vec::new())
    } else if let Some(ref wid) = parsed.worker_id {
        let (dir, staged) = stage_worker_files(core, wid, &parsed.files).await?;
        (Some(dir), staged)
    } else {
        let mut local = Vec::with_capacity(parsed.files.len());
        for path in &parsed.files {
            local.push(validate_local_file(core, path).await?);
        }
        (None, local)
    };

    let mut cmd = Command::new(bin);
    if let Some(ref to) = parsed.to {
        cmd.arg(format!("--user={to}"));
    }
    if let Some(chat_id) = parsed.chat_id {
        cmd.arg(format!("--chat-id={chat_id}"));
    }
    if let Some(ref msg) = parsed.message {
        let redacted = redact_for_telegram(msg, bot_token);
        if redacted == "-" || redacted.trim() == "-" {
            bail!("`message` cannot be '-'");
        }
        cmd.arg(format!("--message={redacted}"));
    }
    if let Some(ref pm) = parsed.parse_mode {
        cmd.arg(format!("--parse-mode={pm}"));
    }
    cmd.arg(format!("--timeout={}", parsed.timeout_secs));
    if parsed.no_group {
        cmd.arg("--no-group");
    }
    if parsed.separate_message {
        cmd.arg("--separate-message");
    }
    if parsed.silent {
        cmd.arg("--silent");
    }
    if parsed.dry_run {
        cmd.arg("--dry-run");
    }
    if !resolved_files.is_empty() {
        cmd.arg("--");
        for path in &resolved_files {
            cmd.arg(path);
        }
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("tg-send binary not found in PATH");
        }
        Err(err) => {
            bail!(
                "failed to execute tg-send: {}",
                redact_for_telegram(&err.to_string(), bot_token)
            );
        }
    };

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("failed to capture tg-send stdout"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("failed to capture tg-send stderr"))?;
    let stdout_task = tokio::spawn(read_capped_stream(stdout_pipe));
    let stderr_task = tokio::spawn(read_capped_stream(stderr_pipe));

    let outer_timeout = outer_timeout_override.unwrap_or_else(|| {
        Duration::from_secs(parsed.timeout_secs.saturating_add(TG_SEND_OUTER_GRACE_SECS))
    });
    let status = match tokio::time::timeout(outer_timeout, child.wait()).await {
        Ok(res) => res?,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            bail!("tg-send timed out after {}s", outer_timeout.as_secs());
        }
    };

    let (raw_out, out_trunc) = stdout_task
        .await
        .unwrap_or_else(|_| Ok((Vec::new(), false)))?;
    let (raw_err, err_trunc) = stderr_task
        .await
        .unwrap_or_else(|_| Ok((Vec::new(), false)))?;
    let stdout = format_capped_output(&raw_out, out_trunc, bot_token);
    let stderr = format_capped_output(&raw_err, err_trunc, bot_token);

    if !status.success() {
        let code = status
            .code()
            .map_or_else(|| "signal".to_string(), |c| c.to_string());
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            "no error output"
        };
        bail!("tg-send exited with status {code}: {detail}");
    }

    Ok(json!({
        "ok": true,
        "exit_code": status.code().unwrap_or(0),
        "stdout": stdout,
        "stderr": stderr,
        "dry_run": parsed.dry_run,
        "file_count": resolved_files.len(),
    })
    .to_string())
}

/// Builds redacted audit metadata for `telegram.tool` (never logging secrets or raw caption/text).
pub(crate) fn telegram_audit_detail(args: &Value, res: &anyhow::Result<String>) -> Value {
    let action = super::tools::normalized_action(args).unwrap_or_default();
    if action == super::tools::TELEGRAM_ACTION_SEND_DOCUMENT {
        let from_worker = args
            .get("worker_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if let Ok(out) = res
            && let Ok(v) = serde_json::from_str::<Value>(out)
        {
            return json!({
                "action": action,
                "filename": v.get("filename").cloned().unwrap_or(Value::Null),
                "bytes": v.get("bytes").cloned().unwrap_or(Value::Null),
                "from_worker": from_worker,
                "sent_to": v.get("sent_to").cloned().unwrap_or(Value::Null),
            });
        }
        let fallback_name = args
            .get("filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                args.get("path")
                    .and_then(Value::as_str)
                    .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
            })
            .map(sanitize_filename)
            .unwrap_or_else(|| "output.txt".to_string());
        return json!({
            "action": action,
            "filename": fallback_name,
            "from_worker": from_worker,
        });
    }
    if action == super::tools::TELEGRAM_ACTION_NOTIFY
        && let Ok(out) = res
        && let Ok(v) = serde_json::from_str::<Value>(out)
    {
        return json!({
            "action": action,
            "sent_to": v.get("sent_to").cloned().unwrap_or(Value::Null),
        });
    }
    json!({ "action": action })
}

/// Builds redacted audit metadata for `tg_send.tool` (never logging secrets, message text, or raw file paths).
pub(crate) fn tg_send_audit_detail(args: &Value, res: &anyhow::Result<String>) -> Value {
    let file_count = args
        .get("files")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let has_message = args
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(|m| !m.trim().is_empty());
    let from_worker = args
        .get("worker_id")
        .and_then(Value::as_str)
        .is_some_and(|w| !w.trim().is_empty());
    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut detail = json!({
        "file_count": file_count,
        "has_message": has_message,
        "from_worker": from_worker,
        "dry_run": dry_run,
    });
    if let Some(chat_id) = args.get("chat_id").and_then(Value::as_i64) {
        detail["chat_id"] = json!(chat_id);
    } else if let Some(to) = args
        .get("to")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        detail["to"] = json!(redact_secrets(to));
    }
    if let Ok(out) = res
        && let Ok(v) = serde_json::from_str::<Value>(out)
        && let Some(code) = v.get("exit_code")
    {
        detail["exit_code"] = code.clone();
    }
    detail
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use harness_core::fleet::proto::{
        FLEET_PROTO_VERSION, FleetServerConfig, WorkerCaps, WorkerHello, b64_encode,
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, duplex};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::admin::agent::AdminAgentConfig;
    use crate::admin::tools::exec_telegram_tool;
    use crate::fleet::server::{FleetState, handle_worker};
    use crate::telegram::TelegramHub;
    use crate::telegram::config::{ChatRole, TelegramChatRule, TelegramConfig, TelegramMode};

    const TEST_BOT_TOKEN: &str = "123456789:AAFakeTestTokenForTgSendTests012345";

    type RecordedMultipart = (String, Vec<(String, String)>, Vec<u8>);
    type RecordedMultipartLog = Arc<Mutex<Vec<RecordedMultipart>>>;

    async fn read_http_multipart(
        stream: &mut TcpStream,
    ) -> Option<(String, Vec<(String, String)>, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let mut headers = Vec::new();
            for line in head.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                }
            }
            let length = headers
                .iter()
                .find(|(k, _)| k == "content-length")
                .and_then(|(_, v)| v.parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() < end + 4 + length {
                continue;
            }
            let target = head.split_whitespace().nth(1)?;
            let method = target.split('?').next()?.rsplit('/').next()?.to_string();
            let body = buf[end + 4..end + 4 + length].to_vec();
            return Some((method, headers, body));
        }
    }

    async fn start_mock_telegram_server() -> (String, RecordedMultipartLog) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let recorded: RecordedMultipartLog = Arc::default();
        let rec = Arc::clone(&recorded);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some((method, headers, body)) = read_http_multipart(&mut stream).await else {
                    continue;
                };
                if method == "sendDocument" {
                    rec.lock().unwrap().push((method.clone(), headers, body));
                }
                let result = if method == "getMe" {
                    json!({ "id": 123456789, "is_bot": true, "first_name": "MockBot", "username": "mock_bot" })
                } else if method == "sendDocument" {
                    json!({
                        "message_id": 10,
                        "chat": { "id": 1111, "type": "private" }
                    })
                } else {
                    json!(true)
                };
                let payload = json!({
                    "ok": true,
                    "result": result
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (base, recorded)
    }

    fn setup_core_with_telegram(
        api_base: String,
        cfg_override: Option<FleetServerConfig>,
    ) -> (Arc<FleetState>, Arc<TelegramHub>) {
        let state = Arc::new(FleetState::new(cfg_override.unwrap_or_default(), None));
        let tg_cfg = TelegramConfig {
            enabled: true,
            mode: TelegramMode::Webhook,
            webhook_secret: Some("whsec_test_secret_0123456789abcdef".to_string()),
            webhook_path_id: Some("path_test_1234".to_string()),
            api_base,
            bot_token: Some(TEST_BOT_TOKEN.to_string()),
            chats: vec![
                TelegramChatRule {
                    id: 1111,
                    thread_id: None,
                    role: ChatRole::Admin,
                    users: vec![],
                    events: vec![],
                    approvals: true,
                },
                TelegramChatRule {
                    id: -10099999,
                    thread_id: None,
                    role: ChatRole::Notify,
                    users: vec![],
                    events: vec![],
                    approvals: false,
                },
            ],
            ..TelegramConfig::default()
        };
        let hub = TelegramHub::spawn(
            tg_cfg,
            state.admin_core(),
            AdminAgentConfig::default(),
            None,
        )
        .unwrap();
        state.set_telegram_hub(Some(Arc::clone(&hub)));
        (state, hub)
    }

    async fn attach_mock_worker(
        state: &Arc<FleetState>,
        worker_id: &str,
        files: HashMap<String, Vec<u8>>,
        reported_size_override: HashMap<String, u64>,
    ) -> tokio::task::JoinHandle<()> {
        let hello = WorkerHello {
            msg_type: "worker_hello".to_string(),
            proto: FLEET_PROTO_VERSION,
            token: None,
            id: worker_id.to_string(),
            nonce: format!("nonce-{worker_id}"),
            version: "0.1.0".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            hostname: "mock".to_string(),
            cwd: "/work".to_string(),
            tags: vec![],
            permission: "auto".to_string(),
            allow_outside_workspace: false,
            caps: WorkerCaps {
                files: true,
                ..WorkerCaps::default()
            },
            auth_mode: None,
            pubkey: None,
            new_pubkey: None,
            worker_name: None,
        };
        let (srv_io, cli_io) = duplex(256 * 1024);
        let (sr, sw) = tokio::io::split(srv_io);
        let (cr, mut cw) = tokio::io::split(cli_io);
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let _ = handle_worker(sr, sw, "127.0.0.1:50700".parse().unwrap(), st, hello).await;
        });
        let responder = tokio::spawn(async move {
            let mut lines = BufReader::new(cr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let id = msg["id"].clone();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let resp = if method == "files/read" {
                    let path = msg["params"]["path"].as_str().unwrap_or("");
                    let offset = msg["params"]["offset"].as_u64().unwrap_or(0) as usize;
                    let len = msg["params"]["len"].as_u64().unwrap_or(0) as usize;
                    if let Some(data) = files.get(path) {
                        let end = (offset + len).min(data.len());
                        let chunk = if offset < data.len() {
                            &data[offset..end]
                        } else {
                            &[]
                        };
                        let eof = end >= data.len();
                        let reported_size = reported_size_override
                            .get(path)
                            .copied()
                            .unwrap_or(data.len() as u64);
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "b64": b64_encode(chunk),
                                "offset": offset,
                                "len": chunk.len(),
                                "eof": eof,
                                "size": reported_size,
                            }
                        })
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32001, "message": "file not found" }
                        })
                    }
                } else {
                    json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                };
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                if cw.write_all(out.as_bytes()).await.is_err() {
                    break;
                }
                let _ = cw.flush().await;
            }
        });
        while state.worker(worker_id).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        responder
    }

    fn write_executable_script(dir: &Path, name: &str, script: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }

    #[tokio::test]
    async fn telegram_send_document_local_upload_routing_filename_and_caption_redaction() {
        let (base, recorded) = start_mock_telegram_server().await;
        let (state, hub) = setup_core_with_telegram(base, None);
        let core = state.admin_core();

        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("summary report.pdf");
        let pdf_bytes = b"%PDF-1.4\n\x00\x01\xffreport-body";
        std::fs::write(&pdf_path, pdf_bytes).unwrap();

        let leak = "mht_deadbeefcafe0123456789abcdef";
        // 1. Default ApprovalAdmins (`chat_id` omitted) and default basename.
        let out_raw = exec_telegram_tool(
            &core,
            &json!({
                "action": "send_document",
                "path": pdf_path.to_str().unwrap(),
                "caption": format!("Report tok={TEST_BOT_TOKEN} key={leak} <ok>&"),
            }),
        )
        .await
        .unwrap();
        let out: Value = serde_json::from_str(&out_raw).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["action"], "send_document");
        assert_eq!(out["filename"], "summary_report.pdf");
        assert_eq!(out["bytes"], pdf_bytes.len());
        assert_eq!(out["sent_to"], json!([1111]));
        assert!(out["worker_id"].is_null());

        // 2. Explicit `chat_id` + explicit `filename` override.
        let out2_raw = exec_telegram_tool(
            &core,
            &json!({
                "action": "send_document",
                "path": pdf_path.to_str().unwrap(),
                "chat_id": -10099999,
                "filename": "../custom.pdf",
            }),
        )
        .await
        .unwrap();
        let out2: Value = serde_json::from_str(&out2_raw).unwrap();
        assert_eq!(out2["filename"], "_custom.pdf");
        assert_eq!(out2["sent_to"], json!([-10099999]));

        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "sendDocument");
        let body0 = String::from_utf8_lossy(&calls[0].2);
        assert!(body0.contains("Content-Type: application/octet-stream"));
        assert!(body0.contains("filename=\"summary_report.pdf\""));
        assert!(body0.contains("&lt;ok&gt;&amp;"));
        assert!(!body0.contains(leak));
        assert!(!body0.contains(TEST_BOT_TOKEN));
        assert!(calls[0].2.windows(pdf_bytes.len()).any(|w| w == pdf_bytes));

        let body1 = String::from_utf8_lossy(&calls[1].2);
        assert!(body1.contains("name=\"chat_id\"\r\n\r\n-10099999\r\n"));
        assert!(body1.contains("filename=\"_custom.pdf\""));

        hub.shutdown().await;
    }

    #[tokio::test]
    async fn telegram_send_document_rejects_secrets_symlinks_dirs_fifos_and_oversized() {
        let (base, recorded) = start_mock_telegram_server().await;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("dedicated_state");
        std::fs::create_dir(&state_dir).unwrap();
        let token_path = state_dir.join("tokens.json");
        let audit_path = dir.path().join("audit.jsonl");

        let cfg = FleetServerConfig {
            token_store_path: Some(token_path.clone()),
            audit_log_path: Some(audit_path.clone()),
            ..FleetServerConfig::default()
        };
        let (state, hub) = setup_core_with_telegram(base, Some(cfg));
        let core = state.admin_core();
        if !token_path.exists() {
            std::fs::write(&token_path, "{}").unwrap();
        }
        if !audit_path.exists() {
            std::fs::write(&audit_path, "").unwrap();
        }

        // Secret files inside tempdir.
        for rel in [
            ".env",
            ".env.prod",
            "tls.pem",
            "server.key",
            ".credentials.json",
            "serve.toml",
            "admin.token",
            "ctl.token",
            "tg_bot.token",
            "accounts/alice.json",
            ".mini_harness/secrets.json",
            "main_agent/role_candidates.json",
        ] {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&p, "secret").unwrap();
            let err = exec_telegram_tool(
                &core,
                &json!({ "action": "send_document", "path": p.to_str().unwrap() }),
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("protected or secret"),
                "expected secret rejection for `{rel}`: {err:#}"
            );
        }

        // Token store, dedicated state sibling, and audit log rejected.
        let sibling_db = state_dir.join("mini_harness.db");
        std::fs::write(&sibling_db, "db").unwrap();
        for protected in [&token_path, &sibling_db, &audit_path] {
            assert!(
                exec_telegram_tool(
                    &core,
                    &json!({ "action": "send_document", "path": protected.to_str().unwrap() }),
                )
                .await
                .is_err(),
                "expected rejection for {}",
                protected.display()
            );
        }

        // Protected system & user credential directories checked via helper.
        for d in [data_dir(), config_dir(), accounts_dir(), telegram_dir()]
            .into_iter()
            .flatten()
        {
            assert!(is_blocked_local_path(&core, &d.join("x"), &d.join("x")));
        }
        assert!(is_blocked_local_path(
            &core,
            Path::new("/proc/self/environ"),
            Path::new("/proc/self/environ"),
        ));
        assert!(is_blocked_local_path(
            &core,
            Path::new("/sys/kernel/notes"),
            Path::new("/sys/kernel/notes"),
        ));
        assert!(is_blocked_local_path(
            &core,
            Path::new("/dev/null"),
            Path::new("/dev/null"),
        ));
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let h = PathBuf::from(home);
            for rel in [
                ".local/share/tg-send/cfg.toml",
                ".ssh/id_rsa",
                ".aws/credentials",
                ".gnupg/secring.gpg",
                ".codex/auth.json",
                ".config/gh/hosts.yml",
                ".local/share/opencode/auth.json",
                ".claude.json",
            ] {
                let p = h.join(rel);
                assert!(is_blocked_local_path(&core, &p, &p), "{rel}");
            }
            // Ordinary files next to those names stay sendable.
            for rel in [
                "Belgeler/auth.json",
                "projeler/x/.cargo/config.toml",
                "gh/a.pdf",
            ] {
                assert!(!has_sensitive_app_segment(&h.join(rel)), "{rel}");
            }
        }

        // Directory rejection.
        let sub = dir.path().join("subdir");
        std::fs::create_dir(&sub).unwrap();
        assert!(
            exec_telegram_tool(
                &core,
                &json!({ "action": "send_document", "path": sub.to_str().unwrap() }),
            )
            .await
            .is_err()
        );

        // Symlink to secret file and symlink to dir rejected.
        #[cfg(unix)]
        {
            let link_to_env = dir.path().join("innocent.pdf");
            std::os::unix::fs::symlink(dir.path().join(".env"), &link_to_env).unwrap();
            let err = exec_telegram_tool(
                &core,
                &json!({ "action": "send_document", "path": link_to_env.to_str().unwrap() }),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("protected or secret"), "{err:#}");

            let link_to_dir = dir.path().join("dir_link");
            std::os::unix::fs::symlink(&sub, &link_to_dir).unwrap();
            assert!(
                exec_telegram_tool(
                    &core,
                    &json!({ "action": "send_document", "path": link_to_dir.to_str().unwrap() }),
                )
                .await
                .is_err()
            );

            // FIFO rejected before opening (must not hang).
            let fifo = dir.path().join("pipe.fifo");
            let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
            assert_eq!(rc, 0);
            let fifo_err = tokio::time::timeout(
                Duration::from_secs(2),
                exec_telegram_tool(
                    &core,
                    &json!({ "action": "send_document", "path": fifo.to_str().unwrap() }),
                ),
            )
            .await
            .expect("FIFO check must not block")
            .unwrap_err();
            assert!(
                fifo_err.to_string().contains("regular file"),
                "{fifo_err:#}"
            );
        }

        // Empty file rejected.
        let empty = dir.path().join("empty.txt");
        std::fs::write(&empty, b"").unwrap();
        assert!(
            exec_telegram_tool(
                &core,
                &json!({ "action": "send_document", "path": empty.to_str().unwrap() }),
            )
            .await
            .is_err()
        );

        // >50 MiB file rejected via metadata before reading.
        let huge = dir.path().join("huge.bin");
        {
            let f = std::fs::File::create(&huge).unwrap();
            f.set_len(MAX_DOCUMENT_BYTES as u64 + 1).unwrap();
        }
        let huge_err = exec_telegram_tool(
            &core,
            &json!({ "action": "send_document", "path": huge.to_str().unwrap() }),
        )
        .await
        .unwrap_err();
        assert!(huge_err.to_string().contains("byte cap"), "{huge_err:#}");

        // Invalid path inputs.
        for bad in ["", "   ", "a\0b", &"x".repeat(MAX_PATH_BYTES + 1)] {
            assert!(
                exec_telegram_tool(&core, &json!({ "action": "send_document", "path": bad }),)
                    .await
                    .is_err()
            );
        }

        assert!(recorded.lock().unwrap().is_empty());
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn telegram_send_document_worker_file_read_and_limits() {
        let (base, recorded) = start_mock_telegram_server().await;
        let (state, hub) = setup_core_with_telegram(base, None);
        let core = state.admin_core();

        let big_payload: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let mut files = HashMap::new();
        files.insert("artifacts/build.bin".to_string(), big_payload.clone());
        files.insert("artifacts/oversized.bin".to_string(), b"x".to_vec());
        let mut sizes = HashMap::new();
        sizes.insert(
            "artifacts/oversized.bin".to_string(),
            MAX_DOCUMENT_BYTES as u64 + 1,
        );
        let _worker = attach_mock_worker(&state, "w-doc", files, sizes).await;

        let out_raw = exec_telegram_tool(
            &core,
            &json!({
                "action": "send_document",
                "worker_id": "w-doc",
                "path": "artifacts/build.bin",
                "caption": "from worker",
            }),
        )
        .await
        .unwrap();
        let out: Value = serde_json::from_str(&out_raw).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["filename"], "build.bin");
        assert_eq!(out["bytes"], big_payload.len());
        assert_eq!(out["worker_id"], "w-doc");

        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0]
                .2
                .windows(big_payload.len())
                .any(|w| w == big_payload)
        );

        // Pre-rejected secret paths on worker.
        for bad in [
            ".env",
            "sub/../.env",
            ".mini_harness/secrets.json",
            "accounts/tok.json",
        ] {
            assert!(
                exec_telegram_tool(
                    &core,
                    &json!({
                        "action": "send_document",
                        "worker_id": "w-doc",
                        "path": bad,
                    }),
                )
                .await
                .is_err(),
                "{bad}"
            );
        }

        // Oversized reported size aborts early.
        let err = exec_telegram_tool(
            &core,
            &json!({
                "action": "send_document",
                "worker_id": "w-doc",
                "path": "artifacts/oversized.bin",
            }),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("byte cap"), "{err:#}");

        hub.shutdown().await;
    }

    #[tokio::test]
    async fn tg_send_verifies_argv_separator_null_stdin_redaction_and_capping() {
        let (base, _) = start_mock_telegram_server().await;
        let (state, hub) = setup_core_with_telegram(base, None);
        let core = state.admin_core();

        let dir = tempfile::tempdir().unwrap();
        let doc1 = dir.path().join("alpha.txt");
        let doc2 = dir.path().join("-leading-dash.txt");
        std::fs::write(&doc1, b"hello").unwrap();
        std::fs::write(&doc2, b"world").unwrap();

        let argv_dump = dir.path().join("argv.txt");
        let stdin_dump = dir.path().join("stdin.txt");
        let leak = "mht_deadbeefcafe0123456789abcdef";
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > "{argv}"
cat > "{stdin}"
printf 'ok leak={leak} tok={tok} '
python3 -c 'print("A" * 10000)' 2>/dev/null || printf '%010000d' 0
printf 'err leak={leak} tok={tok}\n' >&2
"#,
            argv = argv_dump.display(),
            stdin = stdin_dump.display(),
            leak = leak,
            tok = TEST_BOT_TOKEN,
        );
        let bin = write_executable_script(dir.path(), "tg-send-fake", &script);

        let res_raw = exec_tg_send_with_bin(
            &core,
            &json!({
                "to": "efe",
                "message": "Deploy ready",
                "files": [doc1.to_str().unwrap(), doc2.to_str().unwrap()],
                "parse_mode": "HTML",
                "no_group": true,
                "separate_message": true,
                "silent": true,
                "dry_run": true,
                "timeout_secs": 30,
            }),
            &bin,
        )
        .await
        .unwrap();

        let res: Value = serde_json::from_str(&res_raw).unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["exit_code"], 0);
        assert_eq!(res["dry_run"], true);
        assert_eq!(res["file_count"], 2);

        let stdout = res["stdout"].as_str().unwrap();
        let stderr = res["stderr"].as_str().unwrap();
        assert!(!stdout.contains(leak), "{stdout}");
        assert!(!stdout.contains(TEST_BOT_TOKEN), "{stdout}");
        assert!(stdout.len() <= TG_SEND_MAX_OUTPUT_BYTES);
        assert!(stdout.ends_with("\n[output truncated]"));
        assert!(!stderr.contains(leak), "{stderr}");
        assert!(!stderr.contains(TEST_BOT_TOKEN), "{stderr}");
        assert!(stderr.contains("[REDACTED]"));

        // Stdin was /dev/null (0 bytes).
        assert_eq!(std::fs::read(&stdin_dump).unwrap(), b"");

        // Exact argv order and `--` separator before files.
        let canon1 = std::fs::canonicalize(&doc1).unwrap();
        let canon2 = std::fs::canonicalize(&doc2).unwrap();
        let argv_lines: Vec<String> = std::fs::read_to_string(&argv_dump)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            argv_lines,
            vec![
                "--user=efe",
                "--message=Deploy ready",
                "--parse-mode=HTML",
                "--timeout=30",
                "--no-group",
                "--separate-message",
                "--silent",
                "--dry-run",
                "--",
                canon1.to_str().unwrap(),
                canon2.to_str().unwrap(),
            ]
        );

        // Also test `--chat-id` and non-zero exit redaction.
        let chat_argv_dump = dir.path().join("chat_argv.txt");
        let fail_bin = write_executable_script(
            dir.path(),
            "tg-send-fail",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf 'bad tok={TEST_BOT_TOKEN} key={leak}\\n' >&2\nexit 2\n",
                chat_argv_dump.display(),
            ),
        );
        let fail_err = exec_tg_send_with_bin(
            &core,
            &json!({ "chat_id": -100555, "message": "hi" }),
            &fail_bin,
        )
        .await
        .unwrap_err();
        let msg = fail_err.to_string();
        assert!(msg.contains("status 2"), "{msg}");
        assert!(!msg.contains(TEST_BOT_TOKEN), "{msg}");
        assert!(!msg.contains(leak), "{msg}");
        let chat_argv: Vec<String> = std::fs::read_to_string(&chat_argv_dump)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            chat_argv,
            vec!["--chat-id=-100555", "--message=hi", "--timeout=60"]
        );

        hub.shutdown().await;
    }

    #[tokio::test]
    async fn tg_send_missing_binary_and_timeout_kill() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();

        let missing_err = exec_tg_send_with_bin(
            &core,
            &json!({ "to": "efe", "message": "hi" }),
            Path::new("/nonexistent/definitely-missing-tg-send-binary"),
        )
        .await
        .unwrap_err();
        assert_eq!(missing_err.to_string(), "tg-send binary not found in PATH");

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let hang_bin = write_executable_script(
            dir.path(),
            "tg-send-hang",
            &format!(
                "#!/bin/sh\necho $$ > \"{}\"\nexec sleep 30\n",
                pid_file.display()
            ),
        );

        let err = exec_tg_send_with_timeout_for_test(
            &core,
            &json!({ "to": "efe", "message": "hang" }),
            &hang_bin,
            Duration::from_millis(250),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");

        let pid_str = std::fs::read_to_string(&pid_file).unwrap();
        let pid: libc::pid_t = pid_str.trim().parse().unwrap();
        #[cfg(unix)]
        {
            // Give the kernel a brief moment to finalize zombie reaping after SIGKILL+wait.
            let mut alive = true;
            for _ in 0..20 {
                let rc = unsafe { libc::kill(pid, 0) };
                if rc != 0 {
                    alive = false;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!alive, "timed out child pid {pid} must be dead");
        }
    }

    #[tokio::test]
    async fn tg_send_validation_and_secret_rejections() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();
        let dir = tempfile::tempdir().unwrap();
        let ok_bin = write_executable_script(dir.path(), "tg-send-ok", "#!/bin/sh\nexit 0\n");

        let env_file = dir.path().join(".env");
        std::fs::write(&env_file, "SECRET=1").unwrap();
        let link_to_env = dir.path().join("doc.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&env_file, &link_to_env).unwrap();
        let huge = dir.path().join("huge.bin");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(MAX_DOCUMENT_BYTES as u64 + 1)
            .unwrap();
        let ok_file = dir.path().join("ok.txt");
        std::fs::write(&ok_file, b"ok").unwrap();

        let eleven_files: Vec<String> = (0..11)
            .map(|_| ok_file.to_str().unwrap().to_string())
            .collect();

        for bad_args in [
            json!({}),
            json!({ "message": "   " }),
            json!({ "message": "-" }),
            json!({ "message": " - " }),
            json!({ "to": "efe", "chat_id": 123, "message": "hi" }),
            json!({ "to": "efe\n--token=x", "message": "hi" }),
            json!({ "to": "-flag", "message": "hi" }),
            json!({ "message": "hi", "parse_mode": "Plain" }),
            json!({ "message": "hi", "config": "/etc/passwd" }),
            json!({ "message": "hi", "env": "x" }),
            json!({ "message": "hi", "token": "x" }),
            json!({ "message": "hi", "api_url": "http://evil" }),
            json!({ "message": "hi", "message_file": "/etc/passwd" }),
            json!({ "files": eleven_files }),
            json!({ "files": [env_file.to_str().unwrap()] }),
            #[cfg(unix)]
            json!({ "files": [link_to_env.to_str().unwrap()] }),
            json!({ "files": [dir.path().to_str().unwrap()] }),
            json!({ "files": [huge.to_str().unwrap()] }),
        ] {
            assert!(
                exec_tg_send_with_bin(&core, &bad_args, &ok_bin)
                    .await
                    .is_err(),
                "expected rejection for {bad_args}"
            );
        }

        // Negative numeric string in `to` (group/supergroup chat_id) is allowed.
        exec_tg_send_with_bin(
            &core,
            &json!({ "to": "-10012345", "message": "hi" }),
            &ok_bin,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn tg_send_worker_staging_preserves_basenames_isolates_and_cleans_up() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();

        let mut files = HashMap::new();
        files.insert("a/report.pdf".to_string(), b"first-pdf".to_vec());
        files.insert("b/report.pdf".to_string(), b"second-pdf".to_vec());
        let _worker = attach_mock_worker(&state, "w-stage", files, HashMap::new()).await;

        let dir = tempfile::tempdir().unwrap();
        let stage_bin = write_executable_script(
            dir.path(),
            "tg-send-stage",
            r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then shift; break; fi
  shift
done
f1="$1"
f2="$2"
[ "$(basename "$f1")" = "report.pdf" ]
[ "$(basename "$f2")" = "report.pdf" ]
[ "$f1" != "$f2" ]
[ "$(cat "$f1")" = "first-pdf" ]
[ "$(cat "$f2")" = "second-pdf" ]
stage_root="$(dirname "$(dirname "$f1")")"
mode="$(stat -c '%a' "$stage_root")"
[ "$mode" = "700" ]
printf '%s' "$stage_root"
"#,
        );

        let out_raw = exec_tg_send_with_bin(
            &core,
            &json!({
                "to": "efe",
                "worker_id": "w-stage",
                "files": ["a/report.pdf", "b/report.pdf"],
                "message": "two reports",
            }),
            &stage_bin,
        )
        .await
        .unwrap();
        let out: Value = serde_json::from_str(&out_raw).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["file_count"], 2);
        let stage_root = out["stdout"].as_str().unwrap();
        assert!(
            !Path::new(stage_root).exists(),
            "staging tempdir `{stage_root}` must be removed on exit"
        );
    }

    #[tokio::test]
    async fn tg_send_redacts_secrets_in_message_argv() {
        let (base, _) = start_mock_telegram_server().await;
        let (state, hub) = setup_core_with_telegram(base, None);
        let core = state.admin_core();

        let dir = tempfile::tempdir().unwrap();
        let argv_dump = dir.path().join("argv.txt");
        let bin = write_executable_script(
            dir.path(),
            "tg-send-argv",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
                argv_dump.display()
            ),
        );
        let leak = "mht_deadbeefcafe0123456789abcdef";
        exec_tg_send_with_bin(
            &core,
            &json!({
                "to": "efe",
                "message": format!("status tok={TEST_BOT_TOKEN} key={leak}"),
            }),
            &bin,
        )
        .await
        .unwrap();

        let argv = std::fs::read_to_string(&argv_dump).unwrap();
        assert!(!argv.contains(TEST_BOT_TOKEN), "{argv}");
        assert!(!argv.contains(leak), "{argv}");
        assert!(
            argv.lines()
                .any(|l| l == "--message=status tok=[REDACTED] key=[REDACTED]"),
            "{argv}"
        );
        hub.shutdown().await;
    }

    #[test]
    fn only_registered_recipients_skip_approval() {
        let book = json!({ "users": {
            "ayse": { "chat_id": "1001" },
            "grup": { "chat_id": -1002 },
        }});
        let ok = |args: Value| recipients_registered_in(&args, || Some(book.clone()));
        for args in [
            json!({ "message": "m" }),
            json!({ "to": null, "chat_id": null }),
            json!({ "to": "ayse" }),
            json!({ "to": " ayse , grup" }),
            json!({ "to": "ALL" }),
            json!({ "to": "1001" }),
            json!({ "chat_id": 1001 }),
            json!({ "chat_id": -1002 }),
        ] {
            assert!(ok(args.clone()), "{args}");
        }
        for args in [
            json!({ "to": "mallory" }),
            json!({ "to": "@ayse" }),
            json!({ "to": "ayse,999" }),
            json!({ "to": "," }),
            json!({ "to": 1001 }),
            json!({ "chat_id": 999 }),
            json!({ "to": "ayse", "chat_id": 1001 }),
        ] {
            assert!(!ok(args.clone()), "{args}");
        }
        // Without a readable address book only the default recipient is trusted.
        assert!(!recipients_registered_in(&json!({ "to": "ayse" }), || None));
        assert!(recipients_registered_in(&json!({}), || None));
    }

    #[tokio::test]
    async fn tg_send_worker_path_rejects_sensitive_dirs_and_virtual_fs() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let core = state.admin_core();
        let _worker = attach_mock_worker(&state, "w-sec", HashMap::new(), HashMap::new()).await;

        let dir = tempfile::tempdir().unwrap();
        let ok_bin = write_executable_script(dir.path(), "tg-send-ok", "#!/bin/sh\nexit 0\n");

        for bad in [
            "/home/user/.ssh/id_rsa",
            "../.aws/credentials",
            "/home/user/.gnupg/secring.gpg",
            "a/b/../.ssh/id_ed25519",
            ".ssh/../innocent.txt",
            "/proc/self/environ",
            "/foo/../proc/self/environ",
            "/proc/self/../../etc/passwd",
            "/sys/kernel/notes",
            "/dev/null",
            "/home/user/.local/share/tg-send/config.toml",
            ".local/./share/tg-send/tok",
            "../.local/share/mini_harness/mini_harness.db",
            "/home/user/.config/mini_harness/serve.toml",
            "/home/user/.config/tg-send/config.toml",
            "/home/user/.codex/auth.json",
            ".config/./gh/hosts.yml",
            "x/../.git-credentials",
        ] {
            let err = validate_worker_path(bad).unwrap_err();
            assert!(
                err.to_string().contains("protected or secret"),
                "expected rejection for `{bad}`: {err:#}"
            );
            assert!(
                exec_tg_send_with_bin(
                    &core,
                    &json!({ "to": "efe", "worker_id": "w-sec", "files": [bad] }),
                    &ok_bin,
                )
                .await
                .is_err(),
                "expected tg_send rejection for worker path `{bad}`"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tg_send_local_symlink_checks_both_raw_and_canonical_and_passes_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("dedicated_state");
        std::fs::create_dir(&state_dir).unwrap();
        let token_path = state_dir.join("tokens.json");

        let state = Arc::new(FleetState::new(
            FleetServerConfig {
                token_store_path: Some(token_path.clone()),
                ..FleetServerConfig::default()
            },
            None,
        ));
        if !token_path.exists() {
            std::fs::write(&token_path, "{}").unwrap();
        }
        let core = state.admin_core();

        let real_doc = dir.path().join("real_report.pdf");
        std::fs::write(&real_doc, b"%PDF-1.4\nhello").unwrap();

        // Secret-named symlink pointing to a harmless file must be rejected.
        let secret_named_link = dir.path().join(".env");
        std::os::unix::fs::symlink(&real_doc, &secret_named_link).unwrap();
        let err = validate_local_file(&core, secret_named_link.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("protected or secret"), "{err:#}");

        // Symlink inside dedicated state dir pointing to a harmless file must be rejected.
        let state_link = state_dir.join("innocent_link.pdf");
        std::os::unix::fs::symlink(&real_doc, &state_link).unwrap();
        let err = validate_local_file(&core, state_link.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("protected or secret"), "{err:#}");

        // Harmless symlink pointing to harmless file succeeds and passes canonical path to tg-send.
        let alias_link = dir.path().join("alias_report.pdf");
        std::os::unix::fs::symlink(&real_doc, &alias_link).unwrap();
        let argv_dump = dir.path().join("argv.txt");
        let bin = write_executable_script(
            dir.path(),
            "tg-send-canon",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
                argv_dump.display()
            ),
        );
        exec_tg_send_with_bin(
            &core,
            &json!({
                "to": "efe",
                "files": [alias_link.to_str().unwrap()],
            }),
            &bin,
        )
        .await
        .unwrap();

        let canon_doc = std::fs::canonicalize(&real_doc).unwrap();
        let argv_lines: Vec<String> = std::fs::read_to_string(&argv_dump)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            argv_lines,
            vec![
                "--user=efe",
                "--timeout=60",
                "--",
                canon_doc.to_str().unwrap()
            ]
        );
    }
}
