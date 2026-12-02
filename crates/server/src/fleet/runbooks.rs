//! Server-side saved commands / runbooks (F14).
//!
//! Parameterized shell command templates stored as `runbooks.json` next to `tokens.json`
//! (memory-only when no token store path is configured). Parameter values are always
//! single-quote shell-escaped (`'` -> `'\''`) during rendering so user-supplied parameters
//! cannot inject shell syntax.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::fleet::proto::{Selector, random_hex};

const RUNBOOK_FORMAT: u32 = 1;
pub const MAX_RUNBOOK_NAME_LEN: usize = 80;
pub const MAX_RUNBOOK_DESC_LEN: usize = 2000;
pub const MAX_RUNBOOK_CMD_BYTES: usize = 16 * 1024;
pub const MAX_RUNBOOK_PARAMS: usize = 16;
pub const MAX_PARAM_NAME_LEN: usize = 32;
pub const MAX_PARAM_VALUE_BYTES: usize = 1024;
pub const MAX_PARAM_CHOICES: usize = 64;

static TEMP_SAVE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunbookError {
    Invalid(String),
    NotFound(String),
    Io(String),
}

impl std::fmt::Display for RunbookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(msg) | Self::NotFound(msg) | Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RunbookError {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunbookParam {
    pub name: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub choices: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Runbook {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub command: String,
    #[serde(default)]
    pub params: Vec<RunbookParam>,
    pub selector: String,
    #[serde(default)]
    pub allow_selector_override: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_parallel: Option<usize>,
    pub created_by: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub last_run_ms: Option<u64>,
    #[serde(default)]
    pub last_bulk_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RunbookInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub command: String,
    #[serde(default)]
    pub params: Vec<RunbookParam>,
    pub selector: String,
    #[serde(default)]
    pub allow_selector_override: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_parallel: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RunbooksFile {
    version: u32,
    runbooks: Vec<Runbook>,
}

struct Inner {
    runbooks: HashMap<String, Runbook>,
}

/// Thread-safe store of parameterized runbooks with optional atomic JSON persistence.
pub struct RunbookStore {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
}

/// Default runbooks path next to the token store: `<dir of tokens.json>/runbooks.json`.
pub fn default_runbooks_path_for(token_store: &Path) -> PathBuf {
    token_store
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("runbooks.json"))
        .unwrap_or_else(|| PathBuf::from("runbooks.json"))
}

/// Checks `^[a-z_][a-z0-9_]{0,31}$` without regex dependencies.
pub fn is_valid_param_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PARAM_NAME_LEN {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// POSIX single-quote shell escaping (`'` -> `'\''`).
pub fn shell_quote(val: &str) -> String {
    let mut out = String::with_capacity(val.len() + 2);
    out.push('\'');
    for ch in val.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn validate_param_value(name: &str, val: &str) -> Result<(), String> {
    if val.len() > MAX_PARAM_VALUE_BYTES {
        return Err(format!(
            "value for parameter `{name}` exceeds {MAX_PARAM_VALUE_BYTES} bytes"
        ));
    }
    if val.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err(format!(
            "value for parameter `{name}` must not contain NUL or newline characters"
        ));
    }
    Ok(())
}

fn validate_placeholders(
    command: &str,
    declared: &HashSet<&str>,
) -> Result<(HashSet<String>, Vec<String>), String> {
    let mut used: HashSet<String> = HashSet::new();
    let mut rest = command;
    while let Some(start) = rest.find("{{") {
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            return Err("unclosed placeholder `{{` in command template".to_string());
        };
        let name = &after_open[..end];
        if !is_valid_param_name(name) {
            return Err(format!("invalid placeholder `{{{{{name}}}}}` in command"));
        }
        if !declared.contains(name) {
            return Err(format!("unknown placeholder `{{{{{name}}}}}` in command"));
        }
        let offset = command.len() - rest.len() + start;
        if !is_unquoted_context(&command[..offset]) {
            return Err(format!(
                "placeholder `{{{{{name}}}}}` must not be inside quotes, backticks or after a backslash (values are shell-quoted automatically)"
            ));
        }
        used.insert(name.to_string());
        rest = &after_open[end + 2..];
    }
    let single_brace = find_single_brace_placeholders(command, declared);
    Ok((used, single_brace))
}

/// Finds `{{...}}`-style mistakes written with single braces: `{name}` occurrences whose
/// content matches a declared parameter name (they stay literal instead of being
/// substituted; the correct syntax is `{{name}}`). Shell constructs such as `{a,b}` brace
/// expansion or `awk '{print $1}'` are left alone.
fn find_single_brace_placeholders(command: &str, declared: &HashSet<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes = command.as_bytes();
    let mut i = 0usize;
    while let Some(pos) = command[i..].find('{') {
        let abs = i + pos;
        if bytes[abs..].starts_with(b"{{") {
            // Skip the whole double-brace placeholder (already validated above).
            match command[abs + 2..].find("}}") {
                Some(end_rel) => i = abs + 2 + end_rel + 2,
                None => break,
            }
            continue;
        }
        match command[abs + 1..].find('}') {
            Some(end_rel) => {
                let name = &command[abs + 1..abs + 1 + end_rel];
                if is_valid_param_name(name) && declared.contains(name) {
                    out.push(name.to_string());
                }
                i = abs + 1 + end_rel + 1;
            }
            None => break,
        }
    }
    out
}

/// Whether the shell would read the text right after `prefix` outside any quoting.
///
/// Substituted values are wrapped in single quotes, which only neutralizes them in an unquoted
/// context: inside `"..."` or backticks the quotes become literal and `$(...)` in a value would
/// run. So placeholders are only allowed where this returns true.
fn is_unquoted_context(prefix: &str) -> bool {
    let mut single = false;
    let mut double = false;
    let mut backtick = false;
    let mut escaped = false;
    for ch in prefix.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !single => escaped = true,
            '\'' if !double && !backtick => single = !single,
            '"' if !single => double = !double,
            '`' if !single => backtick = !backtick,
            _ => {}
        }
    }
    !single && !double && !backtick && !escaped
}

struct ValidatedInput {
    name: String,
    description: String,
    command: String,
    params: Vec<RunbookParam>,
    selector: String,
    allow_selector_override: bool,
    timeout_ms: Option<u64>,
    max_parallel: Option<usize>,
}

fn validate_input(input: RunbookInput) -> Result<ValidatedInput, String> {
    let name = input.name.trim().to_string();
    if name.is_empty() || name.chars().count() > MAX_RUNBOOK_NAME_LEN {
        return Err(format!(
            "runbook name must be 1..={MAX_RUNBOOK_NAME_LEN} characters"
        ));
    }
    if name.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err("runbook name must not contain NUL or newline characters".to_string());
    }
    if input.description.chars().count() > MAX_RUNBOOK_DESC_LEN {
        return Err(format!(
            "description must be at most {MAX_RUNBOOK_DESC_LEN} characters"
        ));
    }
    if input.command.trim().is_empty() || input.command.len() > MAX_RUNBOOK_CMD_BYTES {
        return Err(format!(
            "command template must be 1..={MAX_RUNBOOK_CMD_BYTES} bytes and non-empty"
        ));
    }
    let selector = input.selector.trim().to_string();
    Selector::parse(&selector).map_err(|e| format!("invalid selector: {e}"))?;

    if input.params.len() > MAX_RUNBOOK_PARAMS {
        return Err(format!("at most {MAX_RUNBOOK_PARAMS} parameters allowed"));
    }

    let mut seen_names = HashSet::with_capacity(input.params.len());
    for p in &input.params {
        if !is_valid_param_name(&p.name) {
            return Err(format!(
                "invalid parameter name `{}` (must match ^[a-z_][a-z0-9_]{{0,31}}$)",
                p.name
            ));
        }
        if !seen_names.insert(p.name.as_str()) {
            return Err(format!("duplicate parameter `{}`", p.name));
        }
        if let Some(ref choices) = p.choices {
            if choices.len() > MAX_PARAM_CHOICES {
                return Err(format!(
                    "parameter `{}` exceeds {MAX_PARAM_CHOICES} choices",
                    p.name
                ));
            }
            for choice in choices {
                validate_param_value(&p.name, choice)?;
            }
        }
        if let Some(ref def) = p.default {
            validate_param_value(&p.name, def)?;
            if let Some(ref choices) = p.choices
                && !choices.iter().any(|c| c == def)
            {
                return Err(format!(
                    "default value for parameter `{}` is not in choices",
                    p.name
                ));
            }
        }
    }

    let (used_placeholders, single_brace) = validate_placeholders(&input.command, &seen_names)?;

    // D5 (b) first: `{name}` stays literal; the correct placeholder syntax is `{{name}}`.
    // (This must run before the unused-parameter check, which would otherwise shadow the
    // single-brace mistake with a less precise error.)
    if !single_brace.is_empty() {
        let name = &single_brace[0];
        return Err(format!(
            "placeholder `{name}` is written with single braces `{{{name}}}` and would stay literal; use double braces `{{{{{name}}}}}`"
        ));
    }

    // D5 (a): every declared parameter must be referenced by a `{{name}}` placeholder,
    // otherwise the supplied values would silently never appear in the command.
    let mut unused: Vec<&str> = seen_names
        .iter()
        .filter(|n| !used_placeholders.contains(**n))
        .copied()
        .collect();
    if !unused.is_empty() {
        // Deterministic message regardless of HashSet iteration order.
        unused.sort_unstable();
        return Err(format!(
            "declared parameter(s) {} not referenced by any {{{{name}}}} placeholder in the command; remove them or use {{{{{}}}}} in the template",
            unused.join(", "),
            unused[0]
        ));
    }

    Ok(ValidatedInput {
        name,
        description: input.description,
        command: input.command,
        params: input.params,
        selector,
        allow_selector_override: input.allow_selector_override,
        timeout_ms: input.timeout_ms,
        max_parallel: input.max_parallel,
    })
}

impl RunbookStore {
    /// In-memory runbook store (nothing is written to disk).
    pub fn memory() -> Self {
        Self {
            path: None,
            inner: Mutex::new(Inner {
                runbooks: HashMap::new(),
            }),
        }
    }

    /// Opens (or creates lazily) the runbook store at `path`, loading any existing records.
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = path.into();
        let mut runbooks = HashMap::new();
        match std::fs::read(&path) {
            Ok(bytes) if !bytes.iter().all(u8::is_ascii_whitespace) => {
                let file: RunbooksFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("failed to parse runbook store {path:?}"))?;
                for rb in file.runbooks {
                    runbooks.insert(rb.id.clone(), rb);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read runbook store {path:?}"));
            }
        }
        Ok(Self {
            path: Some(path),
            inner: Mutex::new(Inner { runbooks }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("runbook store lock poisoned")
    }

    fn save_to_disk(&self, inner: &Inner) -> anyhow::Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let mut runbooks: Vec<Runbook> = inner.runbooks.values().cloned().collect();
        runbooks.sort_by(|a, b| a.created_ms.cmp(&b.created_ms).then(a.id.cmp(&b.id)));
        let payload = RunbooksFile {
            version: RUNBOOK_FORMAT,
            runbooks,
        };
        let mut json =
            serde_json::to_vec_pretty(&payload).context("failed to serialize runbook store")?;
        json.push(b'\n');
        write_atomic_secure(path, &json)
    }

    pub fn list(&self) -> Vec<Runbook> {
        let inner = self.lock();
        let mut out: Vec<Runbook> = inner.runbooks.values().cloned().collect();
        out.sort_by(|a, b| a.created_ms.cmp(&b.created_ms).then(a.id.cmp(&b.id)));
        out
    }

    pub fn get(&self, id: &str) -> Option<Runbook> {
        self.lock().runbooks.get(id).cloned()
    }

    pub fn create(&self, input: RunbookInput, created_by: &str) -> Result<Runbook, RunbookError> {
        let valid = validate_input(input).map_err(RunbookError::Invalid)?;
        let now = now_ms();
        let mut inner = self.lock();
        let mut id = format!("rb_{}", random_hex(6));
        while inner.runbooks.contains_key(&id) {
            id = format!("rb_{}", random_hex(6));
        }
        let rb = Runbook {
            id: id.clone(),
            name: valid.name,
            description: valid.description,
            command: valid.command,
            params: valid.params,
            selector: valid.selector,
            allow_selector_override: valid.allow_selector_override,
            timeout_ms: valid.timeout_ms,
            max_parallel: valid.max_parallel,
            created_by: created_by.to_string(),
            created_ms: now,
            updated_ms: now,
            last_run_ms: None,
            last_bulk_id: None,
        };
        inner.runbooks.insert(id.clone(), rb.clone());
        if let Err(err) = self.save_to_disk(&inner) {
            inner.runbooks.remove(&id);
            return Err(RunbookError::Io(format!("{err:#}")));
        }
        Ok(rb)
    }

    pub fn update(&self, id: &str, input: RunbookInput) -> Result<Runbook, RunbookError> {
        let valid = validate_input(input).map_err(RunbookError::Invalid)?;
        let now = now_ms();
        let mut inner = self.lock();
        let Some(prev) = inner.runbooks.get(id).cloned() else {
            return Err(RunbookError::NotFound(format!("runbook `{id}` not found")));
        };
        let mut updated = prev.clone();
        updated.name = valid.name;
        updated.description = valid.description;
        updated.command = valid.command;
        updated.params = valid.params;
        updated.selector = valid.selector;
        updated.allow_selector_override = valid.allow_selector_override;
        updated.timeout_ms = valid.timeout_ms;
        updated.max_parallel = valid.max_parallel;
        updated.updated_ms = now.max(prev.updated_ms);
        inner.runbooks.insert(id.to_string(), updated.clone());
        if let Err(err) = self.save_to_disk(&inner) {
            inner.runbooks.insert(id.to_string(), prev);
            return Err(RunbookError::Io(format!("{err:#}")));
        }
        Ok(updated)
    }

    pub fn delete(&self, id: &str) -> Result<bool, RunbookError> {
        let mut inner = self.lock();
        let Some(prev) = inner.runbooks.remove(id) else {
            return Ok(false);
        };
        if let Err(err) = self.save_to_disk(&inner) {
            inner.runbooks.insert(id.to_string(), prev);
            return Err(RunbookError::Io(format!("{err:#}")));
        }
        Ok(true)
    }

    pub fn mark_run(&self, id: &str, bulk_id: &str) -> Result<bool, RunbookError> {
        let now = now_ms();
        let mut inner = self.lock();
        let Some(prev) = inner.runbooks.get(id).cloned() else {
            return Ok(false);
        };
        let mut updated = prev.clone();
        updated.last_run_ms = Some(now);
        updated.last_bulk_id = Some(bulk_id.to_string());
        inner.runbooks.insert(id.to_string(), updated);
        if let Err(err) = self.save_to_disk(&inner) {
            inner.runbooks.insert(id.to_string(), prev);
            return Err(RunbookError::Io(format!("{err:#}")));
        }
        Ok(true)
    }

    /// Renders `rb.command` with `values`, shell-quoting each substituted value in single quotes.
    pub fn render(&self, rb: &Runbook, values: &HashMap<String, String>) -> Result<String, String> {
        for key in values.keys() {
            if !rb.params.iter().any(|p| p.name == *key) {
                return Err(format!("unknown parameter `{key}`"));
            }
        }

        let mut resolved: HashMap<&str, String> = HashMap::with_capacity(rb.params.len());
        for param in &rb.params {
            let val = match values.get(&param.name) {
                Some(v) => v.clone(),
                None => match &param.default {
                    Some(d) => d.clone(),
                    None if param.required => {
                        return Err(format!("missing required parameter `{}`", param.name));
                    }
                    None => String::new(),
                },
            };
            validate_param_value(&param.name, &val)?;
            if let Some(ref choices) = param.choices
                && !choices.iter().any(|c| c == &val)
            {
                return Err(format!(
                    "invalid value for parameter `{}`: not in allowed choices",
                    param.name
                ));
            }
            resolved.insert(param.name.as_str(), val);
        }

        let mut out = String::with_capacity(rb.command.len());
        let mut rest = rb.command.as_str();
        while let Some(start) = rest.find("{{") {
            out.push_str(&rest[..start]);
            let after_open = &rest[start + 2..];
            let Some(end) = after_open.find("}}") else {
                return Err("unclosed placeholder `{{` in command template".to_string());
            };
            let name = &after_open[..end];
            let Some(val) = resolved.get(name) else {
                return Err(format!("unknown placeholder `{{{{{name}}}}}` in command"));
            };
            out.push_str(&shell_quote(val));
            rest = &after_open[end + 2..];
        }
        out.push_str(rest);
        Ok(out)
    }
}

fn write_atomic_secure(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)
                .with_context(|| format!("failed to create runbook store directory {p:?}"))?;
            p
        }
        _ => Path::new("."),
    };

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("runbooks.json");
    let seq = TEMP_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res = (|| -> anyhow::Result<()> {
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to open temp runbook store {tmp_path:?}"))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("failed to rename {tmp_path:?} to {path:?}"))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn basic_input() -> RunbookInput {
        RunbookInput {
            name: "Echo message".to_string(),
            description: "Prints a message".to_string(),
            command: "echo {{msg}}".to_string(),
            params: vec![RunbookParam {
                name: "msg".to_string(),
                label: Some("Message".to_string()),
                default: None,
                required: true,
                choices: None,
            }],
            selector: "all".to_string(),
            allow_selector_override: false,
            timeout_ms: Some(5000),
            max_parallel: Some(4),
        }
    }

    #[test]
    fn render_shell_quotes_injection_payload() {
        let store = RunbookStore::memory();
        let rb = store.create(basic_input(), "admin").unwrap();
        assert!(rb.id.starts_with("rb_") && rb.id.len() == 15);

        let mut values = HashMap::new();
        values.insert("msg".to_string(), "a'; rm -rf / #".to_string());
        let rendered = store.render(&rb, &values).unwrap();
        assert_eq!(rendered, "echo 'a'\\''; rm -rf / #'");
    }

    #[test]
    fn render_rejects_newline_and_nul_and_oversized() {
        let store = RunbookStore::memory();
        let rb = store.create(basic_input(), "admin").unwrap();

        for bad in ["line1\nline2", "line1\rline2", "a\0b"] {
            let mut values = HashMap::new();
            values.insert("msg".to_string(), bad.to_string());
            assert!(
                store.render(&rb, &values).is_err(),
                "expected error for {bad:?}"
            );
        }

        let mut too_big = HashMap::new();
        too_big.insert("msg".to_string(), "x".repeat(MAX_PARAM_VALUE_BYTES + 1));
        assert!(store.render(&rb, &too_big).is_err());
    }

    #[test]
    fn render_enforces_choices_required_default_and_unknown_keys() {
        let store = RunbookStore::memory();
        let rb = store
            .create(
                RunbookInput {
                    name: "Deploy".to_string(),
                    description: String::new(),
                    command: "deploy {{env}} {{flag}} {{opt}}".to_string(),
                    params: vec![
                        RunbookParam {
                            name: "env".to_string(),
                            label: None,
                            default: None,
                            required: true,
                            choices: Some(vec!["staging".into(), "prod".into()]),
                        },
                        RunbookParam {
                            name: "flag".to_string(),
                            label: None,
                            default: Some("dry-run".into()),
                            required: true,
                            choices: None,
                        },
                        RunbookParam {
                            name: "opt".to_string(),
                            label: None,
                            default: None,
                            required: false,
                            choices: None,
                        },
                    ],
                    selector: "tag:web".to_string(),
                    allow_selector_override: true,
                    timeout_ms: None,
                    max_parallel: None,
                },
                "admin",
            )
            .unwrap();

        // Missing required `env`
        assert!(store.render(&rb, &HashMap::new()).is_err());

        // Invalid choice
        let mut bad_choice = HashMap::new();
        bad_choice.insert("env".to_string(), "dev".to_string());
        assert!(store.render(&rb, &bad_choice).is_err());

        // Unknown key in values
        let mut unknown_key = HashMap::new();
        unknown_key.insert("env".to_string(), "staging".to_string());
        unknown_key.insert("extra".to_string(), "x".to_string());
        assert!(store.render(&rb, &unknown_key).is_err());

        // Valid: `env` supplied, `flag` uses default, `opt` missing & optional -> ''
        let mut ok_vals = HashMap::new();
        ok_vals.insert("env".to_string(), "prod".to_string());
        let cmd = store.render(&rb, &ok_vals).unwrap();
        assert_eq!(cmd, "deploy 'prod' 'dry-run' ''");
    }

    #[test]
    fn create_rejects_unknown_placeholder_and_bad_param_names() {
        let store = RunbookStore::memory();

        let mut unknown_ph = basic_input();
        unknown_ph.command = "echo {{msg}} {{missing}}".to_string();
        assert!(store.create(unknown_ph, "admin").is_err());

        let mut unclosed_ph = basic_input();
        unclosed_ph.command = "echo {{msg".to_string();
        assert!(store.create(unclosed_ph, "admin").is_err());

        let mut bad_name = basic_input();
        bad_name.params[0].name = "1bad".to_string();
        bad_name.command = "echo {{1bad}}".to_string();
        assert!(store.create(bad_name, "admin").is_err());

        let mut bad_sel = basic_input();
        bad_sel.selector = "tag:".to_string();
        assert!(store.create(bad_sel, "admin").is_err());

        // D5 (a): declared but unused parameter is rejected (value would never be substituted)
        let mut unused_param = basic_input();
        unused_param.params.push(RunbookParam {
            name: "unused_1".to_string(),
            label: None,
            default: None,
            required: false,
            choices: None,
        });
        let err = store.create(unused_param, "admin").unwrap_err().to_string();
        assert!(err.contains("unused_1"), "{err}");
        assert!(err.contains("not referenced"), "{err}");
    }

    #[test]
    fn create_rejects_single_brace_placeholder_of_declared_param() {
        let store = RunbookStore::memory();

        // D5 (b): `{who}` stays literal; must be `{{who}}`.
        let mut single_brace = basic_input();
        single_brace.params[0].name = "who".to_string();
        single_brace.command = "echo hello {who}".to_string();
        let err = store.create(single_brace, "admin").unwrap_err().to_string();
        // Must be the single-brace error specifically (not the shadowing
        // unused-parameter error, which also mentions `{who}` and `{{who}}`).
        assert!(err.contains("single braces"), "{err}");
        assert!(err.contains("{who}"), "{err}");
        assert!(err.contains("{{who}}"), "{err}");

        // Correct syntax still works.
        let mut double_brace = basic_input();
        double_brace.params[0].name = "who".to_string();
        double_brace.command = "echo hello {{who}}".to_string();
        assert!(store.create(double_brace, "admin").is_ok());

        // Shell constructs that only look like placeholders are fine when the name
        // is not a declared parameter: brace expansion and awk-style scripts.
        let mut shell_braces = basic_input();
        shell_braces.params[0].name = "msg".to_string();
        shell_braces.command = "echo {{msg}}; awk '{print $1}' <<< 'a b'; echo {a,b}".to_string();
        assert!(store.create(shell_braces, "admin").is_ok());

        // Undeclared single-brace names are left alone (literal shell syntax).
        let mut literal = basic_input();
        literal.command = "echo {{msg}} {undeclared_name}".to_string();
        assert!(store.create(literal, "admin").is_ok());
    }

    #[test]
    fn persistence_round_trip_crud_and_mark_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("runbooks.json");

        let created_id = {
            let store = RunbookStore::open(&path).unwrap();
            assert!(store.list().is_empty());
            let rb = store.create(basic_input(), "alice").unwrap();
            assert_eq!(rb.created_by, "alice");
            assert!(store.mark_run(&rb.id, "b-123").unwrap());
            rb.id
        };

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reopened = RunbookStore::open(&path).unwrap();
        let loaded = reopened.get(&created_id).expect("persisted runbook");
        assert_eq!(loaded.name, "Echo message");
        assert_eq!(loaded.last_bulk_id.as_deref(), Some("b-123"));
        assert!(loaded.last_run_ms.is_some());

        let mut updated_in = basic_input();
        updated_in.name = "Echo v2".to_string();
        updated_in.command = "printf '%s' {{msg}}".to_string();
        let updated = reopened.update(&created_id, updated_in).unwrap();
        assert_eq!(updated.name, "Echo v2");
        assert!(updated.updated_ms >= updated.created_ms);

        assert!(reopened.delete(&created_id).unwrap());
        assert!(!reopened.delete(&created_id).unwrap());
        assert!(RunbookStore::open(&path).unwrap().list().is_empty());
    }

    #[test]
    fn placeholders_inside_quotes_are_rejected() {
        let declared: HashSet<&str> = ["x"].into_iter().collect();
        assert!(validate_placeholders("echo {{x}} done", &declared).is_ok());
        assert!(validate_placeholders("echo 'a' {{x}} \"b\"", &declared).is_ok());
        for bad in [
            "echo \"{{x}}\"",
            "echo '{{x}}'",
            "echo `{{x}}`",
            "echo \"a $( {{x}} )\"",
            "echo \\{{x}}",
        ] {
            assert!(validate_placeholders(bad, &declared).is_err(), "{bad}");
        }
        // Escaped quote does not open a string.
        assert!(validate_placeholders("echo \\\" {{x}}", &declared).is_ok());
    }
}
