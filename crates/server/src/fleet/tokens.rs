use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

use crate::fleet::proto::{constant_time_eq, random_hex_secure};

const LAST_USED_FLUSH_INTERVAL: Duration = Duration::from_secs(30);
static TEMP_SAVE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// CLI-provided shared secrets shorter than this are flagged as weak at startup (G8).
pub const MIN_RECOMMENDED_SECRET_LEN: usize = 32;

/// Warns (never logs the secret itself) when a CLI-provided shared secret looks weak:
/// shorter than [`MIN_RECOMMENDED_SECRET_LEN`] characters, or with very little character
/// diversity. Called when the server builds its token store / admin credentials (G8).
pub fn warn_if_weak_secret(label: &str, secret: &str) {
    let len = secret.trim().chars().count();
    let distinct = secret
        .trim()
        .chars()
        .collect::<std::collections::HashSet<_>>()
        .len();
    let weak_len = len < MIN_RECOMMENDED_SECRET_LEN;
    let weak_entropy = len >= MIN_RECOMMENDED_SECRET_LEN && distinct < 8;
    if weak_len || weak_entropy {
        eprintln!(
            "[security] warning: {label} looks weak (length {len}, {distinct} distinct characters; \
             recommend >= {MIN_RECOMMENDED_SECRET_LEN} random characters). \
             The value itself is not logged."
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Worker,
    Client,
    Ctl,
    /// Admin web panel / admin API credential; carries an [`AdminLevel`]. Never valid on the
    /// fleet worker/client/ctl handshakes (and vice versa).
    Admin,
}

/// Privilege level of an admin-panel credential (`viewer < operator < admin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminLevel {
    Viewer,
    Operator,
    Admin,
}

impl fmt::Display for AdminLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AdminLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }
}

impl FromStr for AdminLevel {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "viewer" => Ok(Self::Viewer),
            "operator" => Ok(Self::Operator),
            "admin" => Ok(Self::Admin),
            other => bail!("unknown admin level `{other}` (expected viewer, operator, or admin)"),
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Worker => "worker",
            Self::Client => "client",
            Self::Ctl => "ctl",
            Self::Admin => "admin",
        };
        f.write_str(s)
    }
}

impl FromStr for Role {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "worker" => Ok(Self::Worker),
            "client" => Ok(Self::Client),
            "ctl" => Ok(Self::Ctl),
            "admin" => Ok(Self::Admin),
            other => {
                bail!("unknown token role `{other}` (expected worker, client, ctl, or admin)")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenStatus {
    Active,
    Frozen,
    Revoked,
}

impl fmt::Display for TokenStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Active => "active",
            Self::Frozen => "frozen",
            Self::Revoked => "revoked",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    Managed,
    Cli,
}

/// Minimum / maximum accepted token TTL in seconds (1 minute .. 365 days).
pub const MIN_TOKEN_TTL_SECS: u64 = 60;
/// U10: tokens expiring within this window are flagged in listings.
pub const EXPIRING_SOON_SECS: u64 = 72 * 3600;
pub const MAX_TOKEN_TTL_SECS: u64 = 31_536_000;
/// Maximum token TTL allowed for agent-requested tokens (30 days).
pub const AGENT_MAX_TOKEN_TTL_SECS: u64 = 30 * 86_400;
/// Default / clamped TTL bounds for one-time worker enrollment tokens (60s .. 24h).
pub const DEFAULT_ENROLL_TTL_SECS: u64 = 900;
pub const MIN_ENROLL_TTL_SECS: u64 = 60;
pub const MAX_ENROLL_TTL_SECS: u64 = 86_400;
/// Actions a scoped ctl token may be limited to.
///
/// `tool` covers only the read-only harness tools (`ls`, `read`, `search`); the mutating
/// tools have their own actions (`edit`, `subagent`) and `shell` always requires `exec`
/// (see `scope_check_action`), so a `tool`-scoped token can no longer write files or spawn
/// subagents (G6).
pub const SCOPE_ACTIONS: [&str; 11] = [
    "list",
    "exec",
    "tool",
    "edit",
    "subagent",
    "prompt",
    "cancel",
    "files",
    "files.write",
    "tunnel",
    // `main/*`: attach to the server Main Agent. Must be listed explicitly.
    "main",
];

/// Harness tool names considered read-only for the ctl `tool` action.
pub const READ_ONLY_TOOL_NAMES: &[&str] = &["ls", "read", "search"];

/// Maps a harness tool name to the scope action it requires via `fleet/tool`.
pub fn action_for_tool(name: &str) -> &'static str {
    match name.trim().to_ascii_lowercase().as_str() {
        "shell" => "exec",
        "edit" => "edit",
        "subagent" => "subagent",
        t if READ_ONLY_TOOL_NAMES.contains(&t) => "tool",
        _ => "exec",
    }
}
const MAX_SCOPE_TERMS: usize = 64;

/// Restricts what a ctl token may do. Empty lists mean "no restriction" on that axis.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenScope {
    /// Worker selector terms (`w-1`, `tag:web`); a worker is in scope if it matches any term.
    #[serde(default)]
    pub workers: Vec<String>,
    /// Subset of [`SCOPE_ACTIONS`]; empty = all (legacy tokens stay allow-all, which already
    /// includes `exec`). `files` covers file list/stat/read; `files.write` (upload) is a
    /// separate action, and the worker must additionally run `--allow-remote-upload`.
    #[serde(default)]
    pub actions: Vec<String>,
    /// Allowlist of harness tool names usable through `fleet/tool` (see
    /// `crate::tools::HARNESS_TOOL_NAMES`); empty = any tool the action set allows.
    #[serde(default)]
    pub tools: Vec<String>,
}

impl TokenScope {
    /// Validates and normalizes (trim, lowercase actions, dedupe). Returns `None` when the
    /// scope is empty (= unrestricted).
    pub fn normalized(self) -> anyhow::Result<Option<TokenScope>> {
        let mut workers: Vec<String> = Vec::new();
        for raw in self.workers {
            for term in raw.split(',') {
                let t = term.trim();
                if t.is_empty() {
                    continue;
                }
                crate::fleet::proto::Selector::parse(t)
                    .with_context(|| format!("invalid scope worker selector `{t}`"))?;
                if t.len() > 80 {
                    bail!("scope worker selector `{t}` is too long");
                }
                if !workers.iter().any(|w| w == t) {
                    workers.push(t.to_string());
                }
            }
        }
        if workers.len() > MAX_SCOPE_TERMS {
            bail!("scope may list at most {MAX_SCOPE_TERMS} worker selectors");
        }
        let mut actions: Vec<String> = Vec::new();
        for raw in self.actions {
            let a = raw.trim().to_ascii_lowercase();
            if a.is_empty() {
                continue;
            }
            if !SCOPE_ACTIONS.contains(&a.as_str()) {
                bail!(
                    "unknown scope action `{a}` (expected one of {})",
                    SCOPE_ACTIONS.join(", ")
                );
            }
            if !actions.contains(&a) {
                actions.push(a);
            }
        }
        let mut tools: Vec<String> = Vec::new();
        for raw in self.tools {
            let t = raw.trim().to_ascii_lowercase();
            if t.is_empty() {
                continue;
            }
            if !crate::tools::HARNESS_TOOL_NAMES.contains(&t.as_str()) {
                bail!(
                    "unknown scope tool `{t}` (expected one of {})",
                    crate::tools::HARNESS_TOOL_NAMES.join(", ")
                );
            }
            if !tools.contains(&t) {
                tools.push(t);
            }
        }
        if workers.is_empty() && actions.is_empty() && tools.is_empty() {
            return Ok(None);
        }
        Ok(Some(TokenScope {
            workers,
            actions,
            tools,
        }))
    }

    /// Whether `action` (`list`, `exec`, ...) is permitted.
    pub fn allows_action(&self, action: &str) -> bool {
        self.actions.is_empty() || self.actions.iter().any(|a| a == action)
    }

    /// Whether the harness tool `name` may be invoked via `fleet/tool` (empty list = any).
    pub fn allows_tool(&self, name: &str) -> bool {
        self.tools.is_empty()
            || self
                .tools
                .iter()
                .any(|t| t.eq_ignore_ascii_case(name.trim()))
    }

    /// Whether `info` matches any of the scope's worker selector terms (empty = all).
    pub fn allows_worker(&self, info: &crate::fleet::proto::WorkerInfo) -> bool {
        self.workers.is_empty()
            || self.workers.iter().any(|t| {
                crate::fleet::proto::Selector::parse(t)
                    .map(|s| s.matches(info))
                    .unwrap_or(false)
            })
    }
}

/// Optional parameters for [`TokenStore::create_with`].
#[derive(Debug, Clone, Default)]
pub struct CreateTokenOpts {
    pub ttl_secs: Option<u64>,
    pub scope: Option<TokenScope>,
    /// Required for (and only valid with) `Role::Admin`.
    pub admin_level: Option<AdminLevel>,
    /// Create a short-TTL one-time worker enrollment token bound on first worker hello.
    pub enroll: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenRecord {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub status: TokenStatus,
    pub secret_hash: String,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
    pub last_used_peer: Option<String>,
    /// Unix seconds after which the token is rejected (`None` = never expires).
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub scope: Option<TokenScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_level: Option<AdminLevel>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enroll: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub uses_count: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub debug_unlimited: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub activation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reactivate_worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_approval: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenView {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub status: TokenStatus,
    /// What the token can actually do now: `status`, except that an `active` token past its
    /// expiry or use limit reads `expired` / `exhausted`.
    #[serde(default)]
    pub effective_status: String,
    pub source: TokenSource,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
    pub last_used_peer: Option<String>,
    pub active_connections: usize,
    pub connected_ids: Vec<String>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub expired: bool,
    /// Still valid but expiring within [`EXPIRING_SOON_SECS`].
    #[serde(default)]
    pub expiring_soon: bool,
    #[serde(default)]
    pub scope: Option<TokenScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_level: Option<AdminLevel>,
    #[serde(default)]
    pub enroll: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub uses_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_uses: Option<u32>,
    #[serde(default)]
    pub exhausted: bool,
    #[serde(default)]
    pub debug_unlimited: bool,
    #[serde(default)]
    pub activation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reactivate_worker_id: Option<String>,
}

/// Optional parameters for [`TokenStore::create_activation`].
#[derive(Debug, Clone, Default)]
pub struct ActivationTokenOpts {
    /// Expiry duration (`None` = unlimited expiry, only valid when `debug_unlimited == true`).
    pub ttl_secs: Option<u64>,
    /// Maximum activations (`Some(n)` with `n >= 1`, or `None` only when `debug_unlimited == true`).
    pub max_uses: Option<u32>,
    /// Explicitly permits unlimited expiry and/or unlimited uses (not valid for reactivation).
    pub debug_unlimited: bool,
    /// Allowlist of hello tags workers activated with this token may advertise.
    pub allowed_tags: Vec<String>,
    /// If set, this single-use token reactivates an existing worker's cryptographic identity.
    pub reactivate_worker_id: Option<String>,
    /// Optional per-token override for whether activated workers require admin approval.
    pub require_approval: Option<bool>,
    /// Preserve `enroll = true` flag when `max_uses == Some(1)` and not reactivating.
    pub enroll_compat: bool,
}

/// Metadata returned when verifying or redeeming a worker activation token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationTokenInfo {
    pub token_id: String,
    pub token_name: String,
    pub allowed_tags: Vec<String>,
    pub reactivate_worker_id: Option<String>,
    pub require_approval: Option<bool>,
    pub remaining_uses: Option<u32>,
    pub debug_unlimited: bool,
}

/// Failure when verifying or redeeming a worker activation token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationError {
    Unauthorized,
    Frozen,
    Expired,
    Exhausted,
    NotActivationToken,
    PersistenceFailed(String),
}

impl fmt::Display for ActivationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("unauthorized activation token"),
            Self::Frozen => f.write_str("activation token is frozen"),
            Self::Expired => f.write_str("activation token has expired"),
            Self::Exhausted => f.write_str("activation token has reached max uses"),
            Self::NotActivationToken => f.write_str("token is not a worker activation token"),
            Self::PersistenceFailed(msg) => {
                write!(f, "failed to persist activation token redemption: {msg}")
            }
        }
    }
}

impl std::error::Error for ActivationError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthIdentity {
    pub token_id: String,
    pub token_name: String,
    pub role: Role,
    pub source: TokenSource,
    pub scope: Option<TokenScope>,
    pub admin_level: Option<AdminLevel>,
    pub enroll: bool,
}

/// Outcome of [`TokenStore::bind_enrollment_checked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindOutcome {
    NewlyBound,
    AlreadyBound,
}

/// Failure when binding a one-time worker enrollment token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    NotFound,
    NotEnrollmentToken,
    Inactive,
    Expired,
    AlreadyBound { bound_worker: String },
    PersistenceFailed(String),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("enrollment token not found"),
            Self::NotEnrollmentToken => f.write_str("token is not an enrollment token"),
            Self::Inactive => f.write_str("enrollment token is frozen or revoked"),
            Self::Expired => f.write_str("enrollment token has expired"),
            Self::AlreadyBound { bound_worker } => {
                write!(
                    f,
                    "enrollment token is already bound to worker `{bound_worker}`"
                )
            }
            Self::PersistenceFailed(msg) => {
                write!(f, "failed to persist enrollment binding: {msg}")
            }
        }
    }
}

impl std::error::Error for BindError {}

#[derive(Debug, Clone, Serialize)]
pub struct CreatedToken {
    pub view: TokenView,
    pub secret: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedStore {
    version: u32,
    tokens: Vec<TokenRecord>,
}

#[derive(Debug, Clone)]
struct CliTokenEntry {
    id: &'static str,
    name: &'static str,
    role: Role,
    status: TokenStatus,
    secret_hash: String,
    created_at: u64,
    last_used_at: Option<u64>,
    last_used_peer: Option<String>,
}

impl CliTokenEntry {
    fn to_record(&self) -> TokenRecord {
        TokenRecord {
            id: self.id.to_string(),
            name: self.name.to_string(),
            role: self.role,
            status: self.status,
            secret_hash: self.secret_hash.clone(),
            created_at: self.created_at,
            last_used_at: self.last_used_at,
            last_used_peer: self.last_used_peer.clone(),
            expires_at: None,
            scope: None,
            admin_level: None,
            enroll: false,
            bound_worker: None,
            max_uses: None,
            uses_count: 0,
            debug_unlimited: false,
            activation: false,
            allowed_tags: Vec::new(),
            reactivate_worker_id: None,
            require_approval: None,
        }
    }

    fn to_view(&self) -> TokenView {
        TokenView {
            id: self.id.to_string(),
            name: self.name.to_string(),
            role: self.role,
            status: self.status,
            effective_status: effective_status(self.status, false, false),
            source: TokenSource::Cli,
            created_at: self.created_at,
            last_used_at: self.last_used_at,
            last_used_peer: self.last_used_peer.clone(),
            active_connections: 0,
            connected_ids: Vec::new(),
            expires_at: None,
            expired: false,
            expiring_soon: false,
            scope: None,
            admin_level: None,
            enroll: false,
            bound_worker: None,
            max_uses: None,
            uses_count: 0,
            remaining_uses: None,
            exhausted: false,
            debug_unlimited: false,
            activation: false,
            allowed_tags: Vec::new(),
            reactivate_worker_id: None,
        }
    }
}

struct TokenStoreInner {
    path: Option<PathBuf>,
    records: HashMap<String, TokenRecord>,
    cli_legacy: Option<CliTokenEntry>,
    cli_worker: Option<CliTokenEntry>,
    cli_ctl: Option<CliTokenEntry>,
    internal_ctl_hash: Option<String>,
    last_flush: Option<Instant>,
    /// Expired tokens already reported by the sweep (in-memory only).
    expiry_reported: std::collections::HashSet<String>,
}

pub struct TokenStore {
    inner: Mutex<TokenStoreInner>,
}

impl TokenStore {
    /// Initializes a token store, optionally loading persisted managed tokens from `path`
    /// and registering synthetic in-memory CLI tokens.
    pub fn new(
        path: Option<PathBuf>,
        cli_legacy: Option<String>,
        cli_worker: Option<String>,
        cli_ctl: Option<String>,
    ) -> anyhow::Result<Self> {
        let mut records = HashMap::new();
        if let Some(ref p) = path
            && p.exists()
        {
            verify_secure_file_permissions(p)?;
            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("failed to read token store {p:?}"))?;
            let parsed: PersistedStore = serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse token store {p:?}"))?;
            if parsed.version != 1 {
                bail!(
                    "unsupported token store version {} in {p:?}",
                    parsed.version
                );
            }
            for rec in parsed.tokens {
                records.insert(rec.id.clone(), rec);
            }
        }

        // G8: refuse empty CLI secrets up front (an empty secret would authenticate anyone
        // presenting an empty token string) and warn about weak ones.
        for (name, val) in [
            ("CLI --token", &cli_legacy),
            ("CLI --worker-token", &cli_worker),
            ("CLI --ctl-token", &cli_ctl),
        ] {
            if let Some(raw) = val {
                if raw.trim().is_empty() {
                    bail!(
                        "{name} must not be empty (omit the flag instead of passing an empty value)"
                    );
                }
                warn_if_weak_secret(name, raw);
            }
        }

        let now = now_secs();
        let make_cli = |id: &'static str, name: &'static str, role: Role, val: Option<String>| {
            val.map(|raw| CliTokenEntry {
                id,
                name,
                role,
                status: TokenStatus::Active,
                secret_hash: sha256_hex(raw.as_bytes()),
                created_at: now,
                last_used_at: None,
                last_used_peer: None,
            })
        };

        Ok(Self {
            inner: Mutex::new(TokenStoreInner {
                path,
                records,
                cli_legacy: make_cli("cli:legacy", "CLI --token", Role::Client, cli_legacy),
                cli_worker: make_cli("cli:worker", "CLI --worker-token", Role::Worker, cli_worker),
                cli_ctl: make_cli("cli:ctl", "CLI --ctl-token", Role::Ctl, cli_ctl),
                internal_ctl_hash: None,
                last_flush: None,
                expiry_reported: std::collections::HashSet::new(),
            }),
        })
    }

    /// Returns the default path for `tokens.json`:
    /// `$MINI_HARNESS_CONFIG_DIR/tokens.json` -> `$XDG_CONFIG_HOME/mini_harness/tokens.json`
    /// -> `~/.config/mini_harness/tokens.json`.
    pub fn default_token_store_path() -> PathBuf {
        resolve_token_store_path(
            std::env::var_os("MINI_HARNESS_CONFIG_DIR").as_deref(),
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }

    /// Generates and registers an ephemeral in-memory controller token for the internal admin agent.
    ///
    /// Never persisted to disk and only valid on loopback connections for `Role::Ctl`.
    pub fn register_internal_ctl_token(&self) -> anyhow::Result<String> {
        let secret = format!("mhi_{}", random_hex_secure(32)?);
        let hash = sha256_hex(secret.as_bytes());
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        inner.internal_ctl_hash = Some(hash);
        Ok(secret)
    }

    /// Authenticates a connection for `expected_role`, enforcing strict role separation,
    /// constant-time digest verification, frozen/revoked checks, and safe open-mode rules.
    pub fn authenticate(
        &self,
        expected_role: Role,
        presented: Option<&str>,
        peer: SocketAddr,
    ) -> Result<AuthIdentity, &'static str> {
        self.authenticate_at(expected_role, presented, peer, now_secs())
    }

    /// Like [`Self::authenticate`] with an explicit clock (unix seconds), for tests.
    pub fn authenticate_at(
        &self,
        expected_role: Role,
        presented: Option<&str>,
        peer: SocketAddr,
        now: u64,
    ) -> Result<AuthIdentity, &'static str> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let peer_str = peer.to_string();

        let Some(raw) = presented else {
            if inner.role_is_open(expected_role, peer) {
                return Ok(AuthIdentity {
                    token_id: format!("open:{expected_role}"),
                    token_name: format!("Open ({expected_role})"),
                    role: expected_role,
                    source: TokenSource::Cli,
                    scope: None,
                    admin_level: None,
                    enroll: false,
                });
            }
            return Err("unauthorized");
        };

        // 1. Ephemeral internal admin-agent controller token (loopback + Ctl only).
        if expected_role == Role::Ctl
            && peer.ip().is_loopback()
            && let Some(ref internal_hash) = inner.internal_ctl_hash
        {
            let presented_hash = sha256_hex(raw.as_bytes());
            if constant_time_eq(internal_hash.as_bytes(), presented_hash.as_bytes()) {
                return Ok(AuthIdentity {
                    token_id: "internal:admin-agent".to_string(),
                    token_name: "Admin Agent".to_string(),
                    role: Role::Ctl,
                    source: TokenSource::Managed,
                    scope: None,
                    admin_level: None,
                    enroll: false,
                });
            }
        }

        // 2. Managed token (`mht_<id>_<64hex>`).
        if raw.starts_with("mht_") {
            let Some((id, secret_hex)) = parse_managed_token(raw) else {
                return Err("unauthorized");
            };
            let presented_hash = sha256_hex(secret_hex.as_bytes());
            let Some(record) = inner.records.get_mut(id) else {
                return Err("unauthorized");
            };
            if !constant_time_eq(record.secret_hash.as_bytes(), presented_hash.as_bytes()) {
                return Err("unauthorized");
            }
            if record.role != expected_role {
                return Err("unauthorized");
            }
            match record.status {
                TokenStatus::Active => {}
                TokenStatus::Frozen => return Err("token_frozen"),
                TokenStatus::Revoked => return Err("unauthorized"),
            }
            if record.expires_at.is_some_and(|e| now >= e) {
                return Err("token_expired");
            }
            record.last_used_at = Some(now);
            record.last_used_peer = Some(peer_str);
            let identity = AuthIdentity {
                token_id: record.id.clone(),
                token_name: record.name.clone(),
                role: record.role,
                source: TokenSource::Managed,
                scope: record.scope.clone(),
                admin_level: record.admin_level,
                enroll: record.enroll,
            };
            inner.maybe_flush_last_used();
            return Ok(identity);
        }

        // 3. Synthetic CLI tokens with strict role separation.
        let presented_hash = sha256_hex(raw.as_bytes());
        match expected_role {
            Role::Worker => {
                let target = if inner.cli_worker.is_some() {
                    inner.cli_worker.as_mut()
                } else {
                    inner.cli_legacy.as_mut()
                };
                authenticate_cli_entry(target, &presented_hash, Role::Worker, now, &peer_str)
            }
            Role::Client => {
                // G5: roles are disjoint. Only the legacy `--token` (a client credential)
                // may open a client (ACP) connection; the CLI worker token
                // (`--worker-token`) is a worker credential and can never be reused as a
                // legacy ACP client.
                if let Some(ref mut legacy) = inner.cli_legacy
                    && constant_time_eq(legacy.secret_hash.as_bytes(), presented_hash.as_bytes())
                {
                    if legacy.status != TokenStatus::Active {
                        return Err("token_frozen");
                    }
                    legacy.last_used_at = Some(now);
                    legacy.last_used_peer = Some(peer_str);
                    return Ok(AuthIdentity {
                        token_id: legacy.id.to_string(),
                        token_name: legacy.name.to_string(),
                        role: Role::Client,
                        source: TokenSource::Cli,
                        scope: None,
                        admin_level: None,
                        enroll: false,
                    });
                }
                Err("unauthorized")
            }
            Role::Ctl => {
                let target = if inner.cli_ctl.is_some() {
                    inner.cli_ctl.as_mut()
                } else {
                    inner.cli_legacy.as_mut()
                };
                authenticate_cli_entry(target, &presented_hash, Role::Ctl, now, &peer_str)
            }
            // The CLI `--admin-token` is handled by `AdminAuth`, not the token store.
            Role::Admin => Err("unauthorized"),
        }
    }

    /// Re-checks whether `token_id` is currently active (TOCTOU guard after registry insertion).
    pub fn is_token_active(&self, token_id: &str) -> bool {
        if token_id.starts_with("open:") || token_id.starts_with("internal:") {
            return true;
        }
        let inner = self.inner.lock().expect("token store lock poisoned");
        match token_id {
            "cli:legacy" => inner
                .cli_legacy
                .as_ref()
                .is_some_and(|e| e.status == TokenStatus::Active),
            "cli:worker" => inner
                .cli_worker
                .as_ref()
                .is_some_and(|e| e.status == TokenStatus::Active),
            "cli:ctl" => inner
                .cli_ctl
                .as_ref()
                .is_some_and(|e| e.status == TokenStatus::Active),
            other => inner.records.get(other).is_some_and(|r| {
                r.status == TokenStatus::Active && r.expires_at.is_none_or(|e| now_secs() < e)
            }),
        }
    }

    /// Creates a new managed token for `role`, persists it atomically, and returns the
    /// one-time plaintext wire secret (`mht_<id>_<64hex>`).
    pub fn create(&self, name: &str, role: Role) -> anyhow::Result<CreatedToken> {
        self.create_with(name, role, CreateTokenOpts::default())
    }

    /// Like [`Self::create`] with an optional TTL and (ctl-only) scope.
    pub fn create_with(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
    ) -> anyhow::Result<CreatedToken> {
        self.create_with_at(name, role, opts, now_secs())
    }

    /// Like [`Self::create_with`] with an explicit clock (unix seconds), for tests.
    pub fn create_with_at(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
        now: u64,
    ) -> anyhow::Result<CreatedToken> {
        let valid_name = validate_token_name(name)?;
        let effective_ttl = if opts.enroll {
            if role != Role::Worker {
                bail!("enrollment tokens must have role worker (role is {role})");
            }
            Some(
                opts.ttl_secs
                    .unwrap_or(DEFAULT_ENROLL_TTL_SECS)
                    .clamp(MIN_ENROLL_TTL_SECS, MAX_ENROLL_TTL_SECS),
            )
        } else {
            if let Some(ttl) = opts.ttl_secs
                && !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl)
            {
                bail!("ttl_secs must be between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}");
            }
            opts.ttl_secs
        };
        let scope = match opts.scope {
            Some(sc) => {
                if role != Role::Ctl {
                    bail!("scope is only supported for ctl tokens (role is {role})");
                }
                sc.normalized()?
            }
            None => None,
        };
        let admin_level = match (role, opts.admin_level) {
            (Role::Admin, Some(level)) => Some(level),
            (Role::Admin, None) => {
                bail!("admin tokens require an admin_level (viewer, operator, or admin)")
            }
            (_, Some(_)) => bail!("admin_level is only supported for admin tokens"),
            (_, None) => None,
        };
        let mut inner = self.inner.lock().expect("token store lock poisoned");

        let mut id = format!("tk_{}", random_hex_secure(4)?);
        while inner.records.contains_key(&id) {
            id = format!("tk_{}", random_hex_secure(4)?);
        }
        let secret_hex = random_hex_secure(32)?;
        let secret = format!("mht_{id}_{secret_hex}");
        let secret_hash = sha256_hex(secret_hex.as_bytes());
        let record = TokenRecord {
            id: id.clone(),
            name: valid_name,
            role,
            status: TokenStatus::Active,
            secret_hash,
            created_at: now,
            last_used_at: None,
            last_used_peer: None,
            expires_at: effective_ttl.map(|t| now.saturating_add(t)),
            scope,
            admin_level,
            enroll: opts.enroll,
            bound_worker: None,
            max_uses: None,
            uses_count: 0,
            debug_unlimited: false,
            activation: false,
            allowed_tags: Vec::new(),
            reactivate_worker_id: None,
            require_approval: None,
        };

        let view = record_to_view_at(&record, now);
        inner.records.insert(id.clone(), record);
        if let Err(err) = inner.save_to_disk() {
            inner.records.remove(&id);
            return Err(err);
        }

        Ok(CreatedToken { view, secret })
    }

    /// Transitions a managed or synthetic CLI token to `new_status`.
    ///
    /// `Revoked` is terminal for managed tokens. Synthetic `cli:*` tokens may be
    /// frozen or unfrozen in memory, but cannot be revoked.
    pub fn set_status(&self, id: &str, new_status: TokenStatus) -> anyhow::Result<TokenRecord> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        if id.starts_with("cli:") {
            if new_status == TokenStatus::Revoked {
                bail!("CLI token `{id}` cannot be revoked (freeze it or restart without the flag)");
            }
            let entry = match id {
                "cli:legacy" => inner.cli_legacy.as_mut(),
                "cli:worker" => inner.cli_worker.as_mut(),
                "cli:ctl" => inner.cli_ctl.as_mut(),
                _ => None,
            }
            .ok_or_else(|| anyhow::anyhow!("token `{id}` not found"))?;
            entry.status = new_status;
            return Ok(entry.to_record());
        }

        let Some(prev_status) = inner.records.get(id).map(|r| r.status) else {
            bail!("token `{id}` not found");
        };
        if prev_status == TokenStatus::Revoked {
            bail!("token `{id}` is revoked (terminal state)");
        }
        if let Some(rec) = inner.records.get_mut(id) {
            rec.status = new_status;
        }
        if let Err(err) = inner.save_to_disk() {
            if let Some(rec) = inner.records.get_mut(id) {
                rec.status = prev_status;
            }
            return Err(err);
        }
        Ok(inner.records.get(id).expect("checked above").clone())
    }

    /// Sets the expiry of a managed, expiring token to `ttl_secs` from now; with `rotate` a
    /// new secret replaces the old one. Never produces an unlimited token.
    pub fn renew(
        &self,
        id: &str,
        ttl_secs: u64,
        rotate: bool,
    ) -> anyhow::Result<(TokenView, Option<String>)> {
        self.renew_at(id, ttl_secs, rotate, now_secs())
    }

    /// Like [`Self::renew`] with an explicit clock (unix seconds), for tests.
    pub fn renew_at(
        &self,
        id: &str,
        ttl_secs: u64,
        rotate: bool,
        now: u64,
    ) -> anyhow::Result<(TokenView, Option<String>)> {
        if !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl_secs) {
            bail!("ttl_secs must be between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}");
        }
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let Some(previous) = inner.records.get(id).cloned() else {
            bail!("token `{id}` not found");
        };
        match previous.status {
            TokenStatus::Active => {}
            TokenStatus::Frozen => bail!("token `{id}` is frozen; unfreeze it before renewing"),
            TokenStatus::Revoked => bail!("token `{id}` is revoked (terminal state)"),
        }
        if previous.enroll || previous.activation || previous.debug_unlimited {
            bail!("enrollment, activation and debug tokens cannot be renewed; create a new one");
        }
        if previous.expires_at.is_none() {
            bail!("token `{id}` has no expiry to renew");
        }
        let mut record = previous.clone();
        record.expires_at = Some(now.saturating_add(ttl_secs));
        let secret = if rotate {
            let secret_hex = random_hex_secure(32)?;
            record.secret_hash = sha256_hex(secret_hex.as_bytes());
            Some(format!("mht_{id}_{secret_hex}"))
        } else {
            None
        };
        let view = record_to_view_at(&record, now);
        inner.records.insert(id.to_string(), record);
        if let Err(err) = inner.save_to_disk() {
            inner.records.insert(id.to_string(), previous);
            return Err(err);
        }
        inner.expiry_reported.remove(id);
        Ok((view, secret))
    }

    /// Returns all managed tokens and configured synthetic CLI tokens.
    pub fn list(&self) -> Vec<TokenView> {
        let inner = self.inner.lock().expect("token store lock poisoned");
        let mut out = Vec::new();
        for entry in [&inner.cli_worker, &inner.cli_ctl, &inner.cli_legacy]
            .into_iter()
            .flatten()
        {
            out.push(entry.to_view());
        }
        let mut managed: Vec<&TokenRecord> = inner.records.values().collect();
        managed.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        for rec in managed {
            out.push(record_to_view(rec));
        }
        out
    }

    /// Ids of managed tokens that are still `Active` but past their expiry at `now`.
    pub fn expired_active_ids(&self, now: u64) -> Vec<String> {
        let inner = self.inner.lock().expect("token store lock poisoned");
        let mut ids: Vec<String> = inner
            .records
            .values()
            .filter(|r| r.status == TokenStatus::Active && r.expires_at.is_some_and(|e| now >= e))
            .map(|r| r.id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Returns `true` the first time `id` is reported as expired (for audit de-duplication).
    pub fn mark_expiry_reported(&self, id: &str) -> bool {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        inner.expiry_reported.insert(id.to_string())
    }

    /// Expiry time and name of a managed token, if any.
    pub fn expiry_info(&self, id: &str) -> Option<(String, Option<u64>)> {
        let inner = self.inner.lock().expect("token store lock poisoned");
        inner
            .records
            .get(id)
            .map(|r| (r.name.clone(), r.expires_at))
    }

    /// Atomically binds a one-time enrollment token to `worker_id` and clears its expiry.
    ///
    /// Re-binding to the *same* `worker_id` succeeds; binding to a different `worker_id` fails
    /// with [`BindError::AlreadyBound`].
    pub fn bind_enrollment(&self, token_id: &str, worker_id: &str) -> Result<(), BindError> {
        self.bind_enrollment_at(token_id, worker_id, now_secs())
            .map(|_| ())
    }

    /// Like [`Self::bind_enrollment`], returning whether this call performed the initial bind.
    pub fn bind_enrollment_checked(
        &self,
        token_id: &str,
        worker_id: &str,
    ) -> Result<BindOutcome, BindError> {
        self.bind_enrollment_at(token_id, worker_id, now_secs())
    }

    /// Like [`Self::bind_enrollment_checked`] with an explicit clock (unix seconds), for tests.
    pub fn bind_enrollment_at(
        &self,
        token_id: &str,
        worker_id: &str,
        now: u64,
    ) -> Result<BindOutcome, BindError> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let prev_expires_at = {
            let rec = inner.records.get_mut(token_id).ok_or(BindError::NotFound)?;
            if !rec.enroll {
                return Err(BindError::NotEnrollmentToken);
            }
            if rec.status != TokenStatus::Active {
                return Err(BindError::Inactive);
            }
            if let Some(ref existing) = rec.bound_worker {
                return if existing == worker_id {
                    Ok(BindOutcome::AlreadyBound)
                } else {
                    Err(BindError::AlreadyBound {
                        bound_worker: existing.clone(),
                    })
                };
            }
            if rec.expires_at.is_some_and(|e| now >= e) {
                return Err(BindError::Expired);
            }
            let prev = rec.expires_at;
            rec.bound_worker = Some(worker_id.to_string());
            rec.expires_at = None;
            prev
        };
        if let Err(err) = inner.save_to_disk() {
            if let Some(rec) = inner.records.get_mut(token_id) {
                rec.bound_worker = None;
                rec.expires_at = prev_expires_at;
            }
            return Err(BindError::PersistenceFailed(format!("{err:#}")));
        }
        Ok(BindOutcome::NewlyBound)
    }

    /// Creates a new G13 worker activation (or reactivation) token with bounded TTL and uses
    /// (unless `debug_unlimited == true` for a non-reactivation token).
    pub fn create_activation(
        &self,
        name: &str,
        opts: ActivationTokenOpts,
    ) -> anyhow::Result<CreatedToken> {
        self.create_activation_at(name, opts, now_secs())
    }

    /// Like [`Self::create_activation`] with an explicit clock (unix seconds), for tests.
    pub fn create_activation_at(
        &self,
        name: &str,
        opts: ActivationTokenOpts,
        now: u64,
    ) -> anyhow::Result<CreatedToken> {
        let valid_name = validate_token_name(name)?;
        let allowed_tags = crate::fleet::inventory::normalize_tags(&opts.allowed_tags)?;

        if let Some(ref wid) = opts.reactivate_worker_id {
            crate::fleet::proto::validate_worker_id(wid)
                .with_context(|| format!("invalid reactivate_worker_id `{wid}`"))?;
            if opts.debug_unlimited {
                bail!("reactivation tokens cannot have debug_unlimited=true");
            }
            match opts.max_uses {
                Some(0) => bail!("max_uses must be at least 1"),
                Some(1) | None => {}
                Some(_) => bail!("reactivation tokens must have max_uses=1"),
            }
            let Some(ttl) = opts.ttl_secs else {
                bail!("reactivation tokens require a finite ttl_secs (never unlimited)");
            };
            if !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl) {
                bail!("ttl_secs must be between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}");
            }
        } else {
            if opts.max_uses == Some(0) {
                bail!(
                    "max_uses must be at least 1 (or omitted with debug_unlimited=true for unlimited)"
                );
            }
            if (opts.ttl_secs.is_none() || opts.max_uses.is_none()) && !opts.debug_unlimited {
                bail!(
                    "unlimited activation tokens (no expiry or unlimited uses) require debug_unlimited=true"
                );
            }
            if let Some(ttl) = opts.ttl_secs
                && !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl)
            {
                bail!("ttl_secs must be between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}");
            }
        }

        let effective_max_uses = if opts.reactivate_worker_id.is_some() {
            Some(1)
        } else {
            opts.max_uses
        };
        let enroll = opts.enroll_compat
            && effective_max_uses == Some(1)
            && opts.reactivate_worker_id.is_none();

        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let mut id = format!("tk_{}", random_hex_secure(4)?);
        while inner.records.contains_key(&id) {
            id = format!("tk_{}", random_hex_secure(4)?);
        }
        let secret_hex = random_hex_secure(32)?;
        let secret = format!("mht_{id}_{secret_hex}");
        let secret_hash = sha256_hex(secret_hex.as_bytes());
        let record = TokenRecord {
            id: id.clone(),
            name: valid_name,
            role: Role::Worker,
            status: TokenStatus::Active,
            secret_hash,
            created_at: now,
            last_used_at: None,
            last_used_peer: None,
            expires_at: opts.ttl_secs.map(|t| now.saturating_add(t)),
            scope: None,
            admin_level: None,
            enroll,
            bound_worker: None,
            max_uses: effective_max_uses,
            uses_count: 0,
            debug_unlimited: opts.debug_unlimited && opts.reactivate_worker_id.is_none(),
            activation: true,
            allowed_tags,
            reactivate_worker_id: opts.reactivate_worker_id,
            require_approval: opts.require_approval,
        };

        let view = record_to_view_at(&record, now);
        inner.records.insert(id.clone(), record);
        if let Err(err) = inner.save_to_disk() {
            inner.records.remove(&id);
            return Err(err);
        }

        Ok(CreatedToken { view, secret })
    }

    /// Creates an unlimited debug worker activation token (`ttl=None, max_uses=None, debug_unlimited=true`).
    pub fn create_debug_token(
        &self,
        name: &str,
        allowed_tags: Vec<String>,
    ) -> anyhow::Result<CreatedToken> {
        self.create_debug_token_with_at(name, allowed_tags, now_secs())
    }

    /// Like [`Self::create_debug_token`] with an explicit clock (unix seconds), for tests.
    pub fn create_debug_token_with_at(
        &self,
        name: &str,
        allowed_tags: Vec<String>,
        now: u64,
    ) -> anyhow::Result<CreatedToken> {
        self.create_activation_at(
            name,
            ActivationTokenOpts {
                ttl_secs: None,
                max_uses: None,
                debug_unlimited: true,
                allowed_tags,
                reactivate_worker_id: None,
                require_approval: None,
                enroll_compat: false,
            },
            now,
        )
    }

    /// Marks an existing managed token (any role) as `debug_unlimited = true` and persists.
    pub fn set_debug_unlimited(&self, token_id: &str) -> anyhow::Result<TokenView> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let prev = {
            let rec = inner
                .records
                .get_mut(token_id)
                .ok_or_else(|| anyhow::anyhow!("token `{token_id}` not found"))?;
            if rec.status == TokenStatus::Revoked {
                bail!("token `{token_id}` is revoked (terminal state)");
            }
            if rec.reactivate_worker_id.is_some() {
                bail!("reactivation tokens cannot be marked debug_unlimited");
            }
            let prev = rec.debug_unlimited;
            rec.debug_unlimited = true;
            prev
        };
        if let Err(err) = inner.save_to_disk() {
            if let Some(rec) = inner.records.get_mut(token_id) {
                rec.debug_unlimited = prev;
            }
            return Err(err);
        }
        let rec = inner.records.get(token_id).expect("checked above");
        Ok(record_to_view(rec))
    }

    /// Verifies a presented worker activation token without incrementing `uses_count`.
    pub fn verify_activation_token(
        &self,
        presented: &str,
    ) -> Result<ActivationTokenInfo, ActivationError> {
        self.verify_activation_token_at(presented, now_secs())
    }

    /// Like [`Self::verify_activation_token`] with an explicit clock (unix seconds), for tests.
    pub fn verify_activation_token_at(
        &self,
        presented: &str,
        now: u64,
    ) -> Result<ActivationTokenInfo, ActivationError> {
        let Some((id, secret_hex)) = parse_managed_token(presented) else {
            return Err(ActivationError::Unauthorized);
        };
        let presented_hash = sha256_hex(secret_hex.as_bytes());
        let inner = self.inner.lock().expect("token store lock poisoned");
        let Some(rec) = inner.records.get(id) else {
            return Err(ActivationError::Unauthorized);
        };
        if !constant_time_eq(rec.secret_hash.as_bytes(), presented_hash.as_bytes()) {
            return Err(ActivationError::Unauthorized);
        }
        check_activation_record(rec, now)
    }

    /// Atomically redeems one use of an activation token, persisting the updated `uses_count`.
    pub fn redeem_activation(
        &self,
        token_id: &str,
        peer: SocketAddr,
    ) -> Result<ActivationTokenInfo, ActivationError> {
        self.redeem_activation_at(token_id, peer, now_secs())
    }

    /// Like [`Self::redeem_activation`] with an explicit clock (unix seconds), for tests.
    pub fn redeem_activation_at(
        &self,
        token_id: &str,
        peer: SocketAddr,
        now: u64,
    ) -> Result<ActivationTokenInfo, ActivationError> {
        let mut inner = self.inner.lock().expect("token store lock poisoned");
        let (prev_uses, prev_last_used_at, prev_last_used_peer, info) = {
            let Some(rec) = inner.records.get_mut(token_id) else {
                return Err(ActivationError::Unauthorized);
            };
            check_activation_record(rec, now)?;
            let prev_uses = rec.uses_count;
            let prev_last_used_at = rec.last_used_at;
            let prev_last_used_peer = rec.last_used_peer.clone();
            rec.uses_count = rec.uses_count.saturating_add(1);
            rec.last_used_at = Some(now);
            rec.last_used_peer = Some(peer.to_string());
            let info = activation_info_from_record(rec);
            (prev_uses, prev_last_used_at, prev_last_used_peer, info)
        };
        if let Err(err) = inner.save_to_disk() {
            if let Some(rec) = inner.records.get_mut(token_id) {
                rec.uses_count = prev_uses;
                rec.last_used_at = prev_last_used_at;
                rec.last_used_peer = prev_last_used_peer;
            }
            return Err(ActivationError::PersistenceFailed(format!("{err:#}")));
        }
        Ok(info)
    }
}

fn check_activation_record(
    rec: &TokenRecord,
    now: u64,
) -> Result<ActivationTokenInfo, ActivationError> {
    if rec.role != Role::Worker {
        return Err(ActivationError::Unauthorized);
    }
    match rec.status {
        TokenStatus::Active => {}
        TokenStatus::Frozen => return Err(ActivationError::Frozen),
        TokenStatus::Revoked => return Err(ActivationError::Unauthorized),
    }
    if rec.expires_at.is_some_and(|e| now >= e) {
        return Err(ActivationError::Expired);
    }
    if rec.max_uses.is_some_and(|m| rec.uses_count >= m) {
        return Err(ActivationError::Exhausted);
    }
    if !rec.activation && rec.enroll && rec.bound_worker.is_some() {
        return Err(ActivationError::Exhausted);
    }
    Ok(activation_info_from_record(rec))
}

fn activation_info_from_record(rec: &TokenRecord) -> ActivationTokenInfo {
    ActivationTokenInfo {
        token_id: rec.id.clone(),
        token_name: rec.name.clone(),
        allowed_tags: rec.allowed_tags.clone(),
        reactivate_worker_id: rec.reactivate_worker_id.clone(),
        require_approval: rec.require_approval,
        remaining_uses: rec.max_uses.map(|m| m.saturating_sub(rec.uses_count)),
        debug_unlimited: rec.debug_unlimited,
    }
}

impl TokenStoreInner {
    fn role_is_open(&self, role: Role, peer: SocketAddr) -> bool {
        let has_cli = match role {
            Role::Worker => self.cli_worker.is_some() || self.cli_legacy.is_some(),
            // G5: the worker CLI token no longer *authenticates* as a client, but its
            // presence still closes open (unauthenticated) client mode — the operator
            // configured explicit credentials, so no anonymous ACP clients.
            Role::Client => self.cli_legacy.is_some() || self.cli_worker.is_some(),
            Role::Ctl => self.cli_ctl.is_some() || self.cli_legacy.is_some(),
            // Admin panel credentials are never "open".
            Role::Admin => return false,
        };
        if has_cli {
            return false;
        }
        if self.records.values().any(|r| r.role == role) {
            return false;
        }
        if role == Role::Ctl && !peer.ip().is_loopback() {
            return false;
        }
        true
    }

    fn maybe_flush_last_used(&mut self) {
        if self.path.is_none() {
            return;
        }
        let should_flush = self
            .last_flush
            .is_none_or(|t| t.elapsed() >= LAST_USED_FLUSH_INTERVAL);
        if should_flush {
            let _ = self.save_to_disk();
        }
    }

    fn save_to_disk(&mut self) -> anyhow::Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let mut tokens: Vec<TokenRecord> = self.records.values().cloned().collect();
        tokens.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        let payload = PersistedStore { version: 1, tokens };
        let mut json =
            serde_json::to_vec_pretty(&payload).context("failed to serialize token store")?;
        json.push(b'\n');

        write_atomic_secure(path, &json)?;
        self.last_flush = Some(Instant::now());
        Ok(())
    }
}

fn authenticate_cli_entry(
    entry: Option<&mut CliTokenEntry>,
    presented_hash: &str,
    role: Role,
    now: u64,
    peer_str: &str,
) -> Result<AuthIdentity, &'static str> {
    let Some(cli) = entry else {
        return Err("unauthorized");
    };
    if !constant_time_eq(cli.secret_hash.as_bytes(), presented_hash.as_bytes()) {
        return Err("unauthorized");
    }
    if cli.status != TokenStatus::Active {
        return Err("token_frozen");
    }
    cli.last_used_at = Some(now);
    cli.last_used_peer = Some(peer_str.to_string());
    Ok(AuthIdentity {
        token_id: cli.id.to_string(),
        token_name: cli.name.to_string(),
        role,
        source: TokenSource::Cli,
        scope: None,
        admin_level: None,
        enroll: false,
    })
}

fn record_to_view(rec: &TokenRecord) -> TokenView {
    record_to_view_at(rec, now_secs())
}

fn effective_status(status: TokenStatus, expired: bool, exhausted: bool) -> String {
    match status {
        TokenStatus::Active if expired => "expired".to_string(),
        TokenStatus::Active if exhausted => "exhausted".to_string(),
        other => other.to_string(),
    }
}

fn record_to_view_at(rec: &TokenRecord, now: u64) -> TokenView {
    TokenView {
        id: rec.id.clone(),
        name: rec.name.clone(),
        role: rec.role,
        status: rec.status,
        effective_status: effective_status(
            rec.status,
            rec.expires_at.is_some_and(|e| now >= e),
            rec.max_uses.is_some_and(|m| rec.uses_count >= m),
        ),
        source: TokenSource::Managed,
        created_at: rec.created_at,
        last_used_at: rec.last_used_at,
        last_used_peer: rec.last_used_peer.clone(),
        active_connections: 0,
        connected_ids: Vec::new(),
        expires_at: rec.expires_at,
        expired: rec.expires_at.is_some_and(|e| now >= e),
        expiring_soon: rec.status == TokenStatus::Active
            && rec
                .expires_at
                .is_some_and(|e| now < e && e - now <= EXPIRING_SOON_SECS),
        scope: rec.scope.clone(),
        admin_level: rec.admin_level,
        enroll: rec.enroll,
        bound_worker: rec.bound_worker.clone(),
        max_uses: rec.max_uses,
        uses_count: rec.uses_count,
        remaining_uses: rec.max_uses.map(|m| m.saturating_sub(rec.uses_count)),
        exhausted: rec.max_uses.is_some_and(|m| rec.uses_count >= m),
        debug_unlimited: rec.debug_unlimited,
        activation: rec.activation,
        allowed_tags: rec.allowed_tags.clone(),
        reactivate_worker_id: rec.reactivate_worker_id.clone(),
    }
}

fn validate_token_name(name: &str) -> anyhow::Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        bail!("token name must be 1..=64 characters");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
    {
        bail!("token name may only contain [A-Za-z0-9 ._-]");
    }
    Ok(trimmed.to_string())
}

fn parse_managed_token(raw: &str) -> Option<(&str, &str)> {
    let rest = raw.strip_prefix("mht_")?;
    let (id, secret_hex) = rest.rsplit_once('_')?;
    let id_hex = id.strip_prefix("tk_")?;
    if id_hex.len() != 8
        || !id_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    if secret_hex.len() != 64
        || !secret_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some((id, secret_hex))
}

fn sha256_hex(data: &[u8]) -> String {
    let d = digest(&SHA256, data);
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn verify_secure_file_permissions(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)
            .with_context(|| format!("failed to stat token store {path:?}"))?;
        let mode = meta.permissions().mode();
        if (mode & 0o077) != 0 {
            bail!(
                "refusing to load token store {path:?} with insecure permissions {:04o} (must be 0600 or stricter)",
                mode & 0o777
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn write_atomic_secure(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)
                .with_context(|| format!("failed to create token store directory {p:?}"))?;
            p
        }
        _ => Path::new("."),
    };

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tokens.json");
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
            .with_context(|| format!("failed to open temp token store {tmp_path:?}"))?;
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

fn non_empty_os_str(val: Option<&OsStr>) -> Option<&OsStr> {
    val.filter(|s| !s.to_string_lossy().trim().is_empty())
}

fn resolve_token_store_path(
    override_dir: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    if let Some(dir) = non_empty_os_str(override_dir) {
        return PathBuf::from(dir).join("tokens.json");
    }
    if let Some(xdg) = non_empty_os_str(xdg_config_home) {
        return PathBuf::from(xdg).join("mini_harness").join("tokens.json");
    }
    if let Some(home_dir) = non_empty_os_str(home) {
        return PathBuf::from(home_dir)
            .join(".config")
            .join("mini_harness")
            .join("tokens.json");
    }
    PathBuf::from(".mini_harness").join("tokens.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::TempDir;

    #[test]
    fn role_parse_and_display_roundtrip() {
        for (raw, role) in [
            ("worker", Role::Worker),
            ("CLIENT", Role::Client),
            (" Ctl ", Role::Ctl),
            ("admin", Role::Admin),
        ] {
            let parsed: Role = raw.parse().unwrap();
            assert_eq!(parsed, role);
            assert_eq!(parsed.to_string().parse::<Role>().unwrap(), role);
        }
        assert!("root".parse::<Role>().is_err());
    }

    #[test]
    fn managed_token_format_parse_and_constant_time_auth() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        let created = store.create("gpu-prod-1", Role::Worker).unwrap();
        assert!(created.view.id.starts_with("tk_"));
        assert_eq!(created.view.id.len(), 11);
        assert!(
            created
                .secret
                .starts_with(&format!("mht_{}_", created.view.id))
        );
        assert!(parse_managed_token(&created.secret).is_some());

        let peer: SocketAddr = "10.0.0.5:4100".parse().unwrap();
        let id = store
            .authenticate(Role::Worker, Some(&created.secret), peer)
            .unwrap();
        assert_eq!(id.token_id, created.view.id);
        assert_eq!(id.token_name, "gpu-prod-1");
        assert_eq!(id.role, Role::Worker);
        assert_eq!(id.source, TokenSource::Managed);

        // Wrong secret with valid id fails.
        let bad_secret = format!("mht_{}_{}", created.view.id, "0".repeat(64));
        assert_eq!(
            store
                .authenticate(Role::Worker, Some(&bad_secret), peer)
                .unwrap_err(),
            "unauthorized"
        );

        // Wrong role fails even with valid secret.
        assert_eq!(
            store
                .authenticate(Role::Client, Some(&created.secret), peer)
                .unwrap_err(),
            "unauthorized"
        );
        assert_eq!(
            store
                .authenticate(
                    Role::Ctl,
                    Some(&created.secret),
                    "127.0.0.1:4100".parse().unwrap()
                )
                .unwrap_err(),
            "unauthorized"
        );
    }

    #[test]
    fn status_transitions_and_revoked_is_terminal() {
        let store = TokenStore::new(None, Some("legacy-sec".into()), None, None).unwrap();
        let created = store.create("builder", Role::Worker).unwrap();
        let id = &created.view.id;
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();

        assert!(store.is_token_active(id));
        let frozen = store.set_status(id, TokenStatus::Frozen).unwrap();
        assert_eq!(frozen.status, TokenStatus::Frozen);
        assert!(!store.is_token_active(id));
        assert_eq!(
            store
                .authenticate(Role::Worker, Some(&created.secret), peer)
                .unwrap_err(),
            "token_frozen"
        );

        let unfrozen = store.set_status(id, TokenStatus::Active).unwrap();
        assert_eq!(unfrozen.status, TokenStatus::Active);
        assert!(store.is_token_active(id));
        assert!(
            store
                .authenticate(Role::Worker, Some(&created.secret), peer)
                .is_ok()
        );

        let revoked = store.set_status(id, TokenStatus::Revoked).unwrap();
        assert_eq!(revoked.status, TokenStatus::Revoked);
        assert!(!store.is_token_active(id));
        assert_eq!(
            store
                .authenticate(Role::Worker, Some(&created.secret), peer)
                .unwrap_err(),
            "unauthorized"
        );

        // Revoked is terminal: unfreeze or freeze must error.
        assert!(store.set_status(id, TokenStatus::Active).is_err());
        assert!(store.set_status(id, TokenStatus::Frozen).is_err());

        // CLI token can be frozen/unfrozen, not revoked.
        assert!(store.set_status("cli:legacy", TokenStatus::Frozen).is_ok());
        assert!(!store.is_token_active("cli:legacy"));
        assert_eq!(
            store
                .authenticate(Role::Worker, Some("legacy-sec"), peer)
                .unwrap_err(),
            "token_frozen"
        );
        assert!(
            store
                .set_status("cli:legacy", TokenStatus::Revoked)
                .is_err()
        );
        assert!(store.set_status("cli:legacy", TokenStatus::Active).is_ok());
        assert!(
            store
                .authenticate(Role::Worker, Some("legacy-sec"), peer)
                .is_ok()
        );
    }

    #[test]
    fn freezing_or_revoking_last_token_never_reopens_open_mode() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        let loopback: SocketAddr = "127.0.0.1:5000".parse().unwrap();

        // Initially open for Worker.
        assert_eq!(
            store
                .authenticate(Role::Worker, None, loopback)
                .unwrap()
                .token_id,
            "open:worker"
        );
        // Presenting an arbitrary token even in open mode is rejected.
        assert_eq!(
            store
                .authenticate(Role::Worker, Some("bogus"), loopback)
                .unwrap_err(),
            "unauthorized"
        );

        let created = store.create("w1", Role::Worker).unwrap();
        // Now Worker requires token.
        assert_eq!(
            store
                .authenticate(Role::Worker, None, loopback)
                .unwrap_err(),
            "unauthorized"
        );

        // Freezing last worker token keeps open mode CLOSED.
        store
            .set_status(&created.view.id, TokenStatus::Frozen)
            .unwrap();
        assert_eq!(
            store
                .authenticate(Role::Worker, None, loopback)
                .unwrap_err(),
            "unauthorized"
        );

        // Revoking last worker token keeps open mode CLOSED.
        store
            .set_status(&created.view.id, TokenStatus::Revoked)
            .unwrap();
        assert_eq!(
            store
                .authenticate(Role::Worker, None, loopback)
                .unwrap_err(),
            "unauthorized"
        );

        // Unrelated roles (Client, Ctl on loopback) remain open.
        assert_eq!(
            store
                .authenticate(Role::Client, None, loopback)
                .unwrap()
                .token_id,
            "open:client"
        );
        assert_eq!(
            store
                .authenticate(Role::Ctl, None, loopback)
                .unwrap()
                .token_id,
            "open:ctl"
        );
    }

    #[test]
    fn internal_ctl_token_loopback_only_and_not_persisted() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tokens.json");
        let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
        let internal = store.register_internal_ctl_token().unwrap();
        let loopback: SocketAddr = "127.0.0.1:7777".parse().unwrap();
        let remote: SocketAddr = "192.168.1.10:7777".parse().unwrap();

        let auth = store
            .authenticate(Role::Ctl, Some(&internal), loopback)
            .unwrap();
        assert_eq!(auth.token_id, "internal:admin-agent");
        assert!(store.is_token_active(&auth.token_id));

        assert_eq!(
            store
                .authenticate(Role::Ctl, Some(&internal), remote)
                .unwrap_err(),
            "unauthorized"
        );
        assert_eq!(
            store
                .authenticate(Role::Worker, Some(&internal), loopback)
                .unwrap_err(),
            "unauthorized"
        );
        assert!(!path.exists());
    }

    #[test]
    fn atomic_save_reload_and_unix_permissions_enforcement() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sub").join("tokens.json");

        let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
        let created = store.create("alpha", Role::Client).unwrap();
        assert!(path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reload works cleanly.
        let reloaded = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
        let list = reloaded.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, created.view.id);
        let peer: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        assert!(
            reloaded
                .authenticate(Role::Client, Some(&created.secret), peer)
                .is_ok()
        );

        // World/group-readable 0644 file must be refused on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(TokenStore::new(Some(path.clone()), None, None, None).is_err());
        }
    }

    #[test]
    fn default_token_store_path_precedence() {
        let p1 = resolve_token_store_path(
            Some(&OsString::from("/custom/cfg")),
            Some(&OsString::from("/xdg/cfg")),
            Some(&OsString::from("/home/u")),
        );
        assert_eq!(p1, PathBuf::from("/custom/cfg/tokens.json"));

        let p2 = resolve_token_store_path(
            None,
            Some(&OsString::from("/xdg/cfg")),
            Some(&OsString::from("/home/u")),
        );
        assert_eq!(p2, PathBuf::from("/xdg/cfg/mini_harness/tokens.json"));

        let p3 = resolve_token_store_path(None, None, Some(&OsString::from("/home/u")));
        assert_eq!(
            p3,
            PathBuf::from("/home/u/.config/mini_harness/tokens.json")
        );
    }

    #[test]
    fn token_name_validation_rules() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        assert!(store.create("valid name_01-prod.x", Role::Worker).is_ok());
        assert!(store.create("", Role::Worker).is_err());
        assert!(store.create("   ", Role::Worker).is_err());
        assert!(store.create(&"a".repeat(65), Role::Worker).is_err());
        assert!(store.create("bad/name", Role::Worker).is_err());
        assert!(store.create("bad:name", Role::Worker).is_err());
    }

    fn peer() -> SocketAddr {
        "10.0.0.5:4100".parse().unwrap()
    }

    #[test]
    fn expired_token_is_rejected_and_listed_as_expired() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        let t0 = 1_000_000u64;
        let created = store
            .create_with_at(
                "ttl",
                Role::Worker,
                CreateTokenOpts {
                    ttl_secs: Some(120),
                    scope: None,
                    ..Default::default()
                },
                t0,
            )
            .unwrap();
        assert_eq!(created.view.expires_at, Some(t0 + 120));
        assert!(!created.view.expired);
        assert!(
            store
                .authenticate_at(Role::Worker, Some(&created.secret), peer(), t0 + 119)
                .is_ok()
        );
        assert_eq!(
            store
                .authenticate_at(Role::Worker, Some(&created.secret), peer(), t0 + 120)
                .unwrap_err(),
            "token_expired"
        );
        assert_eq!(store.expired_active_ids(t0 + 119), Vec::<String>::new());
        assert_eq!(
            store.expired_active_ids(t0 + 120),
            vec![created.view.id.clone()]
        );
        assert!(store.mark_expiry_reported(&created.view.id));
        assert!(!store.mark_expiry_reported(&created.view.id));
        // Real clock is far past t0 + 120.
        assert!(store.list()[0].expired);
        assert!(!store.is_token_active(&created.view.id));
    }

    #[test]
    fn ttl_bounds_are_validated() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        for ttl in [0, 59, MAX_TOKEN_TTL_SECS + 1] {
            let opts = CreateTokenOpts {
                ttl_secs: Some(ttl),
                scope: None,
                ..Default::default()
            };
            assert!(store.create_with("x", Role::Worker, opts).is_err(), "{ttl}");
        }
        for ttl in [60, MAX_TOKEN_TTL_SECS] {
            let opts = CreateTokenOpts {
                ttl_secs: Some(ttl),
                scope: None,
                ..Default::default()
            };
            assert!(store.create_with("x", Role::Worker, opts).is_ok(), "{ttl}");
        }
    }

    #[test]
    fn old_json_without_expiry_or_scope_loads() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tokens.json");
        let hash = sha256_hex(b"abc");
        let raw = format!(
            r#"{{"version":1,"tokens":[{{"id":"tk_00000001","name":"old","role":"ctl","status":"active","secret_hash":"{hash}","created_at":5,"last_used_at":null,"last_used_peer":null}}]}}"#
        );
        write_atomic_secure(&path, raw.as_bytes()).unwrap();
        let store = TokenStore::new(Some(path), None, None, None).unwrap();
        let views = store.list();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].expires_at, None);
        assert!(!views[0].expired);
        assert_eq!(views[0].scope, None);
    }

    #[test]
    fn scope_round_trips_through_disk_and_auth() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tokens.json");
        let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
        let created = store
            .create_with(
                "scoped",
                Role::Ctl,
                CreateTokenOpts {
                    ttl_secs: Some(3600),
                    scope: Some(TokenScope {
                        workers: vec![" tag:web, w-1 ".into(), "w-1".into()],
                        actions: vec!["Exec".into(), "list".into(), "exec".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let expect = TokenScope {
            workers: vec!["tag:web".into(), "w-1".into()],
            actions: vec!["exec".into(), "list".into()],
            ..Default::default()
        };
        assert_eq!(created.view.scope.as_ref(), Some(&expect));

        let reloaded = TokenStore::new(Some(path), None, None, None).unwrap();
        let ident = reloaded
            .authenticate(
                Role::Ctl,
                Some(&created.secret),
                "127.0.0.1:1".parse().unwrap(),
            )
            .unwrap();
        assert_eq!(ident.scope, Some(expect));
        assert!(reloaded.list()[0].expires_at.is_some());
    }

    #[test]
    fn scope_validation_and_role_restriction() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        let scope = || {
            Some(TokenScope {
                workers: vec!["w-1".into()],
                actions: vec![],
                ..Default::default()
            })
        };
        for role in [Role::Worker, Role::Client] {
            let err = store
                .create_with(
                    "x",
                    role,
                    CreateTokenOpts {
                        ttl_secs: None,
                        scope: scope(),
                        ..Default::default()
                    },
                )
                .unwrap_err();
            assert!(err.to_string().contains("only supported for ctl"), "{err}");
        }
        let bad_action = TokenScope {
            workers: vec![],
            actions: vec!["rm".into()],
            ..Default::default()
        };
        assert!(
            store
                .create_with(
                    "x",
                    Role::Ctl,
                    CreateTokenOpts {
                        ttl_secs: None,
                        scope: Some(bad_action),
                        ..Default::default()
                    }
                )
                .is_err()
        );
        // An empty scope normalizes to unrestricted.
        let created = store
            .create_with(
                "x",
                Role::Ctl,
                CreateTokenOpts {
                    ttl_secs: None,
                    scope: Some(TokenScope::default()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(created.view.scope, None);

        // G6: the new per-tool actions are accepted scope actions.
        let mut sc = TokenScope::default();
        for a in ["edit", "subagent"] {
            sc.actions.push(a.into());
        }
        assert!(
            store
                .create_with(
                    "x",
                    Role::Ctl,
                    CreateTokenOpts {
                        ttl_secs: None,
                        scope: Some(sc),
                        ..Default::default()
                    }
                )
                .is_ok()
        );
    }

    #[test]
    fn worker_cli_token_never_authenticates_as_client_g5() {
        // `--worker-token` is a worker credential; presenting it to a client (legacy ACP)
        // connection must fail, with or without a separate legacy token configured.
        let store = TokenStore::new(
            None,
            None,
            Some("worker-secret-0123456789abcdef".into()),
            None,
        )
        .unwrap();
        let peer: SocketAddr = "127.0.0.1:6000".parse().unwrap();
        assert_eq!(
            store
                .authenticate(Role::Worker, Some("worker-secret-0123456789abcdef"), peer)
                .unwrap()
                .token_id,
            "cli:worker"
        );
        assert_eq!(
            store
                .authenticate(Role::Client, Some("worker-secret-0123456789abcdef"), peer)
                .unwrap_err(),
            "unauthorized"
        );

        // With both configured, only the legacy token opens client connections.
        let store2 = TokenStore::new(
            None,
            Some("legacy-client-secret-0123456789".into()),
            Some("worker-secret-0123456789abcdef".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            store2
                .authenticate(Role::Client, Some("legacy-client-secret-0123456789"), peer)
                .unwrap()
                .token_id,
            "cli:legacy"
        );
        assert_eq!(
            store2
                .authenticate(Role::Client, Some("worker-secret-0123456789abcdef"), peer)
                .unwrap_err(),
            "unauthorized"
        );

        // Open-mode client role is not granted just because a worker token exists.
        let store3 = TokenStore::new(
            None,
            None,
            Some("worker-secret-0123456789abcdef".into()),
            None,
        )
        .unwrap();
        // No client-role credential and no client records => open is allowed (loopback only
        // matters for ctl); verify worker token does not satisfy the client role.
        assert_eq!(
            store3
                .authenticate(Role::Client, Some("worker-secret-0123456789abcdef"), peer)
                .unwrap_err(),
            "unauthorized"
        );
    }

    #[test]
    fn scope_action_for_tool_maps_read_only_and_mutating_tools_g6() {
        assert_eq!(crate::fleet::tokens::action_for_tool("ls"), "tool");
        assert_eq!(crate::fleet::tokens::action_for_tool("read"), "tool");
        assert_eq!(crate::fleet::tokens::action_for_tool("search"), "tool");
        assert_eq!(crate::fleet::tokens::action_for_tool("shell"), "exec");
        assert_eq!(crate::fleet::tokens::action_for_tool("edit"), "edit");
        assert_eq!(
            crate::fleet::tokens::action_for_tool("subagent"),
            "subagent"
        );
        // Unknown tools fail closed: they require `exec`.
        assert_eq!(crate::fleet::tokens::action_for_tool("mystery"), "exec");
    }

    #[test]
    fn empty_cli_secrets_are_rejected_and_weak_ones_warned_g8() {
        assert!(
            TokenStore::new(None, Some("   ".into()), None, None).is_err(),
            "empty CLI secret must be rejected"
        );
        // Weak-secret warning must not panic and must not contain the secret itself.
        crate::fleet::tokens::warn_if_weak_secret("CLI --token", "short");
        assert_eq!(MIN_RECOMMENDED_SECRET_LEN, 32);
    }
    #[test]
    fn admin_tokens_are_role_separated_and_need_a_level() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert!(store.create("a", Role::Admin).is_err());
        let bad = CreateTokenOpts {
            admin_level: Some(AdminLevel::Viewer),
            ..Default::default()
        };
        assert!(store.create_with("a", Role::Worker, bad.clone()).is_err());
        let admin = store.create_with("ops", Role::Admin, bad).unwrap();
        assert_eq!(admin.view.admin_level, Some(AdminLevel::Viewer));
        let id = store
            .authenticate(Role::Admin, Some(&admin.secret), peer)
            .unwrap();
        assert_eq!(id.admin_level, Some(AdminLevel::Viewer));
        // Admin-panel token is useless on every fleet handshake.
        for role in [Role::Worker, Role::Client, Role::Ctl] {
            assert!(
                store.authenticate(role, Some(&admin.secret), peer).is_err(),
                "{role}"
            );
        }
        // And fleet tokens are useless for the admin panel.
        for role in [Role::Worker, Role::Client, Role::Ctl] {
            let t = store.create(&format!("t-{role}"), role).unwrap();
            assert!(
                store
                    .authenticate(Role::Admin, Some(&t.secret), peer)
                    .is_err(),
                "{role}"
            );
        }
        // Never open without credentials.
        assert!(store.authenticate(Role::Admin, None, peer).is_err());
        assert!(AdminLevel::Viewer < AdminLevel::Operator);
        assert!(AdminLevel::Operator < AdminLevel::Admin);
    }

    #[test]
    fn enrollment_token_binds_once_clears_expiry_and_rejects_second_worker() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tokens.json");
        let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
        let t0 = 1_000_000u64;

        // Non-worker roles cannot be enrollment tokens.
        assert!(
            store
                .create_with_at(
                    "bad",
                    Role::Ctl,
                    CreateTokenOpts {
                        enroll: true,
                        ..Default::default()
                    },
                    t0,
                )
                .is_err()
        );

        // Default TTL is 900s, clamped to 60..=86400.
        let default_ttl = store
            .create_with_at(
                "enr-default",
                Role::Worker,
                CreateTokenOpts {
                    enroll: true,
                    ..Default::default()
                },
                t0,
            )
            .unwrap();
        assert!(default_ttl.view.enroll);
        assert_eq!(default_ttl.view.bound_worker, None);
        assert_eq!(default_ttl.view.expires_at, Some(t0 + 900));

        let clamped_low = store
            .create_with_at(
                "enr-low",
                Role::Worker,
                CreateTokenOpts {
                    ttl_secs: Some(5),
                    enroll: true,
                    ..Default::default()
                },
                t0,
            )
            .unwrap();
        assert_eq!(clamped_low.view.expires_at, Some(t0 + 60));

        let clamped_high = store
            .create_with_at(
                "enr-high",
                Role::Worker,
                CreateTokenOpts {
                    ttl_secs: Some(999_999),
                    enroll: true,
                    ..Default::default()
                },
                t0,
            )
            .unwrap();
        assert_eq!(clamped_high.view.expires_at, Some(t0 + 86_400));

        // First bind succeeds and clears expires_at.
        let outcome = store
            .bind_enrollment_at(&default_ttl.view.id, "worker-a", t0 + 10)
            .unwrap();
        assert_eq!(outcome, BindOutcome::NewlyBound);

        let view = store
            .list()
            .into_iter()
            .find(|v| v.id == default_ttl.view.id)
            .unwrap();
        assert!(view.enroll);
        assert_eq!(view.bound_worker.as_deref(), Some("worker-a"));
        assert_eq!(view.expires_at, None);
        assert!(!view.expired);

        // Same worker can re-bind and authenticate even long after the original TTL.
        assert_eq!(
            store
                .bind_enrollment_at(&default_ttl.view.id, "worker-a", t0 + 100_000)
                .unwrap(),
            BindOutcome::AlreadyBound
        );
        assert!(
            store
                .authenticate_at(
                    Role::Worker,
                    Some(&default_ttl.secret),
                    peer(),
                    t0 + 100_000
                )
                .is_ok()
        );

        // Second worker id is rejected.
        assert_eq!(
            store
                .bind_enrollment_at(&default_ttl.view.id, "worker-b", t0 + 20)
                .unwrap_err(),
            BindError::AlreadyBound {
                bound_worker: "worker-a".to_string()
            }
        );

        // Persisted across reload.
        let reloaded = TokenStore::new(Some(path), None, None, None).unwrap();
        let reloaded_view = reloaded
            .list()
            .into_iter()
            .find(|v| v.id == default_ttl.view.id)
            .unwrap();
        assert!(reloaded_view.enroll);
        assert_eq!(reloaded_view.bound_worker.as_deref(), Some("worker-a"));
        assert_eq!(reloaded_view.expires_at, None);
        assert_eq!(
            reloaded.bind_enrollment(&default_ttl.view.id, "worker-b"),
            Err(BindError::AlreadyBound {
                bound_worker: "worker-a".to_string()
            })
        );
    }

    #[test]
    fn enrollment_concurrent_bind_single_winner() {
        use std::sync::{Arc, Barrier};

        let store = Arc::new(TokenStore::new(None, None, None, None).unwrap());
        let created = store
            .create_with(
                "race",
                Role::Worker,
                CreateTokenOpts {
                    enroll: true,
                    ttl_secs: Some(900),
                    ..Default::default()
                },
            )
            .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let results: Vec<Result<(), BindError>> = std::thread::scope(|s| {
            let h1 = s.spawn({
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                let id = created.view.id.clone();
                move || {
                    barrier.wait();
                    store.bind_enrollment(&id, "worker-1")
                }
            });
            let h2 = s.spawn({
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                let id = created.view.id.clone();
                move || {
                    barrier.wait();
                    store.bind_enrollment(&id, "worker-2")
                }
            });
            vec![h1.join().unwrap(), h2.join().unwrap()]
        });

        let ok_count = results.iter().filter(|r| r.is_ok()).count();
        let bound_err_count = results
            .iter()
            .filter(|r| matches!(r, Err(BindError::AlreadyBound { .. })))
            .count();
        assert_eq!(ok_count, 1, "{results:?}");
        assert_eq!(bound_err_count, 1, "{results:?}");
    }

    #[test]
    fn old_json_without_enroll_fields_loads() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tokens.json");
        let hash = sha256_hex(b"abc");
        let raw = format!(
            r#"{{"version":1,"tokens":[{{"id":"tk_00000002","name":"legacy","role":"worker","status":"active","secret_hash":"{hash}","created_at":5,"last_used_at":null,"last_used_peer":null}}]}}"#
        );
        write_atomic_secure(&path, raw.as_bytes()).unwrap();
        let store = TokenStore::new(Some(path), None, None, None).unwrap();
        let views = store.list();
        assert_eq!(views.len(), 1);
        assert!(!views[0].enroll);
        assert_eq!(views[0].bound_worker, None);
        assert_eq!(views[0].max_uses, None);
        assert_eq!(views[0].uses_count, 0);
        assert!(!views[0].debug_unlimited);
        assert!(!views[0].activation);
        assert!(views[0].allowed_tags.is_empty());
        assert_eq!(views[0].reactivate_worker_id, None);
    }

    #[test]
    fn activation_token_creation_requires_bounds_unless_debug_unlimited() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        let t0 = 1_000_000u64;

        // Omitting ttl_secs or max_uses without debug_unlimited=true fails.
        assert!(
            store
                .create_activation_at(
                    "no-ttl",
                    ActivationTokenOpts {
                        ttl_secs: None,
                        max_uses: Some(1),
                        debug_unlimited: false,
                        ..Default::default()
                    },
                    t0,
                )
                .is_err()
        );
        assert!(
            store
                .create_activation_at(
                    "no-uses",
                    ActivationTokenOpts {
                        ttl_secs: Some(300),
                        max_uses: None,
                        debug_unlimited: false,
                        ..Default::default()
                    },
                    t0,
                )
                .is_err()
        );
        assert!(
            store
                .create_activation_at(
                    "zero-uses",
                    ActivationTokenOpts {
                        ttl_secs: Some(300),
                        max_uses: Some(0),
                        debug_unlimited: true,
                        ..Default::default()
                    },
                    t0,
                )
                .is_err()
        );
        // Invalid tag rejected.
        assert!(
            store
                .create_activation_at(
                    "bad-tag",
                    ActivationTokenOpts {
                        ttl_secs: Some(300),
                        max_uses: Some(1),
                        allowed_tags: vec!["bad tag".to_string()],
                        ..Default::default()
                    },
                    t0,
                )
                .is_err()
        );

        // Debug unlimited token works and persists.
        let dbg = store
            .create_debug_token_with_at("debug-open", vec!["gpu".into(), "dev".into()], t0)
            .unwrap();
        assert!(dbg.view.activation);
        assert!(dbg.view.debug_unlimited);
        assert_eq!(dbg.view.expires_at, None);
        assert_eq!(dbg.view.max_uses, None);
        assert_eq!(dbg.view.remaining_uses, None);
        assert!(!dbg.view.exhausted);
        assert_eq!(dbg.view.allowed_tags, vec!["dev", "gpu"]);
    }

    #[test]
    fn activation_token_verify_redeem_exhaustion_and_persistence() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tokens.json");
        let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
        let t0 = 1_000_000u64;

        let created = store
            .create_activation_at(
                "fleet-batch",
                ActivationTokenOpts {
                    ttl_secs: Some(600),
                    max_uses: Some(2),
                    debug_unlimited: false,
                    allowed_tags: vec!["gpu".into(), "linux".into()],
                    reactivate_worker_id: None,
                    require_approval: Some(true),
                    enroll_compat: false,
                },
                t0,
            )
            .unwrap();
        assert_eq!(created.view.max_uses, Some(2));
        assert_eq!(created.view.uses_count, 0);
        assert_eq!(created.view.remaining_uses, Some(2));
        assert!(!created.view.exhausted);
        assert!(created.view.activation);

        // Verify does not consume a use.
        let v1 = store
            .verify_activation_token_at(&created.secret, t0 + 10)
            .unwrap();
        assert_eq!(v1.remaining_uses, Some(2));
        assert_eq!(v1.allowed_tags, vec!["gpu", "linux"]);
        assert_eq!(v1.require_approval, Some(true));

        // First redeem.
        let r1 = store
            .redeem_activation_at(&created.view.id, peer(), t0 + 20)
            .unwrap();
        assert_eq!(r1.remaining_uses, Some(1));

        // Reload from disk and verify remaining_uses == 1.
        let reloaded = TokenStore::new(Some(path), None, None, None).unwrap();
        let v2 = reloaded
            .verify_activation_token_at(&created.secret, t0 + 30)
            .unwrap();
        assert_eq!(v2.remaining_uses, Some(1));

        // Expired at t0 + 600.
        assert_eq!(
            reloaded
                .verify_activation_token_at(&created.secret, t0 + 600)
                .unwrap_err(),
            ActivationError::Expired
        );

        // Second redeem succeeds before expiry, then exhausted.
        let r2 = reloaded
            .redeem_activation_at(&created.view.id, peer(), t0 + 40)
            .unwrap();
        assert_eq!(r2.remaining_uses, Some(0));
        assert_eq!(
            reloaded
                .verify_activation_token_at(&created.secret, t0 + 41)
                .unwrap_err(),
            ActivationError::Exhausted
        );
        assert_eq!(
            reloaded
                .redeem_activation_at(&created.view.id, peer(), t0 + 41)
                .unwrap_err(),
            ActivationError::Exhausted
        );

        let view = reloaded
            .list()
            .into_iter()
            .find(|v| v.id == created.view.id)
            .unwrap();
        assert_eq!(view.uses_count, 2);
        assert_eq!(view.remaining_uses, Some(0));
        assert!(view.exhausted);
    }

    #[test]
    fn reactivation_token_and_frozen_revoked_and_legacy_enroll_checks() {
        let store = TokenStore::new(None, None, None, None).unwrap();
        let t0 = 1_000_000u64;

        // Reactivation token cannot be debug_unlimited, multi-use, or missing TTL.
        assert!(
            store
                .create_activation_at(
                    "bad-re-1",
                    ActivationTokenOpts {
                        ttl_secs: Some(300),
                        max_uses: Some(1),
                        debug_unlimited: true,
                        reactivate_worker_id: Some("w-1".into()),
                        ..Default::default()
                    },
                    t0,
                )
                .is_err()
        );
        assert!(
            store
                .create_activation_at(
                    "bad-re-2",
                    ActivationTokenOpts {
                        ttl_secs: Some(300),
                        max_uses: Some(2),
                        reactivate_worker_id: Some("w-1".into()),
                        ..Default::default()
                    },
                    t0,
                )
                .is_err()
        );
        assert!(
            store
                .create_activation_at(
                    "bad-re-3",
                    ActivationTokenOpts {
                        ttl_secs: None,
                        max_uses: Some(1),
                        reactivate_worker_id: Some("w-1".into()),
                        ..Default::default()
                    },
                    t0,
                )
                .is_err()
        );

        let react = store
            .create_activation_at(
                "react-w1",
                ActivationTokenOpts {
                    ttl_secs: Some(300),
                    max_uses: None,
                    debug_unlimited: false,
                    reactivate_worker_id: Some("w-1".into()),
                    ..Default::default()
                },
                t0,
            )
            .unwrap();
        assert_eq!(react.view.max_uses, Some(1));
        assert_eq!(react.view.reactivate_worker_id.as_deref(), Some("w-1"));
        assert!(!react.view.debug_unlimited);
        assert!(store.set_debug_unlimited(&react.view.id).is_err());

        // Freeze/unfreeze/revoke checks.
        store
            .set_status(&react.view.id, TokenStatus::Frozen)
            .unwrap();
        assert_eq!(
            store
                .verify_activation_token_at(&react.secret, t0 + 10)
                .unwrap_err(),
            ActivationError::Frozen
        );
        store
            .set_status(&react.view.id, TokenStatus::Active)
            .unwrap();
        assert!(
            store
                .verify_activation_token_at(&react.secret, t0 + 10)
                .is_ok()
        );
        store
            .set_status(&react.view.id, TokenStatus::Revoked)
            .unwrap();
        assert_eq!(
            store
                .verify_activation_token_at(&react.secret, t0 + 10)
                .unwrap_err(),
            ActivationError::Unauthorized
        );

        // Legacy worker enroll token bound to a worker is treated as Exhausted for activation.
        let legacy_enr = store
            .create_with_at(
                "legacy-enr",
                Role::Worker,
                CreateTokenOpts {
                    enroll: true,
                    ttl_secs: Some(300),
                    ..Default::default()
                },
                t0,
            )
            .unwrap();
        assert!(
            store
                .verify_activation_token_at(&legacy_enr.secret, t0 + 5)
                .is_ok()
        );
        store
            .bind_enrollment_at(&legacy_enr.view.id, "old-w", t0 + 5)
            .unwrap();
        assert_eq!(
            store
                .verify_activation_token_at(&legacy_enr.secret, t0 + 6)
                .unwrap_err(),
            ActivationError::Exhausted
        );

        // Non-worker token is rejected.
        let ctl = store.create("ctl", Role::Ctl).unwrap();
        assert_eq!(
            store
                .verify_activation_token_at(&ctl.secret, t0 + 6)
                .unwrap_err(),
            ActivationError::Unauthorized
        );

        // set_debug_unlimited works on regular worker tokens.
        let plain_worker = store.create("plain-w", Role::Worker).unwrap();
        let dbg_view = store.set_debug_unlimited(&plain_worker.view.id).unwrap();
        assert!(dbg_view.debug_unlimited);
    }
}
