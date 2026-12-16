//! Public wire shape of API tokens (`GET /api/tokens`, `POST /api/tokens` -> `token`).
//!
//! Only the *view* of a token lives here. Persistence records, secret hashes, auth identities and
//! the one-shot response that carries a plaintext secret stay in the server crate.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Failure parsing one of the token value enums from text (`FromStr`).
///
/// Carries only a human-readable message (the offending value is lower-cased and trimmed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseEnumError {
    message: String,
}

impl ParseEnumError {
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ParseEnumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseEnumError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Worker,
    Client,
    Ctl,
    /// Admin API (bearer) credential; carries an [`AdminLevel`]. Never valid on the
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
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "viewer" => Ok(Self::Viewer),
            "operator" => Ok(Self::Operator),
            "admin" => Ok(Self::Admin),
            other => Err(ParseEnumError {
                message: format!(
                    "unknown admin level `{other}` (expected viewer, operator, or admin)"
                ),
            }),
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
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "worker" => Ok(Self::Worker),
            "client" => Ok(Self::Client),
            "ctl" => Ok(Self::Ctl),
            "admin" => Ok(Self::Admin),
            other => Err(ParseEnumError {
                message: format!(
                    "unknown token role `{other}` (expected worker, client, ctl, or admin)"
                ),
            }),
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

/// Origin of a token shown in [`TokenView`].
///
/// Carries `#[serde(other)] Unknown` for forward-compatible client decoding: `TokenSource` is
/// constructed in memory by the server and only deserialized by clients inside [`TokenView`],
/// whereas [`Role`], [`AdminLevel`], and [`TokenStatus`] stay strict because the server
/// deserializes them in API inputs / persisted token records (and [`AdminLevel`] carries RBAC
/// ordering).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    Managed,
    Cli,
    #[serde(other)]
    Unknown,
}

/// Restricts what a ctl token may do. Empty lists mean "no restriction" on that axis.
///
/// Validation/normalization and worker matching need server-only types and live in the
/// server's `TokenScopeExt`; only the pure checks are here.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenScope {
    /// Worker selector terms (`w-1`, `tag:web`); a worker is in scope if it matches any term.
    #[serde(default)]
    pub workers: Vec<String>,
    /// Subset of the server's scope actions; empty = all (legacy tokens stay allow-all, which
    /// already includes `exec`). `files` covers file list/stat/read; `files.write` (upload) is a
    /// separate action, and the worker must additionally run `--allow-remote-upload`.
    #[serde(default)]
    pub actions: Vec<String>,
    /// Allowlist of harness tool names usable through `fleet/tool`; empty = any tool the action
    /// set allows.
    #[serde(default)]
    pub tools: Vec<String>,
}

impl TokenScope {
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
}

/// Public view of one token (managed or CLI-provided). Never carries the secret or its hash.
///
/// Fields added after the first release carry `#[serde(default)]` so JSON from older servers
/// still decodes; unknown fields from newer servers are ignored.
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
    /// Still valid but expiring within the server's `EXPIRING_SOON_SECS` window (72 h).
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
