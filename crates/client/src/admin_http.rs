//! Typed HTTP/1.1 client for the mini_harness Admin API.
//!
//! Security properties:
//! - Bearer tokens live in [`AdminSecret`] (redacted `Debug`/`Display`, zeroed on `Drop`).
//! - Tokens are loaded from an ephemeral `0o600` file referenced by
//!   `MINI_HARNESS_ADMIN_AUTH_FILE` (unlinked immediately after reading) or, for standalone
//!   `nvim-bridge` invocations, from `MINI_HARNESS_ADMIN_TOKEN`.
//! - Lua never constructs URLs; every endpoint is a typed method with strict ID validation.
//! - Built on [`harness_core::httpc`] so TLS options (`--tls-ca`, SNI, insecure) and
//!   secret-redacted error formatting are shared across the workspace.

use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::atomic::{Ordering, compiler_fence};
use std::time::Duration;

use anyhow::{Context, bail};
use harness_core::httpc::{
    DEFAULT_MAX_RESPONSE_BYTES, HttpClientOptions, Url, request_with_options,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fleet::proto::validate_worker_id;
use crate::tls::TlsClientOptions;

pub const ADMIN_AUTH_FILE_ENV: &str = "MINI_HARNESS_ADMIN_AUTH_FILE";
pub const ADMIN_TOKEN_ENV: &str = "MINI_HARNESS_ADMIN_TOKEN";

pub const DEFAULT_ADMIN_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_RECORDING_BYTES: usize = 16 * 1024 * 1024;
const MAX_SAFE_ID_LEN: usize = 128;

/// Bearer credential with redacted formatting and zero-on-drop memory clearing.
#[derive(Clone, PartialEq, Eq)]
pub struct AdminSecret(String);

impl AdminSecret {
    pub fn new(raw: impl Into<String>) -> anyhow::Result<Self> {
        let trimmed = raw.into().trim().to_string();
        if trimmed.is_empty() {
            bail!("admin token is empty");
        }
        if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
            bail!("admin token contains whitespace or control characters");
        }
        Ok(Self(trimmed))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AdminSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AdminSecret([REDACTED])")
    }
}

impl fmt::Display for AdminSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for AdminSecret {
    fn drop(&mut self) {
        zero_string(&mut self.0);
    }
}

/// Validates a safe single-segment ASCII identifier (`[A-Za-z0-9_-]{1,128}`).
pub fn validate_safe_id(id: &str, label: &str) -> anyhow::Result<()> {
    if id.is_empty()
        || id.len() > MAX_SAFE_ID_LEN
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid {label} `{id}`");
    }
    Ok(())
}

/// Percent-encodes a single query value using RFC 3986 unreserved characters.
fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Reads an ephemeral token file and immediately unlinks it (even if reading fails).
pub fn consume_auth_file(path: &Path) -> anyhow::Result<AdminSecret> {
    let read_res = fs::read_to_string(path);
    let _ = fs::remove_file(path);
    let raw =
        read_res.with_context(|| format!("failed to read admin auth file {}", path.display()))?;
    AdminSecret::new(raw)
}

/// Resolves the admin Bearer token from `MINI_HARNESS_ADMIN_AUTH_FILE` (read + unlink) or
/// `MINI_HARNESS_ADMIN_TOKEN`.
pub fn resolve_admin_secret_from_env() -> anyhow::Result<AdminSecret> {
    if let Some(path) = std::env::var_os(ADMIN_AUTH_FILE_ENV).filter(|p| !p.is_empty()) {
        return consume_auth_file(Path::new(&path));
    }
    if let Ok(tok) = std::env::var(ADMIN_TOKEN_ENV)
        && !tok.trim().is_empty()
    {
        return AdminSecret::new(tok);
    }
    bail!("admin token missing; set {ADMIN_TOKEN_ENV} (never pass tokens on the command line)")
}

// ---------------------------------------------------------------------------
// Response & request DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminWorker {
    pub id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub active_tasks: usize,
    #[serde(default)]
    pub inflight: usize,
    #[serde(default)]
    pub draining: bool,
    #[serde(default = "default_true")]
    pub approved: bool,
    #[serde(default)]
    pub control: bool,
    #[serde(default)]
    pub rtt_ms: Option<u64>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminApproval {
    #[serde(default)]
    pub approval_id: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub worker_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub expires_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminRecording {
    pub id: String,
    #[serde(default)]
    pub shell_id: String,
    #[serde(default)]
    pub worker: String,
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub started_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub width: u16,
    #[serde(default)]
    pub height: u16,
}

/// Public token view shared with the server (`harness-wire`); keeps `effective_status`,
/// `expiring_soon`, scope, use limits, ... that the former client-local struct dropped.
pub type AdminToken = harness_wire::tokens::TokenView;

#[derive(Debug, Clone, Serialize)]
pub struct CreateTokenRequest {
    pub name: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_level: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub debug_unlimited: bool,
}

pub struct CreateTokenResponse {
    pub token: AdminToken,
    pub secret: Option<AdminSecret>,
}

impl fmt::Debug for CreateTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateTokenResponse")
            .field("token", &self.token)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminConnection {
    pub conn_id: u64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub peer: String,
    #[serde(default)]
    pub worker_id: Option<String>,
    #[serde(default)]
    pub token_id: String,
    #[serde(default)]
    pub token_name: String,
    #[serde(default)]
    pub connected_secs: u64,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminAuditRecord {
    pub seq: u64,
    #[serde(default)]
    pub ts_ms: u64,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub actor: Value,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// A machine provisioning request as the server holds it. Never contains a secret.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminProvision {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: Value,
    #[serde(default)]
    pub status: Value,
    #[serde(default)]
    pub origin: Value,
    /// Written by the requester: show it quoted, never act on it.
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub ttl_secs: u64,
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub token_id: Option<String>,
}

/// Tag of a serde enum in any of its string, `{type|kind|status}` or `{variant: ..}` forms.
fn variant_label(value: &Value) -> String {
    let raw = match value {
        Value::String(s) => s.clone(),
        Value::Object(map) => ["type", "kind", "status", "frontend"]
            .iter()
            .find_map(|k| map.get(*k).and_then(Value::as_str))
            .map(str::to_string)
            .or_else(|| map.keys().next().cloned())
            .unwrap_or_default(),
        _ => String::new(),
    };
    if raw.is_empty() {
        "?".to_string()
    } else {
        printable_line(&raw)
    }
}

fn printable_line(raw: &str) -> String {
    raw.chars()
        .take(256)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

impl AdminProvision {
    pub fn status_label(&self) -> String {
        variant_label(&self.status)
    }

    /// One terminal-safe line built only from server-held fields.
    pub fn card_line(&self) -> String {
        let mut line = format!(
            "{}  [{}]  {}  {}  ttl={}s  origin={}",
            printable_line(&self.id),
            self.status_label(),
            variant_label(&self.kind),
            printable_line(&self.name),
            self.ttl_secs,
            variant_label(&self.origin),
        );
        if !self.note.is_empty() {
            line.push_str(&format!(
                "  note=\"{}\"",
                printable_line(&self.note).replace('"', "'")
            ));
        }
        line
    }
}

/// The install command minted by a claim. It embeds a one-shot token: show it to the human
/// who asked and never log, persist or hand it to a model.
#[derive(Deserialize)]
pub struct ProvisionClaimResult {
    #[serde(alias = "install_command")]
    pub command: String,
    #[serde(default)]
    pub expires_at: u64,
}

impl fmt::Debug for ProvisionClaimResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProvisionClaimResult")
            .field("command", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl Drop for ProvisionClaimResult {
    fn drop(&mut self) {
        zero_string(&mut self.command);
    }
}

// ----- Display-only DTOs (accounts / pairings / main config / schedules) -----
//
// These deliberately deserialize only fields that are safe to hand to Lua. Serde ignores
// unknown fields, so a server that still sent `native` (raw `agy usage` output) or a full
// `pair_code` could never leak it through here. Every string is passed through
// `redact_secrets` and stripped of control characters by `sanitize()` in the client methods.

/// Redacts secrets, strips control characters and bounds the length of a server string.
fn clean(raw: &str) -> String {
    printable_line(&harness_core::fleet::redact::redact_secrets(raw))
}

fn clean_opt(raw: &mut Option<String>) {
    if let Some(s) = raw.as_mut() {
        *s = clean(s);
    }
}

fn clean_value(v: &Value) -> Value {
    match v {
        Value::Number(_) | Value::Bool(_) => v.clone(),
        Value::String(s) => Value::String(clean(s)),
        _ => Value::Null,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminUsageWindow {
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminQuotaBucket {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub remaining_pct: Option<f64>,
    #[serde(default)]
    pub resets_at: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

/// One account's usage. There is no `native` field by design.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminAccountUsage {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub last_5h: AdminUsageWindow,
    #[serde(default, alias = "last_day")]
    pub day: AdminUsageWindow,
    #[serde(default, alias = "last_week")]
    pub week: AdminUsageWindow,
    #[serde(default)]
    pub cooldown_until: Option<u64>,
    #[serde(default)]
    pub quotas: Vec<AdminQuotaBucket>,
    #[serde(default)]
    pub provider_label: Option<String>,
}

impl AdminAccountUsage {
    fn sanitize(&mut self) {
        self.name = clean(&self.name);
        self.backend = clean(&self.backend);
        self.tags = self.tags.iter().map(|t| clean(t)).collect();
        clean_opt(&mut self.provider_label);
        for q in &mut self.quotas {
            q.label = clean(&q.label);
            clean_opt(&mut q.resets_at);
            clean_opt(&mut q.detail);
            if q.remaining_pct.is_some_and(|p| !p.is_finite()) {
                q.remaining_pct = None;
            }
        }
    }
}

/// A pending worker pairing. Holds only [`pair_code_hint`](Self::pair_code_hint): the full
/// code is read off the worker's screen and typed by the human.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminPairing {
    pub id: String,
    #[serde(default)]
    pub pair_code_hint: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub worker_name: Option<String>,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub peer: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub expires_at: u64,
}

impl AdminPairing {
    fn sanitize(&mut self) {
        self.id = clean(&self.id);
        self.pair_code_hint = clean(&self.pair_code_hint);
        self.fingerprint = clean(&self.fingerprint);
        clean_opt(&mut self.worker_name);
        self.hostname = clean(&self.hostname);
        self.os = clean(&self.os);
        self.arch = clean(&self.arch);
        self.peer = clean(&self.peer);
        self.tags = self.tags.iter().map(|t| clean(t)).collect();
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminCompactTtl {
    #[serde(default)]
    pub stored: Value,
    #[serde(default)]
    pub effective: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminMainConfig {
    #[serde(default)]
    pub approval_mode: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub compact_stale_ttl_secs: AdminCompactTtl,
    #[serde(default)]
    pub subagent_default_backend: String,
}

impl AdminMainConfig {
    fn sanitize(&mut self) {
        self.approval_mode = clean(&self.approval_mode);
        self.backend = clean(&self.backend);
        clean_opt(&mut self.model);
        self.subagent_default_backend = clean(&self.subagent_default_backend);
        self.compact_stale_ttl_secs.stored = clean_value(&self.compact_stale_ttl_secs.stored);
        self.compact_stale_ttl_secs.effective = clean_value(&self.compact_stale_ttl_secs.effective);
    }
}

/// A Main Agent schedule. The prompt is shown as bounded plain text only; the reply chat id
/// is not deserialized.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminSchedule {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub next_fire_unix: u64,
    #[serde(default)]
    pub interval_secs: Option<u64>,
    #[serde(default)]
    pub created_by: String,
}

impl AdminSchedule {
    fn sanitize(&mut self) {
        self.id = clean(&self.id);
        self.label = clean(&self.label);
        self.prompt = clean(&self.prompt).chars().take(160).collect();
        self.created_by = clean(&self.created_by);
    }
}

fn zero_string(s: &mut String) {
    // SAFETY: zeroing the owned UTF-8 buffer with NUL bytes preserves valid UTF-8.
    let bytes = unsafe { s.as_mut_vec() };
    for b in bytes.iter_mut() {
        // SAFETY: b is a valid mutable reference inside the owned buffer.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
    bytes.clear();
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AdminHttpClient {
    base: Url,
    base_path: String,
    secret: AdminSecret,
    tls: TlsClientOptions,
    timeout: Duration,
}

impl fmt::Debug for AdminHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminHttpClient")
            .field("https", &self.base.https)
            .field("host", &self.base.host)
            .field("port", &self.base.port)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

impl AdminHttpClient {
    pub fn from_env(base_url: &str, tls: TlsClientOptions) -> anyhow::Result<Self> {
        let secret = resolve_admin_secret_from_env()?;
        Self::new(base_url, secret, tls)
    }

    pub fn new(base_url: &str, secret: AdminSecret, tls: TlsClientOptions) -> anyhow::Result<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');
        let base = Url::parse(trimmed).context("invalid --admin-url")?;
        if base.target.contains('?') {
            bail!("--admin-url must not contain a query string");
        }
        if !base.https
            && (tls.ca_cert.is_some() || tls.insecure_skip_verify || tls.server_name.is_some())
        {
            bail!(
                "TLS options (--tls-ca, --tls-server-name, --admin-insecure) require an https:// --admin-url"
            );
        }
        let base_path = if base.target == "/" {
            String::new()
        } else {
            base.target.trim_end_matches('/').to_string()
        };
        Ok(Self {
            base,
            base_path,
            secret,
            tls,
            timeout: DEFAULT_ADMIN_TIMEOUT,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn build_url(&self, path_and_query: &str) -> Url {
        let target = if self.base_path.is_empty() {
            path_and_query.to_string()
        } else {
            format!("{}{path_and_query}", self.base_path)
        };
        Url {
            https: self.base.https,
            host: self.base.host.clone(),
            port: self.base.port,
            target,
        }
    }

    fn redact_error(&self, err: anyhow::Error) -> anyhow::Error {
        let raw = format!("{err:#}");
        if raw.contains(self.secret.as_str()) {
            anyhow::anyhow!("{}", raw.replace(self.secret.as_str(), "[REDACTED]"))
        } else {
            err
        }
    }

    async fn send_raw(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
        max_response_bytes: usize,
    ) -> anyhow::Result<Vec<u8>> {
        let url = self.build_url(path_and_query);
        let addrs = url
            .resolve_with_timeout(self.timeout)
            .await
            .map_err(|e| self.redact_error(e))?;
        let mut headers = vec![
            (
                "Authorization".to_string(),
                format!("Bearer {}", self.secret.as_str()),
            ),
            ("Accept".to_string(), "application/json".to_string()),
        ];
        if !body.is_empty() {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        let mut tls = self.tls.clone();
        if url.https {
            tls.enabled = true;
        }
        let opts = HttpClientOptions {
            tls,
            timeout: self.timeout,
            max_response_bytes,
        };
        let resp = request_with_options(&url, &addrs, method, &headers, body, &opts)
            .await
            .map_err(|e| self.redact_error(e))?;
        if (200..300).contains(&resp.status) {
            return Ok(resp.body);
        }
        let msg = serde_json::from_slice::<Value>(&resp.body)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {}", resp.status));
        let clean = msg.replace(self.secret.as_str(), "[REDACTED]");
        bail!("admin API error (HTTP {}): {clean}", resp.status);
    }

    async fn send_json(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Value> {
        let payload = match body {
            Some(v) => serde_json::to_vec(v).context("failed to encode JSON body")?,
            None => Vec::new(),
        };
        let bytes = self
            .send_raw(method, path_and_query, &payload, DEFAULT_MAX_RESPONSE_BYTES)
            .await?;
        if bytes.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&bytes).context("invalid JSON response from admin API")
    }

    // ----- Workers ----------------------------------------------------------

    pub async fn list_workers(&self) -> anyhow::Result<Vec<AdminWorker>> {
        let val = self.send_json("GET", "/api/workers", None).await?;
        let workers = val.get("workers").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(workers).context("invalid workers payload")
    }

    pub async fn worker_control(&self, worker_id: &str, action: &str) -> anyhow::Result<Value> {
        validate_worker_id(worker_id)?;
        match action {
            "approve" => {
                self.send_json("POST", &format!("/api/workers/{worker_id}/approve"), None)
                    .await
            }
            "reject" => {
                self.send_json("POST", &format!("/api/workers/{worker_id}/reject"), None)
                    .await
            }
            "freeze" => {
                self.send_json("POST", &format!("/api/workers/{worker_id}/freeze"), None)
                    .await
            }
            "unfreeze" => {
                self.send_json("POST", &format!("/api/workers/{worker_id}/unfreeze"), None)
                    .await
            }
            "revoke" => {
                self.send_json("POST", &format!("/api/workers/{worker_id}/revoke"), None)
                    .await
            }
            "drain" | "undrain" | "restart" | "shutdown" | "update" => {
                self.send_json(
                    "POST",
                    &format!("/api/workers/{worker_id}/control"),
                    Some(&json!({ "action": action })),
                )
                .await
            }
            other => bail!(
                "unsupported worker action `{other}`; expected approve, reject, drain, undrain, restart, shutdown, update, freeze, unfreeze or revoke"
            ),
        }
    }

    // ----- Approvals --------------------------------------------------------

    pub async fn list_approvals(&self) -> anyhow::Result<Vec<AdminApproval>> {
        let val = self.send_json("GET", "/api/approvals", None).await?;
        let approvals = val.get("approvals").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(approvals).context("invalid approvals payload")
    }

    pub async fn decide_approval(&self, id: &str, allow: bool) -> anyhow::Result<Value> {
        validate_safe_id(id, "approval id")?;
        if id.starts_with("apr_") {
            self.send_json(
                "POST",
                "/api/agent/approve",
                Some(&json!({ "req_id": id, "allow": allow })),
            )
            .await
        } else {
            self.send_json(
                "POST",
                &format!("/api/approvals/{id}"),
                Some(&json!({ "allow": allow })),
            )
            .await
        }
    }

    // ----- Recordings -------------------------------------------------------

    pub async fn list_recordings(&self) -> anyhow::Result<Vec<AdminRecording>> {
        let val = self.send_json("GET", "/api/recordings", None).await?;
        let recs = val.get("recordings").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(recs).context("invalid recordings payload")
    }

    pub async fn fetch_recording(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        validate_safe_id(id, "recording id")?;
        self.send_raw(
            "GET",
            &format!("/api/recordings/{id}"),
            b"",
            MAX_RECORDING_BYTES,
        )
        .await
    }

    // ----- Tokens -----------------------------------------------------------

    pub async fn list_tokens(&self) -> anyhow::Result<Vec<AdminToken>> {
        let val = self.send_json("GET", "/api/tokens", None).await?;
        let tokens = val.get("tokens").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(tokens).context("invalid tokens payload")
    }

    pub async fn create_token(
        &self,
        req: &CreateTokenRequest,
    ) -> anyhow::Result<CreateTokenResponse> {
        if req.name.trim().is_empty() {
            bail!("token name must not be empty");
        }
        let body = serde_json::to_value(req).context("failed to encode create_token request")?;
        let val = self.send_json("POST", "/api/tokens", Some(&body)).await?;
        let token: AdminToken =
            serde_json::from_value(val.get("token").cloned().unwrap_or_else(|| json!({})))
                .context("invalid token payload")?;
        let secret = match val.get("secret").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => Some(AdminSecret::new(s)?),
            _ => None,
        };
        Ok(CreateTokenResponse { token, secret })
    }

    pub async fn token_action(&self, id: &str, action: &str) -> anyhow::Result<Value> {
        validate_safe_id(id, "token id")?;
        match action {
            "freeze" | "unfreeze" | "revoke" | "renew" => {
                self.send_json("POST", &format!("/api/tokens/{id}/{action}"), None)
                    .await
            }
            other => bail!(
                "unsupported token action `{other}`; expected freeze, unfreeze, revoke or renew"
            ),
        }
    }

    // ----- Connections ------------------------------------------------------

    pub async fn list_connections(&self) -> anyhow::Result<Vec<AdminConnection>> {
        let val = self.send_json("GET", "/api/connections", None).await?;
        let conns = val.get("connections").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(conns).context("invalid connections payload")
    }

    pub async fn disconnect_connection(&self, conn_id: u64) -> anyhow::Result<Value> {
        self.send_json(
            "POST",
            &format!("/api/connections/{conn_id}/disconnect"),
            None,
        )
        .await
    }

    // ----- Provisioning -----------------------------------------------------

    pub async fn list_provisions(&self) -> anyhow::Result<Vec<AdminProvision>> {
        let val = self.send_json("GET", "/api/provision", None).await?;
        let list = val.get("provisions").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(list).context("invalid provision payload")
    }

    pub async fn approve_provision(&self, id: &str) -> anyhow::Result<Value> {
        self.provision_post(id, "approve").await
    }

    pub async fn deny_provision(&self, id: &str) -> anyhow::Result<Value> {
        self.provision_post(id, "deny").await
    }

    /// Mints the install command. Only the HTTP response body ever carries it.
    pub async fn claim_provision(&self, id: &str) -> anyhow::Result<ProvisionClaimResult> {
        validate_safe_id(id, "provision id")?;
        let mut bytes = self
            .send_raw(
                "POST",
                &format!("/api/provision/{id}/claim"),
                b"",
                DEFAULT_MAX_RESPONSE_BYTES,
            )
            .await?;
        // Parse errors are replaced: serde may quote the offending value.
        let parsed = serde_json::from_slice::<ProvisionClaimResult>(&bytes);
        bytes.fill(0);
        let claim = parsed.map_err(|_| anyhow::anyhow!("invalid provision claim response"))?;
        if claim.command.trim().is_empty()
            || claim
                .command
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            bail!("the server returned an unusable install command");
        }
        Ok(claim)
    }

    async fn provision_post(&self, id: &str, action: &str) -> anyhow::Result<Value> {
        validate_safe_id(id, "provision id")?;
        self.send_json("POST", &format!("/api/provision/{id}/{action}"), None)
            .await
    }

    // ----- Accounts / quotas ------------------------------------------------

    /// `GET /api/accounts[?refresh=1]`. Read-only; account mutations are human-only.
    pub async fn accounts_usage(&self, refresh: bool) -> anyhow::Result<Vec<AdminAccountUsage>> {
        let path = if refresh {
            "/api/accounts?refresh=1"
        } else {
            "/api/accounts"
        };
        let val = self.send_json("GET", path, None).await?;
        let list = val.get("accounts").cloned().unwrap_or_else(|| json!([]));
        let mut rows: Vec<AdminAccountUsage> =
            serde_json::from_value(list).context("invalid accounts payload")?;
        rows.iter_mut().for_each(AdminAccountUsage::sanitize);
        Ok(rows)
    }

    // ----- Pairings ---------------------------------------------------------

    pub async fn list_pairings(&self) -> anyhow::Result<Vec<AdminPairing>> {
        let val = self.send_json("GET", "/api/pairings", None).await?;
        let list = val.get("pairings").cloned().unwrap_or_else(|| json!([]));
        let mut rows: Vec<AdminPairing> =
            serde_json::from_value(list).context("invalid pairings payload")?;
        rows.iter_mut().for_each(AdminPairing::sanitize);
        Ok(rows)
    }

    /// Approves a pairing with the code the human read off the worker's screen. The code is
    /// sent once and never stored, echoed or logged (it is scrubbed from error text too).
    pub async fn approve_pairing(
        &self,
        id: &str,
        pair_code: &str,
        expected_fingerprint: Option<&str>,
        approved_tags: Option<&[String]>,
    ) -> anyhow::Result<()> {
        validate_safe_id(id, "pairing id")?;
        let code = pair_code.trim();
        if code.is_empty() || code.len() > 64 || code.chars().any(|c| c.is_control()) {
            bail!("invalid pair code");
        }
        let mut body = json!({ "pair_code": code });
        if let Some(fp) = expected_fingerprint
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body["expected_fingerprint"] = json!(fp);
        }
        if let Some(tags) = approved_tags.filter(|t| !t.is_empty()) {
            body["approved_tags"] = json!(tags);
        }
        let res = self
            .send_json("POST", &format!("/api/pairings/{id}/approve"), Some(&body))
            .await;
        match res {
            Ok(_) => Ok(()),
            Err(e) => {
                let msg = format!("{e:#}").replace(code, "[REDACTED]");
                Err(anyhow::anyhow!("{msg}"))
            }
        }
    }

    pub async fn deny_pairing(&self, id: &str) -> anyhow::Result<()> {
        validate_safe_id(id, "pairing id")?;
        self.send_json(
            "POST",
            &format!("/api/pairings/{id}/deny"),
            Some(&json!({})),
        )
        .await
        .map(|_| ())
    }

    // ----- Main agent config / schedules -----------------------------------

    pub async fn main_config(&self) -> anyhow::Result<AdminMainConfig> {
        let val = self.send_json("GET", "/api/main/config", None).await?;
        let mut cfg: AdminMainConfig =
            serde_json::from_value(val).context("invalid main config payload")?;
        cfg.sanitize();
        Ok(cfg)
    }

    /// `PUT /api/main/mode`. `auto-all` and `full-auto` additionally require `confirm` to match
    /// the mode string.
    pub async fn set_main_mode(&self, mode: &str, confirm: Option<&str>) -> anyhow::Result<()> {
        if !matches!(mode, "ask" | "auto-safe" | "auto-all" | "full-auto") {
            bail!("invalid approval mode `{mode}`; expected ask, auto-safe, auto-all or full-auto");
        }
        if matches!(mode, "auto-all" | "full-auto") && confirm != Some(mode) {
            bail!("{mode} requires typing `{mode}` to confirm");
        }
        let mut body = json!({ "mode": mode });
        if let Some(c) = confirm.filter(|c| !c.is_empty()) {
            body["confirm"] = json!(c);
        }
        self.send_json("PUT", "/api/main/mode", Some(&body))
            .await
            .map(|_| ())
    }

    pub async fn list_schedules(&self) -> anyhow::Result<Vec<AdminSchedule>> {
        let val = self.send_json("GET", "/api/main/schedules", None).await?;
        let list = val.get("schedules").cloned().unwrap_or_else(|| json!([]));
        let mut rows: Vec<AdminSchedule> =
            serde_json::from_value(list).context("invalid schedules payload")?;
        rows.iter_mut().for_each(AdminSchedule::sanitize);
        Ok(rows)
    }

    pub async fn cancel_schedule(&self, id: &str) -> anyhow::Result<()> {
        validate_safe_id(id, "schedule id")?;
        self.send_json("DELETE", &format!("/api/main/schedules/{id}"), None)
            .await
            .map(|_| ())
    }

    // ----- Audit ------------------------------------------------------------

    pub async fn query_audit(
        &self,
        limit: usize,
        action_prefix: Option<&str>,
        outcome: Option<&str>,
    ) -> anyhow::Result<Vec<AdminAuditRecord>> {
        let limit = limit.clamp(1, 500);
        let mut qs = format!("/api/audit?limit={limit}");
        if let Some(prefix) = action_prefix.map(str::trim).filter(|s| !s.is_empty()) {
            qs.push_str("&action=");
            qs.push_str(&percent_encode_query(prefix));
        }
        if let Some(out) = outcome.map(str::trim).filter(|s| !s.is_empty()) {
            match out {
                "ok" | "error" | "denied" => {
                    qs.push_str("&outcome=");
                    qs.push_str(out);
                }
                other => bail!("invalid audit outcome `{other}`; expected ok, error or denied"),
            }
        }
        let val = self.send_json("GET", &qs, None).await?;
        let records = val.get("records").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(records).context("invalid audit payload")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    struct CapturedReq {
        method: String,
        target: String,
        auth: Option<String>,
        body: String,
    }

    async fn spawn_mock_admin(
        handler: impl Fn(&CapturedReq) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<CapturedReq>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let captured = Arc::clone(&captured_clone);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };
                    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                    let mut lines = head.lines();
                    let req_line = lines.next().unwrap_or_default();
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let mut content_len = 0usize;
                    let mut auth = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("authorization") {
                                auth = Some(v.trim().to_string());
                            }
                        }
                    }
                    let mut body = raw[header_end + 4..].to_vec();
                    while body.len() < content_len {
                        let Ok(n) = stream.read(&mut buf).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&buf[..n]);
                    }
                    body.truncate(content_len);
                    let req = CapturedReq {
                        method,
                        target,
                        auth,
                        body: String::from_utf8_lossy(&body).into_owned(),
                    };
                    captured.lock().unwrap().push(req.clone());
                    let (status, ctype, resp_body) = handler(&req);
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(&resp_body).await;
                    let _ = stream.flush().await;
                });
            }
        });

        (format!("http://127.0.0.1:{}", addr.port()), captured)
    }

    #[test]
    fn secret_redacts_debug_display_and_consume_auth_file_deletes_file() {
        let secret = AdminSecret::new("super-secret-admin-tok-999").unwrap();
        assert_eq!(format!("{secret:?}"), "AdminSecret([REDACTED])");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert!(!format!("{secret:?}").contains("super-secret"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin_tok_test");
        fs::write(&path, "  file-secret-tok-123 \n").unwrap();
        let loaded = consume_auth_file(&path).unwrap();
        assert_eq!(loaded.as_str(), "file-secret-tok-123");
        assert!(
            !path.exists(),
            "auth file must be immediately deleted after read"
        );
    }

    #[tokio::test]
    async fn admin_http_client_endpoints_auth_and_error_redaction() {
        let token = "mh_adm_SUPER_SECRET_XYZ";
        let (base_url, captured) = spawn_mock_admin(move |req| {
            if req.auth.as_deref() != Some(&format!("Bearer {token}")) {
                return (
                    401,
                    "application/json",
                    format!(r#"{{"error":"unauthorized for {token}"}}"#).into_bytes(),
                );
            }
            match (req.method.as_str(), req.target.as_str()) {
                ("GET", "/api/workers") => (
                    200,
                    "application/json",
                    br#"{"workers":[{"id":"w-1","status":"online","online":true,"hostname":"box1","os":"linux","arch":"x86_64","tags":["prod"],"approved":true,"active_tasks":2}]}"#.to_vec(),
                ),
                ("POST", "/api/workers/w-1/control") => (
                    200,
                    "application/json",
                    br#"{"ok":true,"action":"restart"}"#.to_vec(),
                ),
                ("POST", "/api/workers/w-2/approve") => (
                    200,
                    "application/json",
                    br#"{"worker":{"id":"w-2","approved":true}}"#.to_vec(),
                ),
                ("POST", "/api/workers/w-2/reject") => (
                    200,
                    "application/json",
                    br#"{"rejected":true}"#.to_vec(),
                ),
                ("GET", "/api/approvals") => (
                    200,
                    "application/json",
                    br#"{"approvals":[{"approval_id":"ap-1","worker_id":"w-1","title":"rm -rf /tmp/x","summary":"shell"}]}"#.to_vec(),
                ),
                ("POST", "/api/approvals/ap-1") => (
                    200,
                    "application/json",
                    br#"{"resolved":true}"#.to_vec(),
                ),
                ("POST", "/api/agent/approve") => (
                    200,
                    "application/json",
                    br#"{"resolved":true}"#.to_vec(),
                ),
                ("GET", "/api/recordings") => (
                    200,
                    "application/json",
                    br#"{"recordings":[{"id":"rec-1","worker":"w-1","duration_ms":4200,"bytes":128,"width":80,"height":24}]}"#.to_vec(),
                ),
                ("GET", "/api/recordings/rec-1") => (
                    200,
                    "application/x-asciicast",
                    b"{\"version\":2,\"width\":80,\"height\":24}\n[0.1,\"o\",\"hello\"]\n".to_vec(),
                ),
                ("GET", "/api/tokens") => (
                    200,
                    "application/json",
                    br#"{"tokens":[{"id":"tk_1","name":"ops","role":"admin","status":"active","effective_status":"expired","source":"managed","created_at":1,"last_used_at":null,"last_used_peer":null,"active_connections":1,"connected_ids":["c-1"],"expires_at":2,"expired":true,"expiring_soon":false,"scope":null,"admin_level":"operator","enroll":false,"uses_count":0,"exhausted":false,"debug_unlimited":false,"activation":false}]}"#.to_vec(),
                ),
                ("POST", "/api/tokens") => (
                    201,
                    "application/json",
                    br#"{"token":{"id":"tk_2","name":"newtok","role":"ctl","status":"active","effective_status":"active","source":"managed","created_at":1,"last_used_at":null,"last_used_peer":null,"active_connections":0,"connected_ids":[],"expires_at":3601,"expired":false,"expiring_soon":false,"scope":null,"enroll":false,"uses_count":0,"exhausted":false,"debug_unlimited":false,"activation":false},"secret":"mh_ctl_FRESH_SECRET"}"#.to_vec(),
                ),
                ("POST", "/api/tokens/tk_1/freeze") => (
                    200,
                    "application/json",
                    br#"{"token":{"id":"tk_1","status":"frozen"},"kicked":1}"#.to_vec(),
                ),
                ("GET", "/api/connections") => (
                    200,
                    "application/json",
                    br#"{"connections":[{"conn_id":42,"kind":"worker","label":"w-1","peer":"127.0.0.1:5000","token_name":"ops","status":"online"}]}"#.to_vec(),
                ),
                ("POST", "/api/connections/42/disconnect") => (
                    200,
                    "application/json",
                    br#"{"disconnected":true}"#.to_vec(),
                ),
                ("GET", t) if t.starts_with("/api/audit?") => (
                    200,
                    "application/json",
                    br#"{"records":[{"seq":7,"ts_ms":1700000000000,"action":"worker.approve","outcome":"ok","target":"w-2"}]}"#.to_vec(),
                ),
                _ => (404, "application/json", br#"{"error":"not found"}"#.to_vec()),
            }
        })
        .await;

        let client = AdminHttpClient::new(
            &base_url,
            AdminSecret::new(token).unwrap(),
            TlsClientOptions::default(),
        )
        .unwrap();

        let workers = client.list_workers().await.unwrap();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].id, "w-1");

        assert_eq!(
            client.worker_control("w-1", "restart").await.unwrap()["action"],
            "restart"
        );
        assert_eq!(
            client.worker_control("w-2", "approve").await.unwrap()["worker"]["approved"],
            true
        );
        assert_eq!(
            client.worker_control("w-2", "reject").await.unwrap()["rejected"],
            true
        );
        assert!(client.worker_control("../evil", "restart").await.is_err());

        let approvals = client.list_approvals().await.unwrap();
        assert_eq!(approvals[0].approval_id, "ap-1");
        assert_eq!(
            client.decide_approval("ap-1", true).await.unwrap()["resolved"],
            true
        );
        assert_eq!(
            client.decide_approval("apr_99", false).await.unwrap()["resolved"],
            true
        );

        let recs = client.list_recordings().await.unwrap();
        assert_eq!(recs[0].id, "rec-1");
        let cast_bytes = client.fetch_recording("rec-1").await.unwrap();
        assert!(String::from_utf8_lossy(&cast_bytes).contains("hello"));
        assert!(client.fetch_recording("../escape").await.is_err());

        let tokens = client.list_tokens().await.unwrap();
        assert_eq!(tokens[0].id, "tk_1");
        // Fields the old client-local struct dropped now survive.
        assert_eq!(tokens[0].effective_status, "expired");
        assert_eq!(
            tokens[0].admin_level,
            Some(harness_wire::tokens::AdminLevel::Operator)
        );
        assert!(tokens[0].expired && !tokens[0].expiring_soon);
        let created = client
            .create_token(&CreateTokenRequest {
                name: "newtok".into(),
                role: "ctl".into(),
                ttl_secs: Some(3600),
                admin_level: None,
                debug_unlimited: false,
            })
            .await
            .unwrap();
        assert_eq!(created.token.id, "tk_2");
        assert_eq!(
            created.secret.as_ref().unwrap().as_str(),
            "mh_ctl_FRESH_SECRET"
        );
        assert_eq!(
            client.token_action("tk_1", "freeze").await.unwrap()["kicked"],
            1
        );

        let conns = client.list_connections().await.unwrap();
        assert_eq!(conns[0].conn_id, 42);
        assert_eq!(
            client.disconnect_connection(42).await.unwrap()["disconnected"],
            true
        );

        let audit = client
            .query_audit(50, Some("worker."), Some("ok"))
            .await
            .unwrap();
        assert_eq!(audit[0].seq, 7);
        assert_eq!(audit[0].action, "worker.approve");

        // Verify exact request paths and bodies (release mutex before next await!).
        {
            let reqs = captured.lock().unwrap();
            assert!(
                reqs.iter()
                    .any(|r| r.target == "/api/agent/approve" && r.body.contains("apr_99"))
            );
            assert!(
                reqs.iter()
                    .any(|r| r.target == "/api/audit?limit=50&action=worker.&outcome=ok")
            );
        }

        // Verify error redaction never leaks Bearer token even if server echoes it.
        let bad_client = AdminHttpClient::new(
            &base_url,
            AdminSecret::new("wrong_secret_tok").unwrap(),
            TlsClientOptions::default(),
        )
        .unwrap();
        let err = bad_client.list_workers().await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("HTTP 401"), "{msg}");
        assert!(!msg.contains("wrong_secret_tok"), "token leaked: {msg}");

        // Reject TLS options on http:// URL.
        assert!(
            AdminHttpClient::new(
                &base_url,
                AdminSecret::new(token).unwrap(),
                TlsClientOptions {
                    ca_cert: Some(std::path::PathBuf::from("/tmp/ca.pem")),
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn provision_endpoints_and_claim_redaction() {
        let (url, captured) = spawn_mock_admin(|req| {
            let body: &[u8] = match req.target.as_str() {
                "/api/provision" => {
                    br#"{"provisions":[{"id":"prov_7","name":"box","kind":{"Worker":{}},"status":"pending_human","note":"a\nb","ttl_secs":900}]}"#
                }
                "/api/provision/prov_7/claim" => {
                    br#"{"command":"install --token mht_ONE_SHOT","expires_at":123}"#
                }
                "/api/provision/prov_8/claim" => br#"{"command":42}"#,
                _ => br#"{"ok":true}"#,
            };
            (200, "application/json", body.to_vec())
        })
        .await;
        let client = AdminHttpClient::new(
            &url,
            AdminSecret::new("mh_adm_x").unwrap(),
            TlsClientOptions::default(),
        )
        .unwrap();

        let list = client.list_provisions().await.unwrap();
        let card = list[0].card_line();
        assert!(
            card.contains("[pending_human]") && card.contains("Worker"),
            "{card}"
        );
        assert!(!card.contains('\n'));
        client.approve_provision("prov_7").await.unwrap();
        client.deny_provision("prov_7").await.unwrap();
        let claim = client.claim_provision("prov_7").await.unwrap();
        assert_eq!(claim.command, "install --token mht_ONE_SHOT");
        assert_eq!(claim.expires_at, 123);
        assert!(!format!("{claim:?}").contains("mht_"));
        assert!(client.claim_provision("prov_8").await.is_err());
        assert!(client.claim_provision("../tokens").await.is_err());

        let targets: Vec<String> = captured
            .lock()
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.target))
            .collect();
        assert_eq!(
            &targets[1..4],
            [
                "POST /api/provision/prov_7/approve",
                "POST /api/provision/prov_7/deny",
                "POST /api/provision/prov_7/claim"
            ]
        );
    }

    #[tokio::test]
    async fn main_mode_validation_and_confirm_payload() {
        let (url, captured) = spawn_mock_admin(|req| {
            if req.method == "PUT" && req.target == "/api/main/mode" {
                (
                    200,
                    "application/json",
                    br#"{"approval_mode":"ok"}"#.to_vec(),
                )
            } else {
                (
                    404,
                    "application/json",
                    br#"{"error":"not found"}"#.to_vec(),
                )
            }
        })
        .await;
        let client = AdminHttpClient::new(
            &url,
            AdminSecret::new("mh_adm_x").unwrap(),
            TlsClientOptions::default(),
        )
        .unwrap();

        for bad_mode in ["yolo", "auto"] {
            assert!(client.set_main_mode(bad_mode, None).await.is_err());
        }
        for (mode, bad_confirm) in [
            ("auto-all", None),
            ("auto-all", Some("")),
            ("auto-all", Some("full-auto")),
            ("full-auto", None),
            ("full-auto", Some("")),
            ("full-auto", Some("auto-all")),
        ] {
            assert!(client.set_main_mode(mode, bad_confirm).await.is_err());
        }
        assert!(captured.lock().unwrap().is_empty());

        client.set_main_mode("ask", None).await.unwrap();
        client.set_main_mode("auto-safe", None).await.unwrap();
        client
            .set_main_mode("auto-all", Some("auto-all"))
            .await
            .unwrap();
        client
            .set_main_mode("full-auto", Some("full-auto"))
            .await
            .unwrap();

        let bodies: Vec<Value> = captured
            .lock()
            .unwrap()
            .iter()
            .map(|r| {
                assert_eq!(r.method, "PUT");
                assert_eq!(r.target, "/api/main/mode");
                serde_json::from_str(&r.body).unwrap()
            })
            .collect();
        assert_eq!(
            bodies,
            vec![
                json!({"mode": "ask"}),
                json!({"mode": "auto-safe"}),
                json!({"mode": "auto-all", "confirm": "auto-all"}),
                json!({"mode": "full-auto", "confirm": "full-auto"}),
            ]
        );
    }
}
