//! Worker local policy (G14): schema, a minimal TOML/JSON loader, path globs, named actions
//! executed without a shell, and Ed25519-signed policy update envelopes.
//!
//! Everything here is fail closed: unknown fields, unsupported TOML syntax and ambiguous
//! values are load errors, never silently ignored.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use ring::signature::{ED25519, Ed25519KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::fleet::proto::{b64_decode, b64_encode, random_hex};

pub const POLICY_MAX_BYTES: usize = 256 * 1024;
pub const POLICY_PAYLOAD_TYPE: &str = "application/vnd.mini-harness.worker-policy+toml";
const SIGN_DOMAIN: &[u8] = b"MHPOLICYv1";
/// Tolerated clock skew for `issued_at` in the future.
pub const CLOCK_SKEW_SECS: u64 = 300;
pub const ACTION_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const ACTION_PATH_ENV: &str = "/usr/sbin:/usr/bin:/sbin:/bin";
const DEFAULT_CHARSET: &str = "A-Za-z0-9._-";
const DEFAULT_STRING_MAX_LEN: usize = 256;

pub const CAP_SHELL: &str = "shell";
pub const CAP_FILES_READ: &str = "files.read";
pub const CAP_FILES_WRITE: &str = "files.write";
pub const CAP_ACTION_PREFIX: &str = "action:";

fn default_version() -> u32 {
    1
}
fn default_max_lease_ttl() -> u64 {
    3600
}
fn default_require_lease() -> Vec<String> {
    vec![
        CAP_SHELL.to_string(),
        CAP_FILES_READ.to_string(),
        CAP_FILES_WRITE.to_string(),
    ]
}
fn default_timeout() -> u64 {
    60
}
fn default_max_len() -> usize {
    DEFAULT_STRING_MAX_LEN
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPolicy {
    #[serde(default = "default_version")]
    pub version: u32,
    /// Monotonic; signed updates must increase it.
    pub serial: u64,
    #[serde(default)]
    pub allow_free_exec: bool,
    #[serde(default)]
    pub allow_free_shell: bool,
    #[serde(default)]
    pub allow_free_files: bool,
    /// Opt-in for signed L3 path-scoped TaskLease v2 grants outside the worker root.
    #[serde(default)]
    pub allow_scope_leases: bool,
    #[serde(default = "default_max_lease_ttl")]
    pub max_lease_ttl_secs: u64,
    /// Capabilities that additionally need an active task lease (G15).
    #[serde(default = "default_require_lease")]
    pub require_lease: Vec<String>,
    /// Base64 Ed25519 public keys. When non-empty, lease grants must be signed by one of them.
    #[serde(default)]
    pub lease_keys: Vec<String>,
    #[serde(default)]
    pub paths: PathRules,
    #[serde(default)]
    pub actions: BTreeMap<String, NamedAction>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathRules {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
    /// Always wins over `read` / `write` / `allow_free_files`.
    #[serde(default)]
    pub deny: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedAction {
    pub capability: String,
    /// `{name}` placeholders must be whole argv elements.
    pub argv: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub params: BTreeMap<String, ParamSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PathAccess {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum ParamSpec {
    String {
        /// Character class body, e.g. `a-z0-9._-` (default `A-Za-z0-9._-`).
        #[serde(default)]
        charset: Option<String>,
        /// Whole-value wildcard (`*`, `?`), e.g. `app-*.service`.
        #[serde(default)]
        pattern: Option<String>,
        #[serde(default = "default_max_len")]
        max_len: usize,
        #[serde(default)]
        allow_dash: bool,
    },
    Int {
        min: i64,
        max: i64,
        /// Needed to pass negative numbers (they look like flags).
        #[serde(default)]
        allow_dash: bool,
    },
    Path {
        access: PathAccess,
        glob: String,
    },
}

// ---------------------------------------------------------------------------
// Globs
// ---------------------------------------------------------------------------

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Path glob: `*`/`?` stay within one segment, a `**` segment spans zero or more segments.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // reach[j]: the pattern consumed so far matches the first j path segments.
    let mut reach = vec![false; segs.len() + 1];
    reach[0] = true;
    for part in pat {
        let mut next = vec![false; segs.len() + 1];
        if part == "**" {
            let mut any = false;
            for j in 0..=segs.len() {
                any |= reach[j];
                next[j] = any;
            }
        } else {
            for j in 0..segs.len() {
                next[j + 1] = reach[j] && wildcard_match(part, segs[j]);
            }
        }
        reach = next;
    }
    reach[segs.len()]
}

fn validate_glob(glob: &str) -> anyhow::Result<()> {
    if !(glob.starts_with('/') || glob.starts_with("**")) {
        bail!("path glob `{glob}` must be absolute or start with `**`");
    }
    if glob.split('/').any(|s| s == ".." || s == ".") {
        bail!("path glob `{glob}` must not contain `.` or `..` segments");
    }
    Ok(())
}

fn charset_allows(class: &str, c: char) -> bool {
    let chars: Vec<char> = class.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if i + 2 < chars.len() && chars[i + 1] == '-' {
            if (chars[i]..=chars[i + 2]).contains(&c) {
                return true;
            }
            i += 3;
        } else {
            if chars[i] == c {
                return true;
            }
            i += 1;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

fn is_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn placeholder(arg: &str) -> Option<&str> {
    arg.strip_prefix('{')?
        .strip_suffix('}')
        .filter(|name| is_ident(name))
}

/// True for `files.read`, `files.write`, `shell` and `action:<name>`.
pub fn is_valid_capability(cap: &str) -> bool {
    matches!(cap, CAP_SHELL | CAP_FILES_READ | CAP_FILES_WRITE)
        || cap.strip_prefix(CAP_ACTION_PREFIX).is_some_and(is_ident)
}

impl WorkerPolicy {
    /// Parses TOML (or JSON when the text starts with `{`) and validates it.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        if text.len() > POLICY_MAX_BYTES {
            bail!("policy exceeds {POLICY_MAX_BYTES} bytes");
        }
        let value: Value = if text.trim_start().starts_with('{') {
            serde_json::from_str(text).context("invalid policy JSON")?
        } else {
            toml_lite::parse(text).context("invalid policy TOML")?
        };
        let policy: WorkerPolicy = serde_json::from_value(value).context("invalid policy")?;
        policy.validate()?;
        Ok(policy)
    }

    /// Loads a policy file; group/world-writable files are refused.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        ensure_not_shared_writable(path)?;
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read policy {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.version != 1 {
            bail!("unsupported policy version {}", self.version);
        }
        if self.max_lease_ttl_secs == 0 {
            bail!("max_lease_ttl_secs must be positive");
        }
        for glob in self
            .paths
            .read
            .iter()
            .chain(&self.paths.write)
            .chain(&self.paths.deny)
        {
            validate_glob(glob)?;
        }
        for cap in &self.require_lease {
            if !is_valid_capability(cap) {
                bail!("require_lease: unknown capability `{cap}`");
            }
        }
        for (name, action) in &self.actions {
            action
                .validate(name)
                .with_context(|| format!("action `{name}`"))?;
        }
        Ok(())
    }

    /// Every action binary must be root-owned and not group/world writable.
    pub fn check_executables(&self) -> anyhow::Result<()> {
        for (name, action) in &self.actions {
            check_executable(Path::new(&action.argv[0]))
                .with_context(|| format!("action `{name}`"))?;
        }
        Ok(())
    }

    pub fn path_denied(&self, canonical: &Path) -> bool {
        let Some(text) = canonical.to_str() else {
            return true;
        };
        self.paths.deny.iter().any(|g| glob_match(g, text))
    }

    /// `canonical` must already be symlink-free and absolute.
    pub fn allows_path(&self, canonical: &Path, access: PathAccess) -> bool {
        if self.path_denied(canonical) {
            return false;
        }
        if self.allow_free_files {
            return true;
        }
        let Some(text) = canonical.to_str() else {
            return false;
        };
        let globs = match access {
            PathAccess::Read => &self.paths.read,
            PathAccess::Write => &self.paths.write,
        };
        globs.iter().any(|g| glob_match(g, text))
    }

    pub fn requires_lease(&self, capability: &str) -> bool {
        self.require_lease.iter().any(|c| c == capability)
    }

    /// The ceiling for leases: a lease can only cover what the policy itself permits.
    pub fn allows_capability(&self, capability: &str) -> bool {
        match capability {
            CAP_SHELL => self.allow_free_shell || self.allow_free_exec,
            CAP_FILES_READ => self.allow_free_files || !self.paths.read.is_empty(),
            CAP_FILES_WRITE => self.allow_free_files || !self.paths.write.is_empty(),
            other => other
                .strip_prefix(CAP_ACTION_PREFIX)
                .is_some_and(|name| self.actions.contains_key(name)),
        }
    }

    /// Validates `params` against the named action and returns the final argv.
    /// Each value becomes exactly one argv element; nothing is ever shell-interpreted.
    pub fn resolve_action(
        &self,
        name: &str,
        params: &Map<String, Value>,
    ) -> anyhow::Result<Vec<String>> {
        let action = self
            .actions
            .get(name)
            .ok_or_else(|| anyhow!("unknown action `{name}` (not in the worker policy)"))?;
        if let Some(extra) = params.keys().find(|k| !action.params.contains_key(*k)) {
            bail!("unknown parameter `{extra}`");
        }
        let mut values = BTreeMap::new();
        for (key, spec) in &action.params {
            let raw = params
                .get(key)
                .ok_or_else(|| anyhow!("missing parameter `{key}`"))?;
            let value = self
                .check_param(spec, raw)
                .with_context(|| format!("parameter `{key}`"))?;
            values.insert(key.as_str(), value);
        }
        Ok(action
            .argv
            .iter()
            .map(|arg| match placeholder(arg) {
                Some(key) => values[key].clone(),
                None => arg.clone(),
            })
            .collect())
    }

    fn check_param(&self, spec: &ParamSpec, raw: &Value) -> anyhow::Result<String> {
        let text = match raw {
            Value::String(s) => s.clone(),
            Value::Number(n) if matches!(spec, ParamSpec::Int { .. }) => n.to_string(),
            _ => bail!("wrong value type"),
        };
        if text.contains(['\0', '\r', '\n']) {
            bail!("NUL, CR and LF are not allowed");
        }
        match spec {
            ParamSpec::String {
                charset,
                pattern,
                max_len,
                allow_dash,
            } => {
                if text.is_empty() || text.len() > *max_len {
                    bail!("length must be 1..={max_len}");
                }
                if text.starts_with('-') && !allow_dash {
                    bail!("a leading `-` is not allowed");
                }
                // A pattern alone constrains the value; otherwise a charset always applies.
                let class = match (charset, pattern) {
                    (Some(c), _) => Some(c.as_str()),
                    (None, None) => Some(DEFAULT_CHARSET),
                    (None, Some(_)) => None,
                };
                if let Some(class) = class
                    && !text.chars().all(|c| charset_allows(class, c))
                {
                    bail!("contains characters outside [{class}]");
                }
                if let Some(pattern) = pattern
                    && !wildcard_match(pattern, &text)
                {
                    bail!("does not match pattern `{pattern}`");
                }
                Ok(text)
            }
            ParamSpec::Int {
                min,
                max,
                allow_dash,
            } => {
                let n: i64 = text.parse().map_err(|_| anyhow!("not an integer"))?;
                if n < *min || n > *max {
                    bail!("must be within {min}..={max}");
                }
                if n < 0 && !allow_dash {
                    bail!("a leading `-` is not allowed");
                }
                Ok(n.to_string())
            }
            ParamSpec::Path { access, glob } => {
                let canonical = canonical_policy_path(Path::new(&text))?;
                let canon_text = canonical
                    .to_str()
                    .ok_or_else(|| anyhow!("path is not UTF-8"))?;
                if !glob_match(glob, canon_text) {
                    bail!("path does not match `{glob}`");
                }
                if self.path_denied(&canonical) {
                    bail!("path is denied by policy");
                }
                // Named actions are limited by [paths] even when free file access is on.
                let globs = match access {
                    PathAccess::Read => &self.paths.read,
                    PathAccess::Write => &self.paths.write,
                };
                if !self.allow_free_files && !globs.iter().any(|g| glob_match(g, canon_text)) {
                    bail!("path is not covered by the policy [paths] rules");
                }
                Ok(canon_text.to_string())
            }
        }
    }
}

impl NamedAction {
    fn validate(&self, name: &str) -> anyhow::Result<()> {
        if !is_ident(name) {
            bail!("invalid action name");
        }
        if self.capability.trim().is_empty() {
            bail!("capability is empty");
        }
        if !(1..=3600).contains(&self.timeout_secs) {
            bail!("timeout_secs must be 1..=3600");
        }
        let program = self.argv.first().ok_or_else(|| anyhow!("argv is empty"))?;
        if !program.starts_with('/') || program.contains(['{', '}']) {
            bail!("argv[0] must be a literal absolute path");
        }
        let mut used = BTreeSet::new();
        for arg in &self.argv {
            if arg.contains('\0') {
                bail!("argv contains NUL");
            }
            match placeholder(arg) {
                Some(key) => {
                    if !self.params.contains_key(key) {
                        bail!("placeholder `{{{key}}}` has no parameter spec");
                    }
                    used.insert(key);
                }
                None if arg.contains(['{', '}']) => {
                    bail!("placeholder must be a whole argv element: `{arg}`")
                }
                None => {}
            }
        }
        for (key, spec) in &self.params {
            if !used.contains(key.as_str()) {
                bail!("parameter `{key}` is not used in argv");
            }
            if let ParamSpec::Path { glob, .. } = spec {
                validate_glob(glob)?;
            }
        }
        Ok(())
    }
}

/// Canonicalizes an absolute path without `..`; a missing final component is allowed
/// (for writes) but a dangling symlink is not.
pub fn canonical_policy_path(path: &Path) -> anyhow::Result<PathBuf> {
    if !path.is_absolute() {
        bail!("path must be absolute");
    }
    if path.components().any(|c| c == Component::ParentDir) {
        bail!("`..` is not allowed in paths");
    }
    match std::fs::canonicalize(path) {
        Ok(p) => Ok(p),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                bail!("dangling symlink");
            }
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                bail!("cannot resolve path");
            };
            let parent = std::fs::canonicalize(parent).context("parent directory not found")?;
            Ok(parent.join(name))
        }
        Err(err) => Err(err).context("failed to resolve path"),
    }
}

/// Refuses files or directories that group or others can modify.
pub fn ensure_not_shared_writable(path: &Path) -> anyhow::Result<()> {
    let meta =
        std::fs::metadata(path).with_context(|| format!("failed to stat {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o022 != 0 {
            bail!(
                "{} is writable by group/others (fix: chmod go-w {})",
                path.display(),
                path.display()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    Ok(())
}

pub fn check_executable(path: &Path) -> anyhow::Result<()> {
    if !path.is_absolute() {
        bail!("executable must be an absolute path");
    }
    let meta = std::fs::metadata(path)
        .with_context(|| format!("executable {} not found", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            bail!(
                "{} must be root-owned and not writable by group/others",
                path.display()
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ActionOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, buf: &mut Vec<u8>, truncated: &mut bool) {
    let mut chunk = [0u8; 8192];
    // Keep draining after the cap so the child never blocks on a full pipe.
    while let Ok(n) = reader.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let room = ACTION_MAX_OUTPUT_BYTES.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..n.min(room)]);
        *truncated |= n > room;
    }
}

/// Runs a resolved argv directly: no shell, empty environment with a fixed `PATH`,
/// null stdin, and the whole process group is killed on timeout.
pub async fn run_action(argv: &[String], timeout: Duration) -> anyhow::Result<ActionOutput> {
    let (program, args) = argv.split_first().ok_or_else(|| anyhow!("empty argv"))?;
    check_executable(Path::new(program))?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .env_clear()
        .env("PATH", ACTION_PATH_ENV)
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start {program}"))?;
    let pid = child.id();
    let stdout = child.stdout.take().context("no stdout pipe")?;
    let stderr = child.stderr.take().context("no stderr pipe")?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (mut out_cut, mut err_cut) = (false, false);
    let finished = tokio::time::timeout(timeout, async {
        tokio::join!(
            read_capped(stdout, &mut out, &mut out_cut),
            read_capped(stderr, &mut err, &mut err_cut),
        );
        child.wait().await
    })
    .await;
    let (exit_code, timed_out) = match finished {
        Ok(status) => (status.context("wait failed")?.code(), false),
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
                // SAFETY: signals the process group created for this child only; the child
                // has not been reaped yet, so the id cannot have been reused.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
            #[cfg(not(unix))]
            let _ = pid;
            let _ = child.kill().await;
            (None, true)
        }
    };
    Ok(ActionOutput {
        exit_code,
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
        timed_out,
        truncated: out_cut || err_cut,
    })
}

// ---------------------------------------------------------------------------
// Signed updates
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyEnvelope {
    pub payload_type: String,
    /// Base64 of the policy text.
    pub payload: String,
    pub key_id: String,
    pub worker_id: String,
    pub serial: u64,
    pub issued_at: u64,
    pub expires_at: u64,
    /// Base64 Ed25519 signature over [`PolicyEnvelope::signed_bytes`].
    pub sig: String,
}

/// Appends a u64be length-prefixed field (canonical, unambiguous encoding).
pub(crate) fn push_field(out: &mut Vec<u8>, field: &[u8]) {
    out.extend_from_slice(&(field.len() as u64).to_be_bytes());
    out.extend_from_slice(field);
}

impl PolicyEnvelope {
    fn signed_bytes(&self, payload: &[u8]) -> Vec<u8> {
        let digest = ring::digest::digest(&ring::digest::SHA256, payload);
        let mut out = SIGN_DOMAIN.to_vec();
        push_field(&mut out, self.payload_type.as_bytes());
        push_field(&mut out, self.key_id.as_bytes());
        push_field(&mut out, self.worker_id.as_bytes());
        push_field(&mut out, &self.serial.to_be_bytes());
        push_field(&mut out, &self.issued_at.to_be_bytes());
        push_field(&mut out, &self.expires_at.to_be_bytes());
        push_field(&mut out, digest.as_ref());
        out
    }
}

fn validate_key_id(key_id: &str) -> anyhow::Result<()> {
    if key_id.is_empty()
        || key_id.len() > 64
        || key_id.starts_with('.')
        || !key_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("invalid key_id");
    }
    Ok(())
}

/// Offline admin signing. The envelope serial is taken from the policy itself.
pub fn sign_policy_envelope(
    pkcs8: &[u8],
    key_id: &str,
    worker_id: &str,
    policy_text: &str,
    issued_at: u64,
    ttl_secs: u64,
) -> anyhow::Result<PolicyEnvelope> {
    validate_key_id(key_id)?;
    let policy = WorkerPolicy::parse(policy_text)?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8).map_err(|_| anyhow!("invalid Ed25519 key"))?;
    let mut envelope = PolicyEnvelope {
        payload_type: POLICY_PAYLOAD_TYPE.to_string(),
        payload: b64_encode(policy_text.as_bytes()),
        key_id: key_id.to_string(),
        worker_id: worker_id.to_string(),
        serial: policy.serial,
        issued_at,
        expires_at: issued_at.saturating_add(ttl_secs),
        sig: String::new(),
    };
    let signature = pair.sign(&envelope.signed_bytes(policy_text.as_bytes()));
    envelope.sig = b64_encode(signature.as_ref());
    Ok(envelope)
}

/// Verifies an update in a fixed order; the policy is parsed only after the signature holds.
/// Returns the new policy and its exact text.
pub fn verify_policy_envelope(
    envelope: &PolicyEnvelope,
    keys_dir: &Path,
    worker_id: &str,
    current_serial: u64,
    now: u64,
) -> anyhow::Result<(WorkerPolicy, String)> {
    validate_key_id(&envelope.key_id)?;
    ensure_not_shared_writable(keys_dir)?;
    let key_path = keys_dir.join(format!("{}.pub", envelope.key_id));
    if !key_path.is_file() {
        bail!("unknown policy key_id `{}`", envelope.key_id);
    }
    ensure_not_shared_writable(&key_path)?;
    let key = std::fs::read_to_string(&key_path).context("failed to read policy key")?;
    let key = b64_decode(key.trim())
        .filter(|k| k.len() == 32)
        .ok_or_else(|| anyhow!("policy key is not a base64 Ed25519 public key"))?;
    if envelope.payload.len() > POLICY_MAX_BYTES * 2 {
        bail!("policy payload too large");
    }
    let payload = b64_decode(&envelope.payload).ok_or_else(|| anyhow!("invalid payload base64"))?;
    let sig = b64_decode(&envelope.sig).ok_or_else(|| anyhow!("invalid signature base64"))?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&envelope.signed_bytes(&payload), &sig)
        .map_err(|_| anyhow!("policy signature verification failed"))?;
    if envelope.payload_type != POLICY_PAYLOAD_TYPE {
        bail!("unsupported payload_type");
    }
    if envelope.worker_id != worker_id {
        bail!("policy is addressed to a different worker");
    }
    if envelope.serial <= current_serial {
        bail!(
            "policy serial {} is not newer than {current_serial} (replay/rollback)",
            envelope.serial
        );
    }
    if envelope.issued_at > now.saturating_add(CLOCK_SKEW_SECS) {
        bail!("policy was issued in the future");
    }
    if now >= envelope.expires_at {
        bail!("policy envelope has expired");
    }
    let text = String::from_utf8(payload).context("policy is not UTF-8")?;
    let policy = WorkerPolicy::parse(&text)?;
    if policy.serial != envelope.serial {
        bail!("envelope serial does not match the serial inside the policy");
    }
    Ok((policy, text))
}

/// Atomically replaces `path` with `data` (mode 0600).
pub fn write_atomic_private(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid file name")?;
    let tmp = path.with_file_name(format!(".{name}.new-{}", random_hex(6)));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = (|| {
        let mut file = opts.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok::<_, std::io::Error>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.with_context(|| format!("failed to write {}", path.display()))
}

// ---------------------------------------------------------------------------
// Minimal TOML
// ---------------------------------------------------------------------------

/// The TOML subset policies need: tables, dotted keys, strings, integers, booleans, arrays
/// and inline tables. Anything else (floats, dates, multi-line strings, `[[..]]`) is an error.
mod toml_lite {
    use std::collections::BTreeSet;

    use anyhow::{anyhow, bail};
    use serde_json::{Map, Value};

    const MAX_DEPTH: usize = 16;

    struct Parser<'a> {
        rest: &'a str,
        total: &'a str,
    }

    pub fn parse(text: &str) -> anyhow::Result<Value> {
        let mut p = Parser {
            rest: text,
            total: text,
        };
        let mut root = Map::new();
        let mut table: Vec<String> = Vec::new();
        let mut headers = BTreeSet::new();
        loop {
            p.skip_blank(true);
            if p.rest.is_empty() {
                return Ok(Value::Object(root));
            }
            let line = p.line();
            let step = (|| {
                if p.eat('[') {
                    if p.rest.starts_with('[') {
                        bail!("arrays of tables are not supported");
                    }
                    table = p.key_path()?;
                    p.expect(']')?;
                    if !headers.insert(table.clone()) {
                        bail!("duplicate table [{}]", table.join("."));
                    }
                    descend(&mut root, &table)?;
                } else {
                    let (key, value) = p.pair(0)?;
                    insert(descend(&mut root, &table)?, &key, value)?;
                }
                p.skip_blank(false);
                if !p.rest.is_empty() && !p.eat('\n') && !p.eat('\r') {
                    bail!("unexpected text after value");
                }
                Ok(())
            })();
            step.map_err(|e: anyhow::Error| anyhow!("line {line}: {e}"))?;
        }
    }

    fn descend<'m>(
        mut map: &'m mut Map<String, Value>,
        path: &[String],
    ) -> anyhow::Result<&'m mut Map<String, Value>> {
        for part in path {
            map = map
                .entry(part.clone())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| anyhow!("key `{part}` is not a table"))?;
        }
        Ok(map)
    }

    fn insert(map: &mut Map<String, Value>, key: &[String], value: Value) -> anyhow::Result<()> {
        let (last, parents) = key.split_last().ok_or_else(|| anyhow!("empty key"))?;
        let target = descend(map, parents)?;
        if target.insert(last.clone(), value).is_some() {
            bail!("duplicate key `{last}`");
        }
        Ok(())
    }

    impl Parser<'_> {
        fn line(&self) -> usize {
            self.total[..self.total.len() - self.rest.len()]
                .matches('\n')
                .count()
                + 1
        }

        fn eat(&mut self, c: char) -> bool {
            match self.rest.strip_prefix(c) {
                Some(rest) => {
                    self.rest = rest;
                    true
                }
                None => false,
            }
        }

        fn expect(&mut self, c: char) -> anyhow::Result<()> {
            self.skip_blank(false);
            if !self.eat(c) {
                bail!("expected `{c}`");
            }
            Ok(())
        }

        fn skip_blank(&mut self, newlines: bool) {
            loop {
                self.rest = self.rest.trim_start_matches(|c| {
                    c == ' ' || c == '\t' || (newlines && (c == '\n' || c == '\r'))
                });
                if !self.rest.starts_with('#') {
                    return;
                }
                let end = self.rest.find('\n').unwrap_or(self.rest.len());
                self.rest = &self.rest[end..];
            }
        }

        fn key_path(&mut self) -> anyhow::Result<Vec<String>> {
            let mut parts = Vec::new();
            loop {
                self.skip_blank(false);
                let part = if self.rest.starts_with(['"', '\'']) {
                    self.string()?
                } else {
                    let end = self
                        .rest
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                        .unwrap_or(self.rest.len());
                    if end == 0 {
                        bail!("expected a key");
                    }
                    let (key, rest) = self.rest.split_at(end);
                    self.rest = rest;
                    key.to_string()
                };
                parts.push(part);
                if parts.len() > MAX_DEPTH {
                    bail!("key nesting too deep");
                }
                self.skip_blank(false);
                if !self.eat('.') {
                    return Ok(parts);
                }
            }
        }

        fn pair(&mut self, depth: usize) -> anyhow::Result<(Vec<String>, Value)> {
            let key = self.key_path()?;
            self.expect('=')?;
            self.skip_blank(false);
            Ok((key, self.value(depth)?))
        }

        fn string(&mut self) -> anyhow::Result<String> {
            if self.rest.starts_with("\"\"\"") || self.rest.starts_with("'''") {
                bail!("multi-line strings are not supported");
            }
            let mut chars = self.rest.char_indices();
            let (_, quote) = chars.next().ok_or_else(|| anyhow!("expected a string"))?;
            let mut out = String::new();
            while let Some((i, c)) = chars.next() {
                if c == quote {
                    self.rest = &self.rest[i + 1..];
                    return Ok(out);
                }
                if c == '\n' {
                    break;
                }
                if c == '\\' && quote == '"' {
                    out.push(match chars.next().map(|(_, c)| c) {
                        Some('"') => '"',
                        Some('\\') => '\\',
                        Some('n') => '\n',
                        Some('r') => '\r',
                        Some('t') => '\t',
                        _ => bail!("unsupported string escape"),
                    });
                } else {
                    out.push(c);
                }
            }
            bail!("unterminated string")
        }

        fn value(&mut self, depth: usize) -> anyhow::Result<Value> {
            if depth > MAX_DEPTH {
                bail!("value nesting too deep");
            }
            if self.rest.starts_with(['"', '\'']) {
                return Ok(Value::String(self.string()?));
            }
            if self.eat('[') {
                let mut items = Vec::new();
                loop {
                    self.skip_blank(true);
                    if self.eat(']') {
                        return Ok(Value::Array(items));
                    }
                    items.push(self.value(depth + 1)?);
                    self.skip_blank(true);
                    if !self.eat(',') {
                        self.skip_blank(true);
                        if !self.eat(']') {
                            bail!("expected `,` or `]`");
                        }
                        return Ok(Value::Array(items));
                    }
                }
            }
            if self.eat('{') {
                let mut map = Map::new();
                self.skip_blank(false);
                if self.eat('}') {
                    return Ok(Value::Object(map));
                }
                loop {
                    let (key, value) = self.pair(depth + 1)?;
                    insert(&mut map, &key, value)?;
                    self.skip_blank(false);
                    if self.eat('}') {
                        return Ok(Value::Object(map));
                    }
                    self.expect(',')?;
                }
            }
            let end = self
                .rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-' | '.')))
                .unwrap_or(self.rest.len());
            let (token, rest) = self.rest.split_at(end);
            self.rest = rest;
            match token {
                "true" => Ok(Value::Bool(true)),
                "false" => Ok(Value::Bool(false)),
                _ => {
                    let digits = token.replace('_', "");
                    digits
                        .parse::<u64>()
                        .map(Value::from)
                        .or_else(|_| digits.parse::<i64>().map(Value::from))
                        .map_err(|_| anyhow!("unsupported value `{token}`"))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::identity::generate_ed25519_keypair;
    use serde_json::json;

    const POLICY: &str = r#"
# production web
serial = 42
max_lease_ttl_secs = 900

[paths]
read = [
  "/var/log/**",   # logs
  "/etc/**",
]
write = ['/srv/app/**']
deny = ["/etc/shadow", "**/.ssh/**"]

[actions.echo]
capability = "debug.echo"
argv = ["/usr/bin/printf", "%s\n", "{msg}"]
params.msg = { type = "string", charset = "a-zA-Z0-9 ;$()-", max_len = 64 }

[actions.restart]
capability = "service.restart"
argv = ["/usr/bin/true", "{unit}", "{lines}"]
timeout_secs = 30
[actions.restart.params.unit]
type = "string"
pattern = "app-*.service"
[actions.restart.params.lines]
type = "int"
min = -5
max = 100
"#;

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn parses_toml_and_json_with_defaults() {
        let p = WorkerPolicy::parse(POLICY).unwrap();
        assert_eq!(p.serial, 42);
        assert!(!p.allow_free_exec && !p.allow_free_shell && !p.allow_free_files);
        assert_eq!(p.actions.len(), 2);
        assert_eq!(p.require_lease, default_require_lease());
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(WorkerPolicy::parse(&json).unwrap(), p);
        assert_eq!(
            WorkerPolicy::parse("serial = 1")
                .unwrap()
                .max_lease_ttl_secs,
            3600
        );
    }

    #[test]
    fn rejects_malformed_or_unknown_input() {
        for bad in [
            "serial = 1\nallow_everything = true",
            "serial = 1\nserial = 2",
            "serial = 1\n[paths]\n[paths]",
            "serial = 1.5",
            "serial = 1\n[[actions]]",
            "serial = 1\n[paths]\nread = [\"relative/**\"]",
            "serial = 1\n[actions.x]\ncapability = \"c\"\nargv = [\"true\"]",
            "serial = 1\n[actions.x]\ncapability = \"c\"\nargv = [\"/usr/bin/true\"]\nrun_as = \"root\"",
            "serial = 1\n[actions.x]\ncapability = \"c\"\nargv = [\"/usr/bin/true\", \"{a}\"]",
            "serial = 1\n[actions.x]\ncapability = \"c\"\nargv = [\"/usr/bin/true\", \"{a}\"]\nparams.a = { type = \"string\", regex = \".*\" }",
        ] {
            assert!(WorkerPolicy::parse(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn embedded_placeholders_are_load_errors() {
        for argv in [
            r#"["/usr/bin/true", "--unit={u}"]"#,
            r#"["/usr/bin/sh", "-c", "echo {u}"]"#,
            r#"["{u}"]"#,
        ] {
            let text = format!(
                "serial = 1\n[actions.x]\ncapability = \"c\"\nargv = {argv}\nparams.u = {{ type = \"string\" }}"
            );
            assert!(WorkerPolicy::parse(&text).is_err(), "accepted {argv}");
        }
    }

    #[test]
    fn params_reject_flag_injection_and_bad_values() {
        let p = WorkerPolicy::parse(POLICY).unwrap();
        let ok = p
            .resolve_action(
                "restart",
                &args(json!({"unit": "app-web.service", "lines": 5})),
            )
            .unwrap();
        assert_eq!(ok, ["/usr/bin/true", "app-web.service", "5"]);
        for bad in [
            json!({"unit": "--force", "lines": 5}),
            json!({"unit": "nginx.service", "lines": 5}),
            json!({"unit": "app-a\n.service", "lines": 5}),
            json!({"unit": "app-web.service", "lines": -1}),
            json!({"unit": "app-web.service", "lines": 101}),
            json!({"unit": "app-web.service"}),
            json!({"unit": "app-web.service", "lines": 5, "extra": "1"}),
        ] {
            assert!(
                p.resolve_action("restart", &args(bad.clone())).is_err(),
                "{bad}"
            );
        }
        assert!(
            p.resolve_action("echo", &args(json!({"msg": "--help"})))
                .is_err()
        );
        assert!(p.resolve_action("nope", &Map::new()).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn named_action_runs_without_shell_interpretation() {
        let p = WorkerPolicy::parse(POLICY).unwrap();
        let argv = p
            .resolve_action("echo", &args(json!({"msg": "a; id $(id)"})))
            .unwrap();
        let out = run_action(&argv, Duration::from_secs(5)).await.unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout, "a; id $(id)\n");

        let env = run_action(&["/usr/bin/env".to_string()], Duration::from_secs(5))
            .await
            .unwrap();
        let mut lines: Vec<&str> = env.stdout.lines().collect();
        lines.sort_unstable();
        assert_eq!(lines, ["LC_ALL=C", &format!("PATH={ACTION_PATH_ENV}")]);

        let slow = ["/usr/bin/sleep".to_string(), "5".to_string()];
        let out = run_action(&slow, Duration::from_millis(100)).await.unwrap();
        assert!(out.timed_out);
    }

    #[test]
    fn deny_takes_precedence() {
        let mut p = WorkerPolicy::parse(POLICY).unwrap();
        let read = |p: &WorkerPolicy, s: &str| p.allows_path(Path::new(s), PathAccess::Read);
        assert!(read(&p, "/var/log/a/b.log"));
        assert!(read(&p, "/etc/hosts"));
        assert!(!read(&p, "/etc/shadow"));
        assert!(!read(&p, "/etc/x/.ssh/id"));
        assert!(!read(&p, "/home/u/file"));
        assert!(!p.allows_path(Path::new("/var/log/a"), PathAccess::Write));
        p.allow_free_files = true;
        assert!(read(&p, "/home/u/file"));
        assert!(!read(&p, "/etc/shadow"), "deny wins over free files");
        assert!(glob_match("/var/log/**/*.log", "/var/log/a.log"));
        assert!(!glob_match("/var/log/*.log", "/var/log/a/b.log"));
    }

    #[cfg(unix)]
    #[test]
    fn path_params_are_canonicalized() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("logs")).unwrap();
        std::fs::write(root.join("logs/a.log"), "x").unwrap();
        std::fs::write(root.join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), root.join("logs/link.log")).unwrap();
        let r = root.display();
        let p = WorkerPolicy::parse(&format!(
            "serial = 1\n[paths]\nread = [\"{r}/**\"]\n[actions.tail]\ncapability = \"log.read\"\n\
             argv = [\"/usr/bin/tail\", \"{{file}}\"]\n\
             params.file = {{ type = \"path\", access = \"read\", glob = \"{r}/logs/*.log\" }}"
        ))
        .unwrap();
        let run = |f: String| p.resolve_action("tail", &args(json!({ "file": f })));
        assert!(run(format!("{r}/logs/a.log")).is_ok());
        assert!(run(format!("{r}/logs/link.log")).is_err(), "symlink escape");
        assert!(run(format!("{r}/logs/../logs/a.log")).is_err());
        assert!(run("logs/a.log".to_string()).is_err());
    }

    #[test]
    fn signed_envelope_verification() {
        let dir = tempfile::tempdir().unwrap();
        let (pkcs8, public) = generate_ed25519_keypair().unwrap();
        std::fs::write(dir.path().join("ops.pub"), b64_encode(&public)).unwrap();
        let env = sign_policy_envelope(&pkcs8, "ops", "w1", "serial = 5", 1000, 600).unwrap();
        let verify = |e: &PolicyEnvelope, worker: &str, serial: u64, now: u64| {
            verify_policy_envelope(e, dir.path(), worker, serial, now)
        };
        assert_eq!(verify(&env, "w1", 4, 1100).unwrap().0.serial, 5);
        assert!(verify(&env, "w2", 4, 1100).is_err(), "other worker");
        assert!(verify(&env, "w1", 5, 1100).is_err(), "replay");
        assert!(verify(&env, "w1", 9, 1100).is_err(), "rollback");
        assert!(verify(&env, "w1", 4, 1600).is_err(), "expired");
        assert!(verify(&env, "w1", 4, 10).is_err(), "issued in the future");

        let mut t = env.clone();
        t.payload = b64_encode(b"serial = 5\nallow_free_exec = true");
        assert!(verify(&t, "w1", 4, 1100).is_err(), "tampered payload");
        let mut t = env.clone();
        t.expires_at += 1000;
        assert!(verify(&t, "w1", 4, 1100).is_err(), "tampered expiry");
        let mut t = env.clone();
        t.sig = String::new();
        assert!(verify(&t, "w1", 4, 1100).is_err(), "unsigned");
        let mut t = env.clone();
        t.key_id = "../ops".to_string();
        assert!(verify(&t, "w1", 4, 1100).is_err(), "key traversal");
        let (other, _) = generate_ed25519_keypair().unwrap();
        let forged = sign_policy_envelope(&other, "ops", "w1", "serial = 5", 1000, 600).unwrap();
        assert!(verify(&forged, "w1", 4, 1100).is_err(), "wrong key");
    }
}
