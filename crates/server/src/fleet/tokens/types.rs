use super::*;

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
/// Ephemeral loopback ctl token ID for non-main AdminAgent instances (Web UI, Telegram).
pub const INTERNAL_ADMIN_AGENT_TOKEN_ID: &str = "internal:admin-agent";
/// Ephemeral loopback ctl token ID for the server Main Agent (`main_tools == true`).
pub const INTERNAL_MAIN_AGENT_TOKEN_ID: &str = "internal:main-agent";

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
pub(super) struct PersistedStore {
    pub(super) version: u32,
    pub(super) tokens: Vec<TokenRecord>,
}

#[derive(Debug, Clone)]
pub(super) struct CliTokenEntry {
    pub(super) id: &'static str,
    pub(super) name: &'static str,
    pub(super) role: Role,
    pub(super) status: TokenStatus,
    pub(super) secret_hash: String,
    pub(super) created_at: u64,
    pub(super) last_used_at: Option<u64>,
    pub(super) last_used_peer: Option<String>,
}

impl CliTokenEntry {
    pub(super) fn to_record(&self) -> TokenRecord {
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

    pub(super) fn to_view(&self) -> TokenView {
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

pub(super) struct TokenStoreInner {
    pub(super) path: Option<PathBuf>,
    pub(super) db: Option<Arc<crate::db::ServerDb>>,
    pub(super) records: HashMap<String, TokenRecord>,
    pub(super) cli_legacy: Option<CliTokenEntry>,
    pub(super) cli_worker: Option<CliTokenEntry>,
    pub(super) cli_ctl: Option<CliTokenEntry>,
    /// Every live non-Main internal agent (Web Admin Agent, Telegram pool) keeps its own
    /// token; bounded FIFO so one agent minting never invalidates another's.
    pub(super) internal_ctl_hashes: Vec<String>,
    pub(super) internal_main_ctl_hash: Option<String>,
    pub(super) last_flush: Option<Instant>,
    /// Expired tokens already reported by the sweep (in-memory only).
    pub(super) expiry_reported: std::collections::HashSet<String>,
}

pub struct TokenStore {
    pub(super) inner: Mutex<TokenStoreInner>,
}
