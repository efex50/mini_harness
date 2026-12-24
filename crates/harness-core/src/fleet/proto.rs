use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::bail;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

use crate::fleet::health::WorkerHealth;

pub const FLEET_PROTO_VERSION: u32 = 1;

pub const WORKER_AUTH_ACTIVATE: &str = "activate";
pub const WORKER_AUTH_ED25519: &str = "ed25519";
pub const WORKER_AUTH_ROTATE: &str = "rotate";
pub const WORKER_AUTH_PAIR: &str = "pair";

pub const PAIR_AUTH_TRANSCRIPT_ID: &str = "__pair__";
pub const PAIR_CODE_TTL_SECS: u64 = 600;
pub const PAIR_MAX_PENDING: usize = 5;
pub const PAIR_MAX_PENDING_PER_IP: usize = 2;
pub const PAIR_MAX_ATTEMPTS_PER_MIN: u32 = 5;
pub const PAIR_KEEPALIVE_SECS: u64 = 30;
pub const PAIR_READ_TIMEOUT_SECS: u64 = 90;

/// Authentication mode advertised by a worker in `WorkerHello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerAuthMode {
    Activate,
    Ed25519,
    Rotate,
    Pair,
}

impl WorkerAuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Activate => WORKER_AUTH_ACTIVATE,
            Self::Ed25519 => WORKER_AUTH_ED25519,
            Self::Rotate => WORKER_AUTH_ROTATE,
            Self::Pair => WORKER_AUTH_PAIR,
        }
    }
}

impl std::fmt::Display for WorkerAuthMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WorkerAuthMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            WORKER_AUTH_ACTIVATE => Ok(Self::Activate),
            WORKER_AUTH_ED25519 => Ok(Self::Ed25519),
            WORKER_AUTH_ROTATE => Ok(Self::Rotate),
            WORKER_AUTH_PAIR => Ok(Self::Pair),
            other => bail!("unknown worker auth mode `{other}`"),
        }
    }
}

/// Server -> worker challenge line sent during Ed25519 worker authentication.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthChallenge {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub challenge: String,
}

/// Worker -> server signature response line for [`AuthChallenge`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthResponse {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub signature: String,
}

/// Server -> worker line indicating the worker is pending pairing approval.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairPending {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub pair_code: String,
    pub fingerprint: String,
    pub expires_in_secs: u64,
}

/// Server -> worker keepalive line sent while waiting for pairing approval.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairWait {
    #[serde(rename = "type")]
    pub msg_type: String,
}

const PAIR_CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Generates a random 8-character Crockford base32 pairing code formatted as `XXXX-XXXX`.
pub fn generate_pair_code() -> anyhow::Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let rng = SystemRandom::new();
    let mut buf = [0u8; 5];
    rng.fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("CSPRNG random fill failed"))?;
    let val = ((buf[0] as u64) << 32)
        | ((buf[1] as u64) << 24)
        | ((buf[2] as u64) << 16)
        | ((buf[3] as u64) << 8)
        | (buf[4] as u64);
    let mut canonical = String::with_capacity(8);
    for i in 0..8 {
        let idx = ((val >> (35 - i * 5)) & 0x1f) as usize;
        canonical.push(PAIR_CODE_ALPHABET[idx] as char);
    }
    Ok(format_pair_code(&canonical))
}

/// Normalizes a user-entered pairing code to its 8-character canonical Crockford base32 form.
pub fn normalize_pair_code(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(8);
    for ch in raw.trim().chars() {
        if ch == '-' || ch.is_ascii_whitespace() {
            continue;
        }
        if !ch.is_ascii() {
            return None;
        }
        let mapped = match ch.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        if !PAIR_CODE_ALPHABET.contains(&(mapped as u8)) {
            return None;
        }
        if out.len() >= 8 {
            return None;
        }
        out.push(mapped);
    }
    if out.len() == 8 { Some(out) } else { None }
}

/// Formats an 8-character canonical pairing code as `XXXX-XXXX`.
pub fn format_pair_code(canonical: &str) -> String {
    if canonical.len() == 8 && canonical.is_ascii() {
        format!("{}-{}", &canonical[..4], &canonical[4..])
    } else {
        let mut chars = canonical.chars();
        let head: String = chars.by_ref().take(4).collect();
        let tail: String = chars.collect();
        if tail.is_empty() {
            head
        } else {
            format!("{head}-{tail}")
        }
    }
}

/// Builds the domain-separated transcript bytes signed during Ed25519 worker authentication.
pub fn build_auth_transcript(
    worker_id: &str,
    challenge: &str,
    nonce: &str,
    new_pubkey: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        32 + worker_id.len()
            + challenge.len()
            + nonce.len()
            + new_pubkey.map_or(0, |k| 8 + k.len()),
    );
    out.extend_from_slice(b"mini_harness:worker-auth:v1\0");
    out.extend_from_slice(worker_id.as_bytes());
    out.push(0);
    out.extend_from_slice(challenge.as_bytes());
    out.push(0);
    out.extend_from_slice(nonce.as_bytes());
    if let Some(npk) = new_pubkey {
        out.extend_from_slice(b"\0rotate\0");
        out.extend_from_slice(npk.as_bytes());
    }
    out
}

pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_NO_WORKERS: i64 = -32001;
pub const ERR_WORKER_BUSY: i64 = -32003;
pub const ERR_ACP_CAPACITY: i64 = -32004;
pub const ERR_WORKER_DISCONNECTED: i64 = -32005;
pub const ERR_DENIED: i64 = -32006;
pub const ERR_TIMEOUT: i64 = -32008;
/// Target file already exists and the caller did not request overwrite.
pub const ERR_TARGET_EXISTS: i64 = -32009;
/// Referenced fleet task is not running or unknown on this worker.
pub const ERR_TASK_NOT_FOUND: i64 = -32010;

#[derive(Debug, Clone)]
pub struct FleetServerConfig {
    pub worker_token: Option<String>,
    pub ctl_token: Option<String>,
    pub token_store_path: Option<std::path::PathBuf>,
    /// Persistent audit log path (`audit.jsonl`); `None` keeps audit records in memory only.
    pub audit_log_path: Option<std::path::PathBuf>,
    pub max_acp: usize,
    pub max_acp_per_task: usize,
    pub heartbeat: Duration,
    pub ping_timeout: Duration,
    pub max_missed: u32,
    pub max_frame_bytes: usize,
    pub max_parallel: usize,
    /// How often expired tokens are swept and their live connections kicked.
    pub token_sweep_interval: Duration,
    /// Require admin approval before unknown worker IDs can join the fleet.
    pub require_worker_approval: bool,
    /// Reject legacy static `--worker-token` / `--token` worker handshakes; require Ed25519 activation.
    pub disable_legacy_worker_token: bool,
    /// Trusted PROXY protocol sources for the fleet and admin listeners (empty = disabled).
    pub proxy_protocol: crate::proxy_proto::ProxyProtocolConfig,
}

impl Default for FleetServerConfig {
    fn default() -> Self {
        Self {
            worker_token: None,
            ctl_token: None,
            token_store_path: None,
            audit_log_path: None,
            max_acp: 8,
            max_acp_per_task: 4,
            heartbeat: Duration::from_secs(15),
            ping_timeout: Duration::from_secs(10),
            max_missed: 3,
            max_frame_bytes: 4 * 1024 * 1024,
            max_parallel: 128,
            token_sweep_interval: Duration::from_secs(30),
            require_worker_approval: false,
            disable_legacy_worker_token: false,
            proxy_protocol: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FleetTicket {
    pub task_id: String,
    pub ticket: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirstLine {
    #[serde(rename = "type")]
    pub msg_type: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerCaps {
    pub tools: Vec<String>,
    pub prompt: bool,
    pub max_tasks: usize,
    pub max_inflight: usize,
    /// Worker accepts `worker/control` (drain/undrain/shutdown/restart). Old workers omit it.
    #[serde(default)]
    pub control: bool,
    /// Worker supports `fleet/exec_stream` (chunked exec output via `fleet/exec_out`).
    #[serde(default)]
    pub exec_stream: bool,
    /// Worker supports interactive PTY shells (`shell/open`, `shell/input`, ...).
    #[serde(default)]
    pub shell_pty: bool,
    /// Worker supports persistent / reattachable PTY shells (`shell/detach`, `shell/attach`).
    #[serde(default)]
    pub shell_reattach: bool,
    /// Worker supports process/log introspection (`worker/logs`, `worker/processes`, `worker/kill`).
    #[serde(default)]
    pub introspect: bool,
    /// Worker accepts pushed skills via `RunTaskParams.skills`. Old workers omit it.
    #[serde(default)]
    pub skills: bool,
    /// Worker forwards permission requests of prompt tasks to the server (`fleet/permission_request`).
    #[serde(default)]
    pub remote_approval: bool,
    /// Worker supports `sessions/list`, `sessions/history`, and `RunTaskParams.resume_session`.
    #[serde(default)]
    pub sessions: bool,
    /// Worker supports `files/list`, `files/stat`, `files/read`.
    #[serde(default)]
    pub files: bool,
    /// Worker accepts `files/write` (opt-in via `--allow-remote-upload`).
    #[serde(default)]
    pub upload: bool,
    /// Worker supports G13 Ed25519 challenge-response authentication and key rotation.
    #[serde(default)]
    pub ed25519_auth: bool,
    /// Worker was started with `--managed` and accepts runtime `worker/configure` updates.
    #[serde(default)]
    pub configure: bool,
    /// Worker honors `RunTaskParams.subdir`.
    #[serde(default)]
    pub subdir: bool,
    /// Worker implements the dedicated scoped workspace tool RPCs.
    #[serde(default)]
    pub scoped_tool_call: bool,
    /// Worker honors `RunTaskParams.scope_grants` and `scope/grant`.
    #[serde(default)]
    pub scope: bool,
    /// Worker honors `RunTaskParams.origin` and may send [`TG_SEND`] requests.
    #[serde(default)]
    pub tg_relay: bool,
    /// Worker honors `RunTaskParams.knowledge_enabled` and may send [`KNOWLEDGE_CALL`] requests.
    #[serde(default)]
    pub knowledge_relay: bool,
    /// Worker answers [`PROBE_SUBDIR`] requests.
    #[serde(default)]
    pub probe_subdir: bool,
    /// Worker honors `RunTaskParams.confined`.
    #[serde(default)]
    pub confined: bool,
    /// Agent backend commands installed on the worker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backends: Vec<String>,
    /// Worker honors `pre_approved` on tool call RPCs for already-approved exec calls.
    #[serde(default)]
    pub pre_approved_exec: bool,
    /// Worker supports `fleet/steer` (`METHOD_STEER_TASK`) for running prompt tasks.
    #[serde(default)]
    pub task_steer: bool,
}

/// Name used by the orchestrator plan for [`WorkerCaps`].
pub type WorkerCapabilities = WorkerCaps;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerHello {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub proto: u32,
    pub token: Option<String>,
    pub id: String,
    pub nonce: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub hostname: String,
    pub cwd: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub permission: String,
    #[serde(default)]
    pub allow_outside_workspace: bool,
    pub caps: WorkerCaps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_pubkey: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CtlHello {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub proto: u32,
    pub token: Option<String>,
    pub client: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Welcome {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proto: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub id: String,
    pub nonce: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub hostname: String,
    pub cwd: String,
    pub tags: Vec<String>,
    pub permission: String,
    pub allow_outside_workspace: bool,
    pub caps: WorkerCaps,
    pub peer: String,
}

impl WorkerInfo {
    /// Builds server-side worker metadata from a validated `WorkerHello` and peer address.
    pub fn from_hello(hello: &WorkerHello, peer: impl Into<String>) -> Self {
        Self {
            id: hello.id.clone(),
            nonce: hello.nonce.clone(),
            version: hello.version.clone(),
            os: hello.os.clone(),
            arch: hello.arch.clone(),
            hostname: hello.hostname.clone(),
            cwd: hello.cwd.clone(),
            tags: hello.tags.clone(),
            permission: hello.permission.clone(),
            allow_outside_workspace: hello.allow_outside_workspace,
            caps: hello.caps.clone(),
            peer: peer.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerView {
    pub id: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub cwd: String,
    pub tags: Vec<String>,
    pub permission: String,
    pub allow_outside_workspace: bool,
    pub prompt: bool,
    pub peer: String,
    pub connected_secs: u64,
    pub rtt_ms: Option<u64>,
    pub status: String,
    pub active_tasks: usize,
    pub inflight: usize,
    /// Worker is not accepting new tasks (set by local signal or `worker/control drain`).
    #[serde(default)]
    pub draining: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<WorkerHealth>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

pub const METHOD_TOOL_PREFLIGHT_V1: &str = "harness/tool_preflight_v1";
pub const METHOD_TOOL_CALL_V1: &str = "harness/tool_call_v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ScopedToolCallParams {
    /// Canonical inner workspace tool name.
    pub name: String,
    #[serde(default)]
    pub arguments: serde_json::Value,
    /// Server-generated execution identifier.
    pub exec_id: String,
    /// Trusted relative subdirectory under the worker root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<crate::lease::LeaseRef>,
    /// True when the server already obtained human approval for this call.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pre_approved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCallParams {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    /// Optional server-issued per-call exec id used to correlate `fleet/permission_request`
    /// (`exec:<exec_id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_id: Option<String>,
    /// True when the server already obtained human approval for this call.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pre_approved: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdvisorPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub max_calls: usize,
}

impl AdvisorPolicy {
    pub fn effective_max_calls(&self) -> usize {
        if self.max_calls == 0 {
            3
        } else {
            self.max_calls.clamp(1, 5)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTaskParams {
    pub task_id: String,
    pub ticket: String,
    pub prompt: String,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub show_thoughts: bool,
    #[serde(default)]
    pub advisor: Option<AdvisorPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_session: Option<String>,
    /// Project directory relative to the worker `--cwd`; requires `WorkerCaps.subdir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
    /// Initial scope grants for this task; requires `WorkerCaps.scope`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_grants: Vec<crate::tools::ScopeGrantSpec>,
    /// Requested permission mode; the worker's local ceiling still applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<crate::permission::PermissionMode>,
    /// Skills pushed by the server for this task; requires `WorkerCaps.skills`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<PushedSkill>,
    /// Human-authored project network policy; defaults to `Off`.
    #[serde(default)]
    pub net_policy: crate::net_policy::NetPolicy,
    /// Human-authored project rootless Podman policy; defaults to `Off`.
    #[serde(default)]
    pub podman_policy: crate::net_policy::PodmanPolicy,
    /// Human-authored project policy for host `git`/`gh`; defaults to `Off`.
    #[serde(default)]
    pub git_policy: crate::net_policy::GitPolicy,
    /// Human-authored Podman resource/registry limits; clamped by worker/core.
    #[serde(default)]
    pub podman_limits: crate::net_policy::PodmanLimits,
    /// Opaque reply handle for [`TG_SEND`]; requires `WorkerCaps.tg_relay`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<OriginRef>,
    /// True when the worker should expose the `knowledge` MCP tool backed by [`KNOWLEDGE_CALL`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub knowledge_enabled: bool,
    /// True when the worker should offer the `bug_report` tool backed by [`BUG_REPORT_CALL`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bug_report_enabled: bool,
    /// Human-authored project escape flag; only effective when the worker also opted in with `--allow-outside-workspace`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_outside_workspace: bool,
    /// The task's filesystem access is limited to its `subdir`; requires `WorkerCaps.confined`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confined: bool,
}

/// Maximum characters accepted in one [`TgSendParams::text`].
pub const TG_RELAY_MAX_CHARS: usize = 3500;

/// Worker -> server request method carrying [`TgSendParams`].
pub const TG_SEND: &str = "fleet/tg_send";
/// Worker -> server request method carrying [`KnowledgeCallParams`].
pub const KNOWLEDGE_CALL: &str = "fleet/knowledge_call";
/// Worker -> server request method carrying [`BugReportCallParams`].
pub const BUG_REPORT_CALL: &str = "fleet/bug_report";
/// Server -> worker request method carrying [`ProbeSubdirParams`].
pub const PROBE_SUBDIR: &str = "worker/probe_subdir";

const ORIGIN_REF_LEN: usize = 43;

/// Opaque capability handle (32 random bytes, unpadded base64url).
///
/// The raw value is a bearer secret: `Debug` redacts it and there is no `Display`.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OriginRef(String);

impl OriginRef {
    /// Generates a fresh handle from the system CSPRNG.
    pub fn generate() -> anyhow::Result<Self> {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut buf = [0u8; 32];
        SystemRandom::new()
            .fill(&mut buf)
            .map_err(|_| anyhow::anyhow!("CSPRNG random fill failed"))?;
        let encoded: String = b64_encode(&buf)
            .chars()
            .filter(|&c| c != '=')
            .map(|c| match c {
                '+' => '-',
                '/' => '_',
                c => c,
            })
            .collect();
        Self::new_validated(encoded).map_err(anyhow::Error::msg)
    }

    /// Wraps `s` if it is exactly 43 base64url characters. The error never echoes `s`.
    pub fn new_validated(s: String) -> Result<Self, String> {
        let valid = s.len() == ORIGIN_REF_LEN
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if valid {
            Ok(Self(s))
        } else {
            Err("invalid origin ref".to_string())
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for OriginRef {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new_validated(s)
    }
}

impl From<OriginRef> for String {
    fn from(origin: OriginRef) -> Self {
        origin.0
    }
}

impl std::fmt::Debug for OriginRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OriginRef(…)")
    }
}

/// Worker -> server [`TG_SEND`] request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TgSendParams {
    pub req_id: u64,
    pub origin: OriginRef,
    pub text: String,
}

/// Server -> worker reply to [`TG_SEND`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TgSendResult {
    pub req_id: u64,
    pub outcome: TgSendOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TgSendOutcome {
    Sent,
    Denied { reason: TgSendError },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TgSendError {
    Expired,
    Forbidden,
    RateLimited { retry_after_secs: u32 },
    TooLarge,
    Unavailable,
}

/// Worker -> server [`KNOWLEDGE_CALL`] request.
///
/// The server derives `project_id` strictly from its active task entry for
/// `(authenticated worker_id, conn_id, task_id, ticket)` — never from the model or worker args.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeCallParams {
    pub req_id: u64,
    pub task_id: String,
    pub ticket: String,
    pub args: serde_json::Value,
}

impl std::fmt::Debug for KnowledgeCallParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KnowledgeCallParams")
            .field("req_id", &self.req_id)
            .field("task_id", &self.task_id)
            .field("ticket", &"…")
            .field("args", &self.args)
            .finish()
    }
}

/// Server -> worker reply to [`KNOWLEDGE_CALL`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeCallResult {
    pub req_id: u64,
    pub outcome: KnowledgeCallOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum KnowledgeCallOutcome {
    Ok { text: String },
    Err { message: String },
}

/// Worker -> server [`BUG_REPORT_CALL`] request: a raw report. Classification, severity and
/// deduplication happen on the server, so this shape stays stable when they change.
///
/// The server derives the project strictly from its active task entry, as for
/// [`KnowledgeCallParams`]. `role` is the worker's word and informational only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BugReportCallParams {
    pub req_id: u64,
    pub task_id: String,
    pub ticket: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

impl std::fmt::Debug for BugReportCallParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BugReportCallParams")
            .field("req_id", &self.req_id)
            .field("task_id", &self.task_id)
            .field("ticket", &"…")
            .field("title", &self.title)
            .field("detail", &self.detail)
            .field("role", &self.role)
            .finish()
    }
}

/// Server -> worker reply to [`BUG_REPORT_CALL`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BugReportCallResult {
    pub req_id: u64,
    pub outcome: BugReportCallOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BugReportCallOutcome {
    Ok { id: String },
    Err { message: String },
}

/// Server -> worker [`PROBE_SUBDIR`] request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeSubdirParams {
    pub req_id: u64,
    pub subdir: String,
    /// When true, create the directory (strictly under the worker root) if it does not yet exist.
    #[serde(default)]
    pub create: bool,
}

/// Worker -> server reply to [`PROBE_SUBDIR`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeSubdirResult {
    pub req_id: u64,
    pub outcome: ProbeOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProbeOutcome {
    Ok { is_dir: bool },
    NotFound,
    OutsideRoot,
    Error { msg: String },
}

/// A skill pushed from the server to a worker. Plain data only; no skill logic lives here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushedSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    pub sha256: String,
    pub body: String,
}

/// Server -> worker `scope/grant`: add a grant to a running task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopeGrantRpcParams {
    pub task_id: String,
    pub grant: crate::tools::ScopeGrantSpec,
}

/// Server -> worker `fleet/exec_stream` request: run `command` in the shell sandbox and stream
/// its output as `fleet/exec_out` notifications. The reply carries the exit status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecStreamParams {
    pub exec_id: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Total output bytes the worker forwards before it stops sending (rest is counted only).
    #[serde(default)]
    pub max_bytes: Option<u64>,
    /// Milliseconds of network permission left for this command; absent means no network.
    /// Peers that do not know the field ignore it and stay offline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_until_ms: Option<u64>,
}

/// Server -> worker `fleet/exec_cancel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecCancelParams {
    pub exec_id: String,
}

/// Maximum bytes per `fleet/exec_out` (and `shell/output`) chunk (before base64).
pub const EXEC_CHUNK_BYTES: usize = 16 * 1024;
/// Default / hard cap of streamed exec output per command.
pub const EXEC_DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const EXEC_HARD_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Unacked byte window per remote shell before the worker pauses PTY reads (256 KiB).
pub const SHELL_CREDIT_WINDOW: u64 = 256 * 1024;
/// Maximum PTY output bytes retained in the worker's replay ring buffer (64 KiB).
pub const SHELL_REPLAY_MAX_BYTES: usize = 64 * 1024;
/// Maximum decoded payload bytes accepted per `shell/input` notification (64 KiB).
pub const SHELL_INPUT_MAX_BYTES: usize = 64 * 1024;

/// Server -> worker `shell/open`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellOpenParams {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// Server -> worker `shell/attach`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellAttachParams {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// Server -> worker `shell/detach`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellDetachParams {
    pub shell_id: String,
}

/// Server -> worker `shell/close`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellCloseParams {
    pub shell_id: String,
}

/// Server -> worker `shell/input`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellInputParams {
    pub shell_id: String,
    pub b64: String,
}

/// Server -> worker `shell/resize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellResizeParams {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// Server -> worker `shell/ack`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellAckParams {
    pub shell_id: String,
    pub bytes: u64,
}

/// One log line stored in a worker's in-memory ring buffer (`worker/logs`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogLine {
    pub ts_ms: u64,
    pub level: String,
    pub msg: String,
}

/// One active task/exec/shell entry returned by `worker/processes`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerProcess {
    pub kind: String,
    pub id: String,
    pub started_ms: u64,
    #[serde(default)]
    pub pid: Option<i64>,
    pub summary: String,
}

/// Server -> worker `worker/logs`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkerLogsParams {
    #[serde(default)]
    pub since_ts_ms: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Server -> worker `worker/kill`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerKillParams {
    pub kind: String,
    pub id: String,
}

pub const APPROVAL_DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const APPROVAL_MIN_TIMEOUT_SECS: u64 = 5;
pub const APPROVAL_MAX_TIMEOUT_SECS: u64 = 600;
pub const APPROVAL_MAX_PENDING: usize = 64;
pub const APPROVAL_MAX_PENDING_PER_TASK: usize = 4;
pub const APPROVAL_TITLE_MAX_CHARS: usize = 256;
pub const APPROVAL_SUMMARY_MAX_CHARS: usize = 4000;

pub const SESSIONS_LIST_MAX: usize = 200;
pub const SESSION_HISTORY_MAX_BYTES: usize = 256 * 1024;
pub const SESSION_HISTORY_ENTRY_MAX_CHARS: usize = 4000;
pub const SESSION_HISTORY_FILE_MAX_BYTES: u64 = 32 * 1024 * 1024;

pub const FILE_CHUNK_BYTES: usize = 128 * 1024;
pub const FILE_DOWNLOAD_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const FILE_UPLOAD_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const FILE_LIST_MAX_ENTRIES: usize = 2000;
pub const FILE_UPLOADS_MAX_CONCURRENT: usize = 4;
pub const FILE_UPLOAD_IDLE_SECS: u64 = 120;

/// Server -> worker `files/list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileListParams {
    #[serde(default)]
    pub path: String,
}

/// Server -> worker `files/stat`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileStatParams {
    pub path: String,
}

/// Server -> worker `files/read`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileReadParams {
    pub path: String,
    pub offset: u64,
    pub len: usize,
}

/// Server -> worker `files/write`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileWriteParams {
    pub upload_id: String,
    pub path: String,
    pub offset: u64,
    pub b64: String,
    #[serde(default)]
    pub final_chunk: bool,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub total_size: Option<u64>,
    #[serde(default)]
    pub overwrite: bool,
    /// Create missing parent directories inside the workspace.
    #[serde(default)]
    pub mkdir: bool,
    /// Explicit Unix permission bits to apply to the uploaded file. When omitted the
    /// worker preserves an existing target's mode (or uses 0600 for a new file).
    #[serde(default)]
    pub mode: Option<u32>,
    /// Project directory relative to the worker `--cwd`. When set, `path` is relative to it
    /// and the write cannot leave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
}

/// Validates a file upload ID (`[A-Za-z0-9_-]{1,64}`).
pub fn validate_upload_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty() || id.len() > 64 {
        bail!("upload_id must be 1..=64 characters");
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!("upload_id may only contain [A-Za-z0-9_-]");
    }
    Ok(())
}

/// Encodes a `ring::digest::Digest` as lowercase hexadecimal.
pub fn digest_hex(digest: &ring::digest::Digest) -> String {
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for b in digest.as_ref() {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Worker -> server `fleet/permission_request`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionRequestParams {
    pub task_id: String,
    pub title: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard (padded) base64 encoding.
pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(B64_ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(B64_ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64_ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Standard base64 decoding (padding optional, no whitespace). `None` on invalid input.
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    }
    let bytes = s.trim_end_matches('=').as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n: u32 = 0;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// Remote lifecycle action for `worker/control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlAction {
    Drain,
    Undrain,
    Shutdown,
    Restart,
}

impl ControlAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drain => "drain",
            Self::Undrain => "undrain",
            Self::Shutdown => "shutdown",
            Self::Restart => "restart",
        }
    }

    /// Actions that terminate the worker process (admin-only in the web API).
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Shutdown | Self::Restart)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlParams {
    pub action: ControlAction,
}

/// Server -> worker `worker/configure`: runtime update of a managed worker's settings.
///
/// Omitted fields are left unchanged. The worker persists the accepted settings to its
/// managed config JSON file and clamps `permission` to its local `--max-permission` ceiling.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkerConfigureParams {
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub allow_remote_shell: Option<bool>,
    #[serde(default)]
    pub allow_remote_upload: Option<bool>,
    #[serde(default)]
    pub allow_remote_control: Option<bool>,
    #[serde(default)]
    pub max_tasks: Option<usize>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

/// Worker -> server result of `worker/configure` (also returned by the admin API).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerConfigureResult {
    pub permission: String,
    pub max_permission: String,
    pub allow_remote_shell: bool,
    pub allow_remote_upload: bool,
    pub allow_remote_control: bool,
    pub max_tasks: usize,
    pub tags: Vec<String>,
}

/// Process exit code a worker uses for `restart`; a supervisor (e.g. systemd
/// `Restart=on-failure` or `Restart=always`) is expected to start it again.
pub const WORKER_RESTART_EXIT_CODE: i32 = 75;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelTaskParams {
    pub task_id: String,
}

/// Server -> worker JSON-RPC method for steering, queueing, or interrupting a running task.
pub const METHOD_STEER_TASK: &str = "fleet/steer";

/// Delivery mode for a [`METHOD_STEER_TASK`] request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetSteerMode {
    Steer,
    Queue,
    Interrupt,
}

/// Worker -> server notification carrying an [`AgentsSnapshot`].
pub const METHOD_AGENTS: &str = "fleet/agents";
/// Most nodes in one [`AgentsSnapshot`].
pub const MAX_AGENT_NODES: usize = 64;

/// One live agent of a task. Never carries prompts, tool arguments or output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNode {
    /// `manager` or `sub-<n>`, unique inside the task.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub role: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_tool: Option<String>,
    /// Fixed phase word: `starting`, `thinking`, `tool`, `waiting`, `done` or `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default)]
    pub finished: bool,
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Time since the last activity when sent; relative, so clocks need not match.
    #[serde(default)]
    pub idle_ms: u64,
}

/// All agents of one task; replaces the previous snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsSnapshot {
    pub task_id: String,
    pub nodes: Vec<AgentNode>,
}

/// Parameters for a [`METHOD_STEER_TASK`] request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SteerTaskParams {
    pub task_id: String,
    pub mode: FleetSteerMode,
    pub from: String,
    pub text: String,
}

/// Response payload for a [`METHOD_STEER_TASK`] request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerTaskResult {
    pub message_id: u64,
    pub queue_len: usize,
    pub effective_mode: FleetSteerMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    All,
    Tag(String),
    Id(String),
    Any(Vec<Selector>),
}

impl Selector {
    /// Parses a worker selector expression (`all`, `tag:<name>`, `<id>`, or comma-separated unions).
    pub fn parse(raw: &str) -> anyhow::Result<Selector> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("worker selector cannot be empty");
        }

        let mut terms = Vec::new();
        for seg in trimmed.split(',') {
            let s = seg.trim();
            if s.is_empty() {
                bail!("worker selector `{raw}` contains an empty segment");
            }
            if s == "all" {
                terms.push(Selector::All);
            } else if let Some(tag) = s.strip_prefix("tag:") {
                let tag = tag.trim();
                if tag.is_empty() {
                    bail!("tag selector in `{raw}` cannot have an empty tag name");
                }
                terms.push(Selector::Tag(tag.to_string()));
            } else {
                terms.push(Selector::Id(s.to_string()));
            }
        }

        if terms.len() == 1 {
            Ok(terms.into_iter().next().expect("checked len == 1"))
        } else {
            Ok(Selector::Any(terms))
        }
    }

    /// Returns true if the given worker matches this selector.
    pub fn matches(&self, info: &WorkerInfo) -> bool {
        match self {
            Selector::All => true,
            Selector::Tag(tag) => info.tags.iter().any(|t| t == tag),
            Selector::Id(id) => info.id == *id,
            Selector::Any(items) => items.iter().any(|s| s.matches(info)),
        }
    }
}

/// Validates a fleet worker ID (`[A-Za-z0-9._-]{1,64}`, not `"all"`, not starting with `"tag:"`).
pub fn validate_worker_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty() || id.len() > 64 {
        bail!("worker id must be 1..=64 characters");
    }
    if id == "all" {
        bail!("worker id cannot be `all`");
    }
    if id.starts_with("tag:") {
        bail!("worker id cannot start with `tag:`");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("worker id `{id}` may only contain [A-Za-z0-9._-]");
    }
    Ok(())
}

/// Validates an ACP session ID (1..=128 bytes, `[A-Za-z0-9._:-]`, not starting with `.`, no `..`).
pub fn validate_session_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty() || id.len() > 128 {
        bail!("session id must be 1..=128 bytes");
    }
    if id.starts_with('.') {
        bail!("session id cannot start with `.`");
    }
    if id.contains("..") {
        bail!("session id cannot contain `..`");
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        bail!("session id `{id}` may only contain [A-Za-z0-9._:-]");
    }
    Ok(())
}

/// Parses `"exit: code N"` from the shell tool output header.
pub fn parse_shell_exit_code(output: &str) -> Option<i32> {
    let first_line = output.lines().next()?;
    let rest = first_line.strip_prefix("exit: code ")?;
    let token = rest.split(|c: char| c.is_whitespace() || c == '|').next()?;
    token.parse::<i32>().ok()
}

/// Reads a single newline-delimited UTF-8 line without allocating past `max_bytes`.
///
/// Returns `Ok(None)` on clean EOF with no buffered bytes. Trailing `\n` and `\r\n`
/// are stripped. Fails immediately if the line payload exceeds `max_bytes`.
pub async fn read_line_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> anyhow::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            let s = String::from_utf8(buf)?;
            return Ok(Some(s));
        }

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let remaining_cap = max_bytes.saturating_sub(buf.len());
            if pos > remaining_cap {
                bail!("line exceeds maximum frame size of {max_bytes} bytes");
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            let s = String::from_utf8(buf)?;
            return Ok(Some(s));
        }

        let remaining_cap = max_bytes.saturating_sub(buf.len());
        if available.len() > remaining_cap {
            bail!("line exceeds maximum frame size of {max_bytes} bytes");
        }
        let len = available.len();
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

static ENTROPY_COUNTER: AtomicU64 = AtomicU64::new(1);

fn fnv1a_64(seed: u64, bytes: &[u8]) -> u64 {
    let mut hash = seed;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn pseudo_random_u64(extra: u64) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id() as u64;
    let seq = ENTROPY_COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut hash = 0xcbf29ce484222325u64;
    hash = fnv1a_64(hash, &nanos.to_le_bytes());
    hash = fnv1a_64(hash, &pid.to_le_bytes());
    hash = fnv1a_64(hash, &seq.to_le_bytes());
    hash = fnv1a_64(hash, &extra.to_le_bytes());
    hash
}

/// Generates `num_bytes` random bytes encoded as lowercase hex (`num_bytes * 2` chars).
pub fn random_hex(num_bytes: usize) -> String {
    if num_bytes == 0 {
        return String::new();
    }
    let mut buf = vec![0u8; num_bytes];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !ok {
        let mut idx = 0usize;
        while idx < buf.len() {
            let chunk = pseudo_random_u64(idx as u64).to_le_bytes();
            let take = (buf.len() - idx).min(8);
            buf[idx..idx + take].copy_from_slice(&chunk[..take]);
            idx += take;
        }
    }
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Generates `num_bytes` cryptographically secure random bytes encoded as lowercase hex.
///
/// Uses `ring::rand::SystemRandom` and returns an error if CSPRNG fill fails.
pub fn random_hex_secure(num_bytes: usize) -> anyhow::Result<String> {
    if num_bytes == 0 {
        return Ok(String::new());
    }
    use ring::rand::{SecureRandom, SystemRandom};
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; num_bytes];
    rng.fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("CSPRNG random fill failed"))?;
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

/// Computes a full-jitter backoff delay in `[0, min(60s, 1s * 2^attempt)]`.
pub fn backoff_delay(attempt: u32) -> Duration {
    let exp = attempt.min(6);
    let cap_ms = 1000u64.saturating_mul(1u64 << exp).min(60_000);
    let r = pseudo_random_u64(attempt as u64);
    let jitter_ms = r % (cap_ms + 1);
    Duration::from_millis(jitter_ms)
}

/// Constant-time byte slice equality check.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Largest decoded payload of one `tunnel/data` message.
pub const TUNNEL_CHUNK_BYTES: usize = 16 * 1024;
/// Unacknowledged bytes allowed per tunnel and direction.
pub const TUNNEL_CREDIT_WINDOW: u64 = 256 * 1024;
pub const TUNNEL_MAX_PER_WORKER: usize = 64;
pub const TUNNEL_IDLE_SECS: u64 = 15 * 60;
pub const TUNNEL_MAX_LIFETIME_SECS: u64 = 8 * 60 * 60;
/// How long the worker waits for the local user to answer a consent request.
pub const CONSENT_TIMEOUT_SECS: u64 = 30;
/// Must exceed [`CONSENT_TIMEOUT_SECS`] plus the worker's connect timeout.
pub const TUNNEL_OPEN_TIMEOUT_SECS: u64 = 45;

/// Ports treated as screen access: the worker asks the user before connecting.
pub const DESKTOP_PORTS: [u16; 2] = [5900, 3389];

pub fn is_desktop_port(port: u16) -> bool {
    DESKTOP_PORTS.contains(&port)
}

pub const TUNNEL_OPEN: &str = "tunnel/open";
pub const TUNNEL_DATA: &str = "tunnel/data";
pub const TUNNEL_CREDIT: &str = "tunnel/credit";
pub const TUNNEL_CLOSE: &str = "tunnel/close";

/// `tunnel/open` request (server -> worker).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelOpenParams {
    pub tunnel_id: String,
    pub port: u16,
    /// Who is asking; shown in the consent prompt and written to the access log.
    #[serde(default)]
    pub requester: String,
    /// The server intends to record the session (the worker may refuse).
    #[serde(default)]
    pub record: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelDataParams {
    pub tunnel_id: String,
    pub b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelCreditParams {
    pub tunnel_id: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelCloseParams {
    pub tunnel_id: String,
    #[serde(default)]
    pub reason: String,
}

/// Decodes a `tunnel/data` payload; `None` if invalid, empty or above [`TUNNEL_CHUNK_BYTES`].
pub fn decode_tunnel_chunk(b64: &str) -> Option<Vec<u8>> {
    if b64.len() > TUNNEL_CHUNK_BYTES.div_ceil(3) * 4 {
        return None;
    }
    b64_decode(b64).filter(|d| !d.is_empty() && d.len() <= TUNNEL_CHUNK_BYTES)
}

/// Ports a worker may forward, e.g. `5900,3389,8080-8090`. Empty means forwarding is off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortAllowlist(Vec<(u16, u16)>);

impl PortAllowlist {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let port = |s: &str| {
            s.trim()
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| anyhow::anyhow!("invalid port `{}` (expected 1-65535)", s.trim()))
        };
        let mut ranges = Vec::new();
        for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (lo, hi) = match item.split_once('-') {
                Some((a, b)) => (port(a)?, port(b)?),
                None => (port(item)?, port(item)?),
            };
            if lo > hi {
                anyhow::bail!("invalid port range `{item}`");
            }
            ranges.push((lo, hi));
        }
        Ok(Self(ranges))
    }

    pub fn contains(&self, port: u16) -> bool {
        self.0.iter().any(|&(lo, hi)| (lo..=hi).contains(&port))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::BufReader;

    fn sample_worker(id: &str, tags: Vec<&str>) -> WorkerInfo {
        WorkerInfo {
            id: id.to_string(),
            nonce: "n1".to_string(),
            version: "0.1.0".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            hostname: "host-a".to_string(),
            cwd: "/work".to_string(),
            tags: tags.into_iter().map(ToString::to_string).collect(),
            permission: "auto-read".to_string(),
            allow_outside_workspace: false,
            caps: WorkerCaps::default(),
            peer: "127.0.0.1:9000".to_string(),
        }
    }

    #[test]
    fn selector_parse_and_match() {
        let w1 = sample_worker("gpu-1", vec!["gpu", "linux"]);
        let w2 = sample_worker("cpu-2", vec!["cpu", "linux"]);

        let sel_all = Selector::parse("all").unwrap();
        assert!(sel_all.matches(&w1));
        assert!(sel_all.matches(&w2));

        let sel_tag = Selector::parse("tag:gpu").unwrap();
        assert!(sel_tag.matches(&w1));
        assert!(!sel_tag.matches(&w2));

        let sel_id = Selector::parse("cpu-2").unwrap();
        assert!(!sel_id.matches(&w1));
        assert!(sel_id.matches(&w2));

        let sel_union = Selector::parse("cpu-2, tag:gpu").unwrap();
        assert!(sel_union.matches(&w1));
        assert!(sel_union.matches(&w2));

        let sel_other = Selector::parse("node-3,tag:arm").unwrap();
        assert!(!sel_other.matches(&w1));
        assert!(!sel_other.matches(&w2));

        assert!(Selector::parse("").is_err());
        assert!(Selector::parse("   ").is_err());
        assert!(Selector::parse("a,,b").is_err());
        assert!(Selector::parse("a,").is_err());
        assert!(Selector::parse(",a").is_err());
        assert!(Selector::parse("tag:").is_err());
        assert!(Selector::parse("tag:  ").is_err());
        assert!(Selector::parse("a,tag:").is_err());
    }

    #[test]
    fn validate_worker_id_rules() {
        assert!(validate_worker_id("worker-1.prod_01").is_ok());
        assert!(validate_worker_id("a").is_ok());
        assert!(validate_worker_id(&"x".repeat(64)).is_ok());

        assert!(validate_worker_id("").is_err());
        assert!(validate_worker_id(&"x".repeat(65)).is_err());
        assert!(validate_worker_id("all").is_err());
        assert!(validate_worker_id("tag:gpu").is_err());
        assert!(validate_worker_id("bad id").is_err());
        assert!(validate_worker_id("bad/id").is_err());
    }

    #[test]
    fn backoff_delay_within_bounds() {
        for attempt in [0u32, 1, 2, 5, 6, 10, 50, 100] {
            let cap = if attempt >= 6 {
                Duration::from_secs(60)
            } else {
                Duration::from_secs(1u64 << attempt).min(Duration::from_secs(60))
            };
            for _ in 0..20 {
                let d = backoff_delay(attempt);
                assert!(d <= cap, "attempt {attempt}: {d:?} exceeded cap {cap:?}");
            }
        }
    }

    #[tokio::test]
    async fn read_line_capped_normal_eof_and_oversized() {
        let data = b"hello\r\nworld\n";
        let mut reader = BufReader::new(&data[..]);
        assert_eq!(
            read_line_capped(&mut reader, 64).await.unwrap(),
            Some("hello".to_string())
        );
        assert_eq!(
            read_line_capped(&mut reader, 64).await.unwrap(),
            Some("world".to_string())
        );
        assert_eq!(read_line_capped(&mut reader, 64).await.unwrap(), None);

        // Partial line at EOF
        let partial = b"tail";
        let mut reader_partial = BufReader::new(&partial[..]);
        assert_eq!(
            read_line_capped(&mut reader_partial, 4).await.unwrap(),
            Some("tail".to_string())
        );
        assert_eq!(
            read_line_capped(&mut reader_partial, 4).await.unwrap(),
            None
        );

        // Oversized line with newline
        let big = b"0123456789abcdef\n";
        let mut reader_big = BufReader::new(&big[..]);
        assert!(read_line_capped(&mut reader_big, 15).await.is_err());

        // Oversized line without newline
        let big_no_nl = b"0123456789abcdef";
        let mut reader_no_nl = BufReader::new(&big_no_nl[..]);
        assert!(read_line_capped(&mut reader_no_nl, 15).await.is_err());
    }

    #[test]
    fn first_line_routes_legacy_hello_without_proto() {
        let legacy = r#"{"type":"hello","token":"sec","backend":"agy","cwd":"/repo"}"#;
        let first: FirstLine = serde_json::from_str(legacy).unwrap();
        assert_eq!(first.msg_type, "hello");

        let worker_hello = r#"{"type":"worker_hello","proto":1,"id":"w1"}"#;
        let first_w: FirstLine = serde_json::from_str(worker_hello).unwrap();
        assert_eq!(first_w.msg_type, "worker_hello");

        let ctl_hello = r#"{"type":"ctl_hello","proto":1,"client":"cli"}"#;
        let first_c: FirstLine = serde_json::from_str(ctl_hello).unwrap();
        assert_eq!(first_c.msg_type, "ctl_hello");
    }

    #[test]
    fn parse_shell_exit_code_cases() {
        assert_eq!(
            parse_shell_exit_code("exit: code 0 | duration: 12 ms | sandbox=none\n"),
            Some(0)
        );
        assert_eq!(
            parse_shell_exit_code("exit: code 127 | duration: 5 ms | sandbox=none"),
            Some(127)
        );
        assert_eq!(parse_shell_exit_code("exit: code -1"), Some(-1));
        assert_eq!(
            parse_shell_exit_code("exit: signal 9 | duration: 3 ms | sandbox=none"),
            None
        );
        assert_eq!(
            parse_shell_exit_code("exit: unknown | duration: 3 ms"),
            None
        );
        assert_eq!(parse_shell_exit_code("random output\nexit: code 0"), None);
    }

    #[test]
    fn random_hex_lengths_and_chars() {
        assert_eq!(random_hex(0), "");
        let h16 = random_hex(16);
        assert_eq!(h16.len(), 32);
        assert!(h16.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        let h16_b = random_hex(16);
        assert_ne!(h16, h16_b);
    }

    #[test]
    fn random_hex_secure_lengths_and_chars() {
        assert_eq!(random_hex_secure(0).unwrap(), "");
        let h32 = random_hex_secure(32).unwrap();
        assert_eq!(h32.len(), 64);
        assert!(h32.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        let h32_b = random_hex_secure(32).unwrap();
        assert_ne!(h32, h32_b);
    }

    #[test]
    fn advisor_policy_effective_max_calls_and_serde() {
        assert_eq!(AdvisorPolicy::default().effective_max_calls(), 3);
        assert_eq!(
            AdvisorPolicy {
                max_calls: 1,
                ..Default::default()
            }
            .effective_max_calls(),
            1
        );
        assert_eq!(
            AdvisorPolicy {
                max_calls: 99,
                ..Default::default()
            }
            .effective_max_calls(),
            5
        );

        let parsed: RunTaskParams = serde_json::from_value(json!({
            "task_id": "t-1",
            "ticket": "k-1",
            "prompt": "hello",
            "advisor": {
                "enabled": true,
                "backend": "claude",
                "model": "opus",
                "reasoning": "high",
                "max_calls": 2
            }
        }))
        .unwrap();
        let adv = parsed.advisor.unwrap();
        assert!(adv.enabled);
        assert_eq!(adv.backend.as_deref(), Some("claude"));
        assert_eq!(adv.model.as_deref(), Some("opus"));
        assert_eq!(adv.reasoning.as_deref(), Some("high"));
        assert_eq!(adv.effective_max_calls(), 2);
    }

    #[test]
    fn base64_roundtrip_and_rejects_garbage() {
        for len in 0..70usize {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let enc = b64_encode(&data);
            assert_eq!(
                b64_decode(&enc).as_deref(),
                Some(data.as_slice()),
                "len {len}"
            );
        }
        assert_eq!(b64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert!(b64_decode("Zm9v!").is_none());
        assert!(b64_decode("Z").is_none());
    }

    #[test]
    fn old_worker_caps_default_exec_stream_false() {
        let caps: WorkerCaps = serde_json::from_value(serde_json::json!({
            "tools": [], "prompt": true, "max_tasks": 1, "max_inflight": 1
        }))
        .unwrap();
        assert!(
            !caps.exec_stream
                && !caps.control
                && !caps.shell_pty
                && !caps.shell_reattach
                && !caps.introspect
                && !caps.remote_approval
                && !caps.files
                && !caps.upload
                && !caps.scoped_tool_call
        );
    }

    #[test]
    fn scoped_tool_call_params_are_strict() {
        let raw = serde_json::json!({
            "name": "read", "arguments": {"path": "file.txt"}, "exec_id": "exec1",
            "project_root": "project",
            "lease": {"lease_id": "l1", "principal": "user:alice", "task_id": "t1"}
        });
        let parsed: ScopedToolCallParams = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), raw);

        let minimal = serde_json::json!({"name": "read", "exec_id": "exec1"});
        let parsed: ScopedToolCallParams = serde_json::from_value(minimal).unwrap();
        assert!(parsed.arguments.is_null());
        assert!(parsed.project_root.is_none());
        assert!(parsed.lease.is_none());

        let mut with_extra = raw.clone();
        with_extra["project_id"] = serde_json::json!("untrusted");
        assert!(serde_json::from_value::<ScopedToolCallParams>(with_extra).is_err());
        let mut missing_id = raw;
        missing_id.as_object_mut().unwrap().remove("exec_id");
        assert!(serde_json::from_value::<ScopedToolCallParams>(missing_id).is_err());
    }

    #[test]
    fn worker_caps_without_remote_approval_defaults_false() {
        let caps: WorkerCaps = serde_json::from_value(serde_json::json!({
            "tools": ["ls"],
            "prompt": true,
            "max_tasks": 2,
            "max_inflight": 4,
            "control": true,
            "exec_stream": true,
            "shell_pty": true,
            "introspect": true
        }))
        .unwrap();
        assert!(!caps.remote_approval);
        assert!(!caps.shell_reattach);
        assert!(!caps.sessions);
        assert!(!caps.files);
        assert!(!caps.upload);
    }

    #[test]
    fn validate_upload_id_rules() {
        assert!(validate_upload_id("up_1-abcXYZ").is_ok());
        assert!(validate_upload_id("a").is_ok());
        assert!(validate_upload_id(&"x".repeat(64)).is_ok());

        assert!(validate_upload_id("").is_err());
        assert!(validate_upload_id(&"x".repeat(65)).is_err());
        assert!(validate_upload_id("a.b").is_err());
        assert!(validate_upload_id("a/b").is_err());
        assert!(validate_upload_id("a b").is_err());
    }

    #[test]
    fn validate_session_id_rules() {
        assert!(validate_session_id("abc-123_XYZ:0.1").is_ok());
        assert!(validate_session_id("a").is_ok());
        assert!(validate_session_id(&"x".repeat(128)).is_ok());

        assert!(validate_session_id("").is_err());
        assert!(validate_session_id(&"x".repeat(129)).is_err());
        assert!(validate_session_id(".hidden").is_err());
        assert!(validate_session_id("..").is_err());
        assert!(validate_session_id("a..b").is_err());
        assert!(validate_session_id("a/b").is_err());
        assert!(validate_session_id("a\\b").is_err());
        assert!(validate_session_id("a b").is_err());
    }

    #[test]
    fn worker_auth_proto_types_and_transcript() {
        assert_eq!(FLEET_PROTO_VERSION, 1);
        assert_eq!(WorkerAuthMode::Activate.as_str(), WORKER_AUTH_ACTIVATE);
        assert_eq!(WorkerAuthMode::Ed25519.as_str(), WORKER_AUTH_ED25519);
        assert_eq!(WorkerAuthMode::Rotate.as_str(), WORKER_AUTH_ROTATE);
        assert_eq!(WorkerAuthMode::Pair.as_str(), WORKER_AUTH_PAIR);
        assert_eq!(
            "ed25519".parse::<WorkerAuthMode>().unwrap(),
            WorkerAuthMode::Ed25519
        );
        assert_eq!(
            "pair".parse::<WorkerAuthMode>().unwrap(),
            WorkerAuthMode::Pair
        );
        assert!("bad".parse::<WorkerAuthMode>().is_err());

        let pending = PairPending {
            msg_type: "pair_pending".to_string(),
            pair_code: "ABCD-EFGH".to_string(),
            fingerprint: "1234-5678-9ABC-DEF0".to_string(),
            expires_in_secs: PAIR_CODE_TTL_SECS,
        };
        let pending_roundtrip: PairPending =
            serde_json::from_str(&serde_json::to_string(&pending).unwrap()).unwrap();
        assert_eq!(pending_roundtrip, pending);

        let wait = PairWait {
            msg_type: "pair_wait".to_string(),
        };
        let wait_roundtrip: PairWait =
            serde_json::from_str(&serde_json::to_string(&wait).unwrap()).unwrap();
        assert_eq!(wait_roundtrip, wait);

        let chal = AuthChallenge {
            msg_type: "auth_challenge".to_string(),
            challenge: "c123".to_string(),
        };
        let chal_roundtrip: AuthChallenge =
            serde_json::from_str(&serde_json::to_string(&chal).unwrap()).unwrap();
        assert_eq!(chal_roundtrip, chal);

        let resp = AuthResponse {
            msg_type: "auth_response".to_string(),
            signature: "sig==".to_string(),
        };
        let resp_roundtrip: AuthResponse =
            serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(resp_roundtrip, resp);

        let t1 = build_auth_transcript("w1", "c1", "n1", None);
        assert_eq!(t1, b"mini_harness:worker-auth:v1\0w1\0c1\0n1");
        let t2 = build_auth_transcript("w1", "c1", "n1", Some("npk"));
        assert_eq!(t2, b"mini_harness:worker-auth:v1\0w1\0c1\0n1\0rotate\0npk");
        assert_ne!(t1, t2);
    }

    #[test]
    fn exec_params_without_net_until_mean_no_network() {
        let old: ExecStreamParams =
            serde_json::from_value(json!({"exec_id": "e", "command": "true"})).unwrap();
        assert_eq!(old.net_until_ms, None);
        assert!(
            !serde_json::to_string(&old)
                .unwrap()
                .contains("net_until_ms")
        );
    }

    #[test]
    fn port_allowlist_parse_and_enforce() {
        let list = PortAllowlist::parse("5900, 3389,8080-8090").unwrap();
        for ok in [5900, 3389, 8080, 8085, 8090] {
            assert!(list.contains(ok), "{ok}");
        }
        for no in [22, 5901, 8079, 8091] {
            assert!(!list.contains(no), "{no}");
        }
        assert!(PortAllowlist::parse("").unwrap().is_empty());
        assert!(!PortAllowlist::default().contains(80));
        for bad in [
            "0",
            "70000",
            "a",
            "90-80",
            "1-",
            "-5",
            "80;81",
            "10.0.0.1:80",
        ] {
            assert!(PortAllowlist::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tunnel_chunk_limits() {
        assert!(decode_tunnel_chunk("").is_none());
        assert!(decode_tunnel_chunk("!!!!").is_none());
        assert_eq!(decode_tunnel_chunk(&b64_encode(b"hi")).unwrap(), b"hi");
        assert!(decode_tunnel_chunk(&b64_encode(&vec![1; TUNNEL_CHUNK_BYTES])).is_some());
        assert!(decode_tunnel_chunk(&b64_encode(&vec![1; TUNNEL_CHUNK_BYTES + 1])).is_none());
    }

    #[test]
    fn pair_code_generate_format_and_alphabet() {
        for _ in 0..64 {
            let code = generate_pair_code().unwrap();
            assert_eq!(code.len(), 9);
            assert_eq!(&code[4..5], "-");
            for (i, b) in code.bytes().enumerate() {
                if i == 4 {
                    continue;
                }
                assert!(
                    PAIR_CODE_ALPHABET.contains(&b),
                    "unexpected byte {b:?} in pair code `{code}`"
                );
                assert!(!matches!(b, b'I' | b'L' | b'O' | b'U'));
            }
            let norm = normalize_pair_code(&code).unwrap();
            assert_eq!(norm.len(), 8);
            assert_eq!(format_pair_code(&norm), code);
        }
    }

    #[test]
    fn origin_ref_validation_and_redacted_debug() {
        let raw = format!("{}-_9", "a".repeat(40));
        assert_eq!(raw.len(), 43);
        let origin = OriginRef::try_from(raw.clone()).unwrap();
        assert_eq!(origin.as_str(), raw);
        assert_eq!(String::from(origin.clone()), raw);
        assert_eq!(format!("{origin:?}"), "OriginRef(…)");

        for bad in [
            String::new(),
            "a".repeat(42),
            "a".repeat(44),
            format!("{}+", "a".repeat(42)),
            format!("{}/", "a".repeat(42)),
            format!("{}=", "a".repeat(42)),
            format!("{} ", "a".repeat(42)),
            // 43 bytes, but not ASCII.
            format!("{}é", "a".repeat(41)),
        ] {
            assert!(OriginRef::new_validated(bad.clone()).is_err(), "{bad}");
            assert!(serde_json::from_value::<OriginRef>(json!(bad)).is_err());
        }

        let first = OriginRef::generate().unwrap();
        let second = OriginRef::generate().unwrap();
        assert!(OriginRef::new_validated(first.as_str().to_string()).is_ok());
        assert_ne!(first, second);
    }

    #[test]
    fn worker_caps_without_relay_fields_default_false() {
        let caps: WorkerCaps = serde_json::from_value(json!({
            "tools": [], "prompt": true, "max_tasks": 1, "max_inflight": 1, "subdir": true
        }))
        .unwrap();
        assert!(!caps.tg_relay);
        assert!(!caps.probe_subdir);
    }

    fn roundtrip<T>(value: &T) -> T
    where
        T: Serialize + serde::de::DeserializeOwned,
    {
        serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
    }

    #[test]
    fn tg_send_and_probe_subdir_roundtrip() {
        let send = TgSendParams {
            req_id: 7,
            origin: OriginRef::generate().unwrap(),
            text: "merhaba".to_string(),
        };
        assert_eq!(roundtrip(&send), send);
        assert!(!format!("{send:?}").contains(send.origin.as_str()));

        for outcome in [
            TgSendOutcome::Sent,
            TgSendOutcome::Denied {
                reason: TgSendError::Expired,
            },
            TgSendOutcome::Denied {
                reason: TgSendError::Forbidden,
            },
            TgSendOutcome::Denied {
                reason: TgSendError::RateLimited {
                    retry_after_secs: 30,
                },
            },
            TgSendOutcome::Denied {
                reason: TgSendError::TooLarge,
            },
            TgSendOutcome::Denied {
                reason: TgSendError::Unavailable,
            },
        ] {
            let result = TgSendResult { req_id: 7, outcome };
            assert_eq!(roundtrip(&result), result);
        }

        let probe = ProbeSubdirParams {
            req_id: 8,
            subdir: "crates/server".to_string(),
            create: false,
        };
        assert_eq!(roundtrip(&probe), probe);
        let probe_create = ProbeSubdirParams {
            req_id: 9,
            subdir: "new_proj".to_string(),
            create: true,
        };
        assert_eq!(roundtrip(&probe_create), probe_create);

        let kb_call = KnowledgeCallParams {
            req_id: 10,
            task_id: "t-42".to_string(),
            ticket: "secret_ticket_12345".to_string(),
            args: json!({ "action": "index" }),
        };
        assert_eq!(roundtrip(&kb_call), kb_call);
        assert!(!format!("{kb_call:?}").contains("secret_ticket_12345"));
        for outcome in [
            KnowledgeCallOutcome::Ok {
                text: "ok".to_string(),
            },
            KnowledgeCallOutcome::Err {
                message: "forbidden".to_string(),
            },
        ] {
            let result = KnowledgeCallResult {
                req_id: 10,
                outcome,
            };
            assert_eq!(roundtrip(&result), result);
        }

        for outcome in [
            ProbeOutcome::Ok { is_dir: true },
            ProbeOutcome::NotFound,
            ProbeOutcome::OutsideRoot,
            ProbeOutcome::Error {
                msg: "boom".to_string(),
            },
        ] {
            let result = ProbeSubdirResult { req_id: 8, outcome };
            assert_eq!(roundtrip(&result), result);
        }
    }

    #[test]
    fn run_task_origin_is_optional_on_the_wire() {
        let old: RunTaskParams = serde_json::from_value(json!({
            "task_id": "t-1", "ticket": "k-1", "prompt": "hello"
        }))
        .unwrap();
        assert!(old.origin.is_none());
        assert!(serde_json::to_value(&old).unwrap().get("origin").is_none());

        let origin = OriginRef::generate().unwrap();
        let with = RunTaskParams {
            origin: Some(origin.clone()),
            ..old
        };
        assert_eq!(roundtrip(&with).origin, Some(origin));
    }

    #[test]
    fn run_task_allow_outside_workspace_defaults_and_roundtrips() {
        let old: RunTaskParams = serde_json::from_value(json!({
            "task_id": "t-1", "ticket": "k-1", "prompt": "hello"
        }))
        .unwrap();
        assert!(!old.allow_outside_workspace);
        assert!(
            serde_json::to_value(&old)
                .unwrap()
                .get("allow_outside_workspace")
                .is_none()
        );

        let with = RunTaskParams {
            allow_outside_workspace: true,
            ..old
        };
        let encoded = serde_json::to_value(&with).unwrap();
        assert_eq!(encoded.get("allow_outside_workspace"), Some(&json!(true)));
        assert!(roundtrip(&with).allow_outside_workspace);
    }

    #[test]
    fn pair_code_normalize_aliases_and_validation() {
        assert_eq!(
            normalize_pair_code("abcd-efgh").as_deref(),
            Some("ABCDEFGH")
        );
        assert_eq!(
            normalize_pair_code("  ab cd - ef gh  ").as_deref(),
            Some("ABCDEFGH")
        );
        assert_eq!(
            normalize_pair_code("oOiIlL-01").as_deref(),
            Some("00111101")
        );
        assert_eq!(format_pair_code("00111101"), "0011-1101");

        assert!(normalize_pair_code("").is_none());
        assert!(normalize_pair_code("ABCD-EFG").is_none());
        assert!(normalize_pair_code("ABCD-EFGHJ").is_none());
        assert!(normalize_pair_code("ABCD-EFGU").is_none());
        assert!(normalize_pair_code("abcd-efgu").is_none());
        assert!(normalize_pair_code("ABCD-EFG!").is_none());
        assert!(normalize_pair_code("ABCD-EFGÜ").is_none());
    }

    #[test]
    fn tool_call_params_pre_approved_wire_format_and_strictness() {
        let scoped_false = ScopedToolCallParams {
            name: "shell".to_string(),
            arguments: json!({ "command": "true" }),
            exec_id: "exec-1".to_string(),
            project_root: Some("proj".to_string()),
            lease: None,
            pre_approved: false,
        };
        let encoded_false = serde_json::to_value(&scoped_false).unwrap();
        assert!(encoded_false.get("pre_approved").is_none());
        assert_eq!(roundtrip(&scoped_false), scoped_false);

        let scoped_true = ScopedToolCallParams {
            pre_approved: true,
            ..scoped_false
        };
        let encoded_true = serde_json::to_value(&scoped_true).unwrap();
        assert_eq!(encoded_true.get("pre_approved"), Some(&json!(true)));
        assert_eq!(roundtrip(&scoped_true), scoped_true);

        let mut scoped_with_unknown = encoded_true;
        scoped_with_unknown["unexpected"] = json!(1);
        assert!(serde_json::from_value::<ScopedToolCallParams>(scoped_with_unknown).is_err());

        let tool_false = ToolCallParams {
            name: "shell".to_string(),
            arguments: json!({ "command": "true" }),
            exec_id: Some("exec-2".to_string()),
            pre_approved: false,
        };
        let tool_encoded_false = serde_json::to_value(&tool_false).unwrap();
        assert!(tool_encoded_false.get("pre_approved").is_none());
        assert_eq!(roundtrip(&tool_false), tool_false);

        let tool_legacy: ToolCallParams =
            serde_json::from_value(json!({ "name": "read" })).unwrap();
        assert!(!tool_legacy.pre_approved);

        let tool_true = ToolCallParams {
            pre_approved: true,
            ..tool_false
        };
        let tool_encoded_true = serde_json::to_value(&tool_true).unwrap();
        assert_eq!(tool_encoded_true.get("pre_approved"), Some(&json!(true)));
        assert_eq!(roundtrip(&tool_true), tool_true);
    }

    #[test]
    fn legacy_worker_caps_defaults_pre_approved_exec_and_task_steer_false() {
        let caps: WorkerCaps = serde_json::from_value(json!({
            "tools": ["shell"],
            "prompt": true,
            "max_tasks": 2,
            "max_inflight": 4,
            "scoped_tool_call": true
        }))
        .unwrap();
        assert!(!caps.pre_approved_exec);
        assert!(!caps.task_steer);
    }

    #[test]
    fn steer_task_proto_roundtrip_and_strict_params() {
        assert_eq!(METHOD_STEER_TASK, "fleet/steer");
        assert_eq!(ERR_TASK_NOT_FOUND, -32010);

        for (mode, expected_wire) in [
            (FleetSteerMode::Steer, "steer"),
            (FleetSteerMode::Queue, "queue"),
            (FleetSteerMode::Interrupt, "interrupt"),
        ] {
            let wire = serde_json::to_value(mode).unwrap();
            assert_eq!(wire, json!(expected_wire));
            assert_eq!(
                serde_json::from_value::<FleetSteerMode>(wire).unwrap(),
                mode
            );

            let params = SteerTaskParams {
                task_id: "t-1".to_string(),
                mode,
                from: "operator".to_string(),
                text: "stop and check tests".to_string(),
            };
            assert_eq!(roundtrip(&params), params);

            let result = SteerTaskResult {
                message_id: 42,
                queue_len: 3,
                effective_mode: mode,
            };
            assert_eq!(roundtrip(&result), result);
        }

        let mut with_unknown = serde_json::to_value(SteerTaskParams {
            task_id: "t-1".to_string(),
            mode: FleetSteerMode::Steer,
            from: "operator".to_string(),
            text: "hi".to_string(),
        })
        .unwrap();
        with_unknown["extra"] = json!(true);
        assert!(serde_json::from_value::<SteerTaskParams>(with_unknown).is_err());
    }
}
