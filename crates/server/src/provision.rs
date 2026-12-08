//! `ProvisionBroker` (orchestrator plan §3.1): deterministic, secret-blind machine provisioning.
//!
//! An agent may only *request*; a human approves; the activation secret is minted at claim time
//! and returned to the claiming HTTP caller only. No record, event or audit line here ever
//! holds a secret, and no LLM output takes part in an authorization decision.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::admin::auth::AdminPrincipal;
use crate::fleet::audit::AuditActor;
use crate::fleet::events::FleetEvent;
use crate::fleet::server::AdminCore;
use crate::fleet::store_util::{self, now_unix};
use crate::fleet::tokens::{ActivationTokenOpts, AdminLevel};

/// Lifetime of an unclaimed request.
pub const REQUEST_TTL_SECS: u64 = 15 * 60;
pub const MAX_PENDING: usize = 3;
pub const MAX_PER_DAY: usize = 10;
pub const MIN_TOKEN_TTL_SECS: u64 = 300;
pub const MAX_TOKEN_TTL_SECS: u64 = 3600;
pub const DEFAULT_TOKEN_TTL_SECS: u64 = 900;
pub const MAX_BATCH_TTL_SECS: u64 = 90 * 86_400;
pub const DEFAULT_BATCH_TTL_SECS: u64 = 86_400;
pub const MAX_BATCH_USES: u32 = 50;
pub const MAX_NOTE_BYTES: usize = 256;
const MAX_KEPT: usize = 200;
const MAX_TAGS: usize = 32;
const MAX_NAME_LEN: usize = 64;

pub type ProvisionError = (u16, String);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    #[default]
    Restricted,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProvisionKind {
    Worker {
        profile: Profile,
        tags: Vec<String>,
    },
    WorkerBatch {
        profile: Profile,
        tags: Vec<String>,
        max_uses: u32,
    },
    Reactivate {
        worker_id: String,
    },
}

/// Channels able to receive a secret. There is deliberately no Telegram or ctl variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimChannel {
    WebSession { step_up_fresh: bool },
    AdminBearer,
}

/// Who asked. Attached by the server, never taken from model arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub frontend: String,
    pub principal_id: String,
    pub level: AdminLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProvisionStatus {
    PendingHuman,
    Approved,
    Claimed,
    Bound { worker_id: String },
    Denied,
    Expired,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionRequest {
    pub id: String,
    pub kind: ProvisionKind,
    pub name: String,
    pub ttl_secs: u64,
    pub origin: Origin,
    /// Untrusted free text; render quoted.
    pub note: String,
    /// SHA-256 (hex) of the canonical `kind + name + ttl`; approvals bind to it.
    pub params_hash: String,
    pub status: ProvisionStatus,
    pub created_at: u64,
    pub expires_at: u64,
    #[serde(default)]
    pub token_id: Option<String>,
    #[serde(default)]
    pub token_expires_at: Option<u64>,
    /// Workers activated with this request's token.
    #[serde(default)]
    pub bound_workers: Vec<String>,
}

impl ProvisionRequest {
    fn is_batch(&self) -> bool {
        matches!(self.kind, ProvisionKind::WorkerBatch { .. })
    }

    /// Whether a batch still blocks the creation of another one.
    fn batch_active(&self, now: u64) -> bool {
        let ProvisionKind::WorkerBatch { max_uses, .. } = self.kind else {
            return false;
        };
        match self.status {
            ProvisionStatus::PendingHuman | ProvisionStatus::Approved => true,
            ProvisionStatus::Claimed | ProvisionStatus::Bound { .. } => {
                self.token_expires_at.is_some_and(|t| t > now)
                    && self.bound_workers.len() < max_uses as usize
            }
            _ => false,
        }
    }
}

/// Result of a successful claim. Returned to the HTTP caller only; never stored.
#[derive(Clone, Serialize)]
pub struct ClaimedProvision {
    pub id: String,
    pub secret: String,
    pub command: String,
    pub token_id: String,
    pub expires_at: Option<u64>,
    pub max_uses: Option<u32>,
}

/// How the generated install command starts the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStyle {
    /// `sudo mini_harness worker install` (service), optionally `--full`.
    Service { full: bool },
    /// Foreground `mini_harness worker`.
    Run,
}

/// The one place activation install commands are assembled.
pub fn install_command(
    server: &str,
    tls: bool,
    secret: &str,
    style: InstallStyle,
    tags: &[String],
) -> String {
    let head = match style {
        InstallStyle::Service { .. } => "sudo mini_harness worker install",
        InstallStyle::Run => "mini_harness worker",
    };
    let mut command = format!("{head} --server {server} --activation-token {secret}");
    for tag in tags {
        command.push_str(" --tag ");
        command.push_str(tag.trim());
    }
    if style == (InstallStyle::Service { full: true }) {
        command.push_str(" --full");
    }
    if tls {
        command.push_str(" --tls");
    }
    command
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    seq: u64,
    requests: Vec<ProvisionRequest>,
    /// Creation times within the last day, kept apart so pruning cannot reset the daily cap.
    recent: Vec<u64>,
}

pub struct ProvisionBroker {
    path: Option<PathBuf>,
    state: Mutex<State>,
}

fn valid_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_NAME_LEN
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

fn sweep(state: &mut State, now: u64) {
    for req in &mut state.requests {
        let expired = match req.status {
            ProvisionStatus::PendingHuman | ProvisionStatus::Approved => req.expires_at <= now,
            ProvisionStatus::Claimed => req.token_expires_at.is_some_and(|t| t <= now),
            _ => false,
        };
        if expired {
            req.status = ProvisionStatus::Expired;
        }
    }
    state.recent.retain(|t| now.saturating_sub(*t) < 86_400);
}

impl ProvisionBroker {
    /// Loads `path` (`<data>/provision.json`); `None` keeps everything in memory.
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let state = store_util::load(path.as_deref())?;
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        let mut guard = self.state.lock().expect("provision lock poisoned");
        sweep(&mut guard, now_unix());
        guard
    }

    fn save(&self, state: &State) {
        store_util::save_logged(self.path.as_deref(), state);
    }

    pub fn list(&self) -> Vec<ProvisionRequest> {
        self.lock().requests.clone()
    }

    pub fn get(&self, id: &str) -> Option<ProvisionRequest> {
        self.lock().requests.iter().find(|r| r.id == id).cloned()
    }

    /// Records a request awaiting a human. No token exists yet.
    pub fn request(
        &self,
        core: &AdminCore,
        mut kind: ProvisionKind,
        name: &str,
        ttl_secs: Option<u64>,
        note: &str,
        origin: Origin,
    ) -> Result<ProvisionRequest, ProvisionError> {
        let name = name.trim().to_string();
        if !valid_label(&name) {
            return Err((400, "name must be 1..=64 chars of [A-Za-z0-9._:-]".into()));
        }
        if note.len() > MAX_NOTE_BYTES {
            return Err((400, format!("note exceeds {MAX_NOTE_BYTES} bytes")));
        }
        let ttl_secs = match &mut kind {
            ProvisionKind::Worker { tags, .. } => {
                check_tags(tags)?;
                ttl_secs
                    .unwrap_or(DEFAULT_TOKEN_TTL_SECS)
                    .clamp(MIN_TOKEN_TTL_SECS, MAX_TOKEN_TTL_SECS)
            }
            ProvisionKind::Reactivate { worker_id } => {
                if core.inventory.get(worker_id).is_none() {
                    return Err((404, format!("unknown worker `{worker_id}`")));
                }
                ttl_secs
                    .unwrap_or(DEFAULT_TOKEN_TTL_SECS)
                    .clamp(MIN_TOKEN_TTL_SECS, MAX_TOKEN_TTL_SECS)
            }
            ProvisionKind::WorkerBatch { tags, max_uses, .. } => {
                check_tags(tags)?;
                if !(1..=MAX_BATCH_USES).contains(max_uses) {
                    return Err((400, format!("max_uses must be 1..={MAX_BATCH_USES}")));
                }
                let ttl = ttl_secs.unwrap_or(DEFAULT_BATCH_TTL_SECS);
                if ttl > MAX_BATCH_TTL_SECS {
                    return Err((400, "ttl_secs must be at most 90 days".into()));
                }
                ttl.max(MIN_TOKEN_TTL_SECS)
            }
        };

        let canonical = serde_json::to_vec(&json!([&kind, &name, ttl_secs]))
            .map_err(|e| (500, e.to_string()))?;
        let now = now_unix();
        let mut state = self.lock();
        let pending = state
            .requests
            .iter()
            .filter(|r| r.status == ProvisionStatus::PendingHuman)
            .count();
        if pending >= MAX_PENDING {
            return Err((429, format!("at most {MAX_PENDING} pending requests")));
        }
        if state.recent.len() >= MAX_PER_DAY {
            return Err((429, format!("at most {MAX_PER_DAY} requests per day")));
        }
        if matches!(kind, ProvisionKind::WorkerBatch { .. })
            && state.requests.iter().any(|r| r.batch_active(now))
        {
            return Err((409, "another worker batch is still active".into()));
        }
        state.seq += 1;
        let request = ProvisionRequest {
            id: format!("prov_{}", state.seq),
            kind,
            name,
            ttl_secs,
            origin,
            note: harness_core::fleet::redact::redact_secrets(note),
            params_hash: workflow_core::sha256_hex(&canonical),
            status: ProvisionStatus::PendingHuman,
            created_at: now,
            expires_at: now + REQUEST_TTL_SECS,
            token_id: None,
            token_expires_at: None,
            bound_workers: Vec::new(),
        };
        state.recent.push(now);
        state.requests.push(request.clone());
        while state.requests.len() > MAX_KEPT {
            state.requests.remove(0);
        }
        store_util::save(self.path.as_deref(), &*state)
            .map_err(|e| (500, format!("failed to persist request: {e:#}")))?;
        drop(state);

        core.audit.ok(
            "provision.request",
            AuditActor::new(request.origin.frontend.clone())
                .token(request.origin.principal_id.clone(), String::new()),
            Some(request.id.clone()),
            json!({ "kind": request.kind, "name": request.name, "params_hash": request.params_hash }),
        );
        core.fleet.emit_fleet_event(FleetEvent::ProvisionRequested {
            id: request.id.clone(),
            name: request.name.clone(),
            kind: request.kind.clone(),
            origin: request.origin.frontend.clone(),
            note: request.note.clone(),
            params_hash: request.params_hash.clone(),
            expires_at: request.expires_at,
        });
        Ok(request)
    }

    /// Human approval or denial of a pending request. `params_hash`, when given, must match
    /// what the approver was shown.
    pub fn decide(
        &self,
        core: &AdminCore,
        id: &str,
        approve: bool,
        params_hash: Option<&str>,
        actor: AuditActor,
        source: &str,
    ) -> Result<ProvisionRequest, ProvisionError> {
        let mut state = self.lock();
        let req = find_mut(&mut state, id)?;
        if params_hash.is_some_and(|h| h != req.params_hash) {
            return Err((409, "request parameters changed; review it again".into()));
        }
        let allowed = match req.status {
            ProvisionStatus::PendingHuman => true,
            // An approval may still be withdrawn before it is claimed.
            ProvisionStatus::Approved => !approve,
            _ => false,
        };
        if !allowed {
            return Err((409, format!("request `{id}` is no longer pending")));
        }
        req.status = if approve {
            ProvisionStatus::Approved
        } else {
            ProvisionStatus::Denied
        };
        let out = req.clone();
        self.save(&state);
        drop(state);

        let by = actor
            .token_name
            .clone()
            .unwrap_or_else(|| source.to_string());
        core.audit.ok(
            if approve {
                "provision.approve"
            } else {
                "provision.deny"
            },
            actor,
            Some(out.id.clone()),
            json!({ "source": source, "params_hash": out.params_hash }),
        );
        core.fleet.emit_fleet_event(FleetEvent::ProvisionResolved {
            id: out.id.clone(),
            approved: approve,
            by,
            source: source.to_string(),
        });
        Ok(out)
    }

    /// Withdraws a request; for a batch this also revokes the outstanding token.
    pub fn cancel(
        &self,
        core: &AdminCore,
        id: &str,
        actor: AuditActor,
    ) -> Result<ProvisionRequest, ProvisionError> {
        let mut state = self.lock();
        let now = now_unix();
        let req = find_mut(&mut state, id)?;
        let cancellable = matches!(
            req.status,
            ProvisionStatus::PendingHuman | ProvisionStatus::Approved
        ) || req.batch_active(now);
        if !cancellable {
            return Err((409, format!("request `{id}` cannot be cancelled")));
        }
        req.status = ProvisionStatus::Cancelled;
        let out = req.clone();
        self.save(&state);
        drop(state);
        if out.is_batch()
            && let Some(token_id) = &out.token_id
            && let Err(err) = core.revoke_token(token_id)
        {
            eprintln!("[provision] failed to revoke batch token {token_id}: {err:#}");
        }
        core.audit.ok(
            "provision.cancel",
            actor,
            Some(out.id.clone()),
            json!({ "bound": out.bound_workers.len() }),
        );
        core.fleet.emit_fleet_event(FleetEvent::ProvisionResolved {
            id: out.id.clone(),
            approved: false,
            by: "cancel".into(),
            source: "cancel".into(),
        });
        Ok(out)
    }

    /// Mints the one-time secret of an approved request. Succeeds at most once.
    #[allow(clippy::too_many_arguments)]
    pub fn claim(
        &self,
        core: &AdminCore,
        id: &str,
        channel: ClaimChannel,
        claimer: &AdminPrincipal,
        actor: AuditActor,
        server: &str,
        tls: bool,
    ) -> Result<ClaimedProvision, ProvisionError> {
        if claimer.level != AdminLevel::Admin {
            return Err((403, "claiming requires an admin".into()));
        }
        if channel
            == (ClaimChannel::WebSession {
                step_up_fresh: false,
            })
        {
            return Err((401, "claiming requires a fresh re-authentication".into()));
        }
        let mut state = self.lock();
        let req = find_mut(&mut state, id)?;
        if req.is_batch()
            && channel
                != (ClaimChannel::WebSession {
                    step_up_fresh: true,
                })
        {
            return Err((
                403,
                "a worker batch can only be claimed in the Web UI".into(),
            ));
        }
        if req.status != ProvisionStatus::Approved {
            return Err((
                409,
                format!("request `{id}` is not approved or already claimed"),
            ));
        }
        let remote = req.origin.frontend != "web";
        let (allowed_tags, max_uses, reactivate, require_approval, style) = match &req.kind {
            ProvisionKind::Worker { profile, tags } => (
                tags.clone(),
                1,
                None,
                remote.then_some(true),
                InstallStyle::Service {
                    full: *profile == Profile::Full,
                },
            ),
            ProvisionKind::WorkerBatch {
                profile,
                tags,
                max_uses,
            } => (
                tags.clone(),
                *max_uses,
                None,
                Some(true),
                InstallStyle::Service {
                    full: *profile == Profile::Full,
                },
            ),
            ProvisionKind::Reactivate { worker_id } => (
                Vec::new(),
                1,
                Some(worker_id.clone()),
                remote.then_some(true),
                InstallStyle::Run,
            ),
        };
        // The lock is held across minting, so a concurrent claim cannot mint a second token.
        let created = core
            .create_activation_token(
                &format!("prov-{}", req.id),
                ActivationTokenOpts {
                    ttl_secs: Some(req.ttl_secs),
                    max_uses: Some(max_uses),
                    debug_unlimited: false,
                    allowed_tags,
                    reactivate_worker_id: reactivate,
                    require_approval,
                    enroll_compat: false,
                },
            )
            .map_err(|e| (500, format!("failed to mint token: {e:#}")))?;
        req.status = ProvisionStatus::Claimed;
        req.token_id = Some(created.view.id.clone());
        req.token_expires_at = Some(now_unix() + req.ttl_secs);
        let id = req.id.clone();
        self.save(&state);
        drop(state);

        core.audit.ok(
            "provision.claim",
            actor,
            Some(id.clone()),
            json!({ "token_id": created.view.id }),
        );
        let command = install_command(server, tls, &created.secret, style, &[]);
        Ok(ClaimedProvision {
            id,
            command,
            token_id: created.view.id.clone(),
            expires_at: created.view.expires_at,
            max_uses: created.view.max_uses,
            secret: created.secret,
        })
    }

    /// Called after a worker activates: links it to the request that minted `token_id`.
    pub fn bind(&self, core: &AdminCore, token_id: &str, worker_id: &str) {
        let mut state = self.lock();
        let Some(req) = state
            .requests
            .iter_mut()
            .find(|r| r.token_id.as_deref() == Some(token_id))
        else {
            return;
        };
        if !req.bound_workers.iter().any(|w| w == worker_id) {
            req.bound_workers.push(worker_id.to_string());
        }
        if req.status != ProvisionStatus::Cancelled {
            req.status = ProvisionStatus::Bound {
                worker_id: worker_id.to_string(),
            };
        }
        let id = req.id.clone();
        self.save(&state);
        drop(state);
        core.audit.ok(
            "provision.bound",
            AuditActor::system(),
            Some(id),
            json!({ "worker": worker_id, "token_id": token_id }),
        );
    }
}

fn find_mut<'a>(
    state: &'a mut State,
    id: &str,
) -> Result<&'a mut ProvisionRequest, ProvisionError> {
    state
        .requests
        .iter_mut()
        .find(|r| r.id == id)
        .ok_or_else(|| (404, format!("unknown provision request `{id}`")))
}

fn check_tags(tags: &[String]) -> Result<(), ProvisionError> {
    if tags.len() > MAX_TAGS || !tags.iter().all(|t| valid_label(t)) {
        return Err((
            400,
            "tags: at most 32, each 1..=64 of [A-Za-z0-9._:-]".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;
    use std::sync::Arc;

    fn core() -> AdminCore {
        Arc::new(FleetState::new(FleetServerConfig::default(), None)).admin_core()
    }

    fn origin(frontend: &str) -> Origin {
        Origin {
            frontend: frontend.into(),
            principal_id: "p".into(),
            level: AdminLevel::Admin,
        }
    }

    fn admin() -> AdminPrincipal {
        AdminPrincipal {
            level: AdminLevel::Admin,
            token_id: "a".into(),
            token_name: "a".into(),
        }
    }

    fn worker_kind() -> ProvisionKind {
        ProvisionKind::Worker {
            profile: Profile::Restricted,
            tags: vec!["web".into()],
        }
    }

    const FRESH: ClaimChannel = ClaimChannel::WebSession {
        step_up_fresh: true,
    };

    #[test]
    fn request_approve_claim_bind_once() {
        let core = core();
        let broker = ProvisionBroker::open(None).unwrap();
        let req = broker
            .request(
                &core,
                worker_kind(),
                "box",
                Some(10),
                "n",
                origin("telegram"),
            )
            .unwrap();
        assert_eq!(req.ttl_secs, MIN_TOKEN_TTL_SECS);
        let actor = || AuditActor::new("t");
        let claim = |ch| broker.claim(&core, &req.id, ch, &admin(), actor(), "h:1", true);
        assert_eq!(claim(FRESH).err().unwrap().0, 409);
        assert!(
            broker
                .decide(&core, &req.id, true, Some("bad"), actor(), "web")
                .is_err()
        );
        broker
            .decide(&core, &req.id, true, Some(&req.params_hash), actor(), "web")
            .unwrap();
        assert_eq!(
            claim(ClaimChannel::WebSession {
                step_up_fresh: false
            })
            .err()
            .unwrap()
            .0,
            401
        );
        let claimed = claim(ClaimChannel::AdminBearer).unwrap();
        assert!(claimed.command.contains(&claimed.secret));
        assert_eq!(claimed.max_uses, Some(1));
        assert_eq!(claim(FRESH).err().unwrap().0, 409);
        broker.bind(&core, &claimed.token_id, "w-1");
        let stored = broker.get(&req.id).unwrap();
        assert!(matches!(stored.status, ProvisionStatus::Bound { .. }));
        let text = serde_json::to_string(&broker.list()).unwrap();
        assert!(!text.contains(&claimed.secret));
    }

    #[test]
    fn batch_is_web_only_and_single() {
        let core = core();
        let broker = ProvisionBroker::open(None).unwrap();
        let batch = |uses| ProvisionKind::WorkerBatch {
            profile: Profile::Full,
            tags: Vec::new(),
            max_uses: uses,
        };
        let ask = |kind, ttl| broker.request(&core, kind, "fleet", ttl, "", origin("web"));
        assert!(ask(batch(51), None).is_err());
        assert!(ask(batch(2), Some(MAX_BATCH_TTL_SECS + 1)).is_err());
        let req = ask(batch(2), None).unwrap();
        assert_eq!(ask(batch(2), None).err().unwrap().0, 409);
        broker
            .decide(&core, &req.id, true, None, AuditActor::new("t"), "web")
            .unwrap();
        let claim = |ch| {
            broker.claim(
                &core,
                &req.id,
                ch,
                &admin(),
                AuditActor::new("t"),
                "h:1",
                false,
            )
        };
        assert_eq!(claim(ClaimChannel::AdminBearer).err().unwrap().0, 403);
        assert_eq!(claim(FRESH).unwrap().max_uses, Some(2));
        broker.cancel(&core, &req.id, AuditActor::new("t")).unwrap();
        assert!(ask(batch(2), None).is_ok());
    }

    #[test]
    fn pending_cap_and_persistence() {
        let core = core();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("provision.json");
        let broker = ProvisionBroker::open(Some(path.clone())).unwrap();
        for i in 0..MAX_PENDING {
            broker
                .request(
                    &core,
                    worker_kind(),
                    &format!("b{i}"),
                    None,
                    "",
                    origin("web"),
                )
                .unwrap();
        }
        let err = broker.request(&core, worker_kind(), "x", None, "", origin("web"));
        assert_eq!(err.err().unwrap().0, 429);
        let again = ProvisionBroker::open(Some(path.clone())).unwrap();
        assert_eq!(again.list().len(), MAX_PENDING);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
