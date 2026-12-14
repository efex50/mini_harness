//! HTTP handlers for provisioning, projects and the server Main Agent.

use std::net::SocketAddr;
use std::sync::Arc;

use harness_agent::settings::{
    HarnessSettings, apply_compact_setting, apply_subagent_setting, load_settings, save_settings,
};
use harness_core::fleet::redact::redact_secrets;
use harness_core::net_policy::{NetPolicy, PodmanPolicy};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::admin::agent::ApproveOutcome;
use crate::admin::api::{
    AdminAppState, SSE_KEEPALIVE_INTERVAL, SSE_REVALIDATE_INTERVAL, authorize_sse,
};
use crate::admin::auth::{AdminIdentity, AdminPrincipal, AuthKind};
use crate::admin::http::{HttpRequest, HttpResponse, write_sse_headers};
use crate::fleet::audit::AuditActor;
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::skills::SkillDir;
use crate::main_agent::{MainAgentHub, MainApprovalMode, MainEvent, PromptError, PromptOutcome};
use crate::projects::ProjectSpec;
use crate::provision::ClaimChannel;

const HISTORY_LIMIT: usize = 200;

/// Routes handled here; `None` for everything else.
pub(super) async fn dispatch(
    app: &Arc<AdminAppState>,
    req: &HttpRequest,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> Option<HttpResponse> {
    let segs: Vec<&str> = req
        .path
        .strip_prefix("/api/")?
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let method = req.method.as_str();
    match segs.first().copied() {
        Some("provision") => Some(provision(app, req, method, &segs[1..], identity, actor)),
        Some("projects") => Some(projects(app, req, method, &segs[1..], identity, actor)),
        Some("main") => Some(main(app, req, method, &segs[1..], identity, actor).await),
        _ => None,
    }
}

fn not_found() -> HttpResponse {
    HttpResponse::error_json(404, "not found")
}

fn parse<T: for<'de> Deserialize<'de>>(req: &HttpRequest) -> Result<T, HttpResponse> {
    let body: &[u8] = if req.body.iter().all(u8::is_ascii_whitespace) {
        b"{}"
    } else {
        &req.body
    };
    serde_json::from_slice(body)
        .map_err(|err| HttpResponse::error_json(400, &format!("invalid JSON body: {err}")))
}

fn reply<T: serde::Serialize>(status: u16, result: Result<T, (u16, String)>) -> HttpResponse {
    match result {
        Ok(value) => HttpResponse::json(status, &json!(value)),
        Err((code, msg)) => HttpResponse::error_json(code, &msg),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionBody {
    #[serde(default)]
    params_hash: Option<String>,
}

fn provision(
    app: &AdminAppState,
    req: &HttpRequest,
    method: &str,
    rest: &[&str],
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    let broker = &app.core.fleet.provision;
    match (method, rest) {
        ("GET", []) => HttpResponse::json(200, &json!({ "requests": broker.list() })),
        ("POST", [id, op @ ("approve" | "deny")]) => {
            let body: DecisionBody = match parse(req) {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            reply(
                200,
                broker.decide(
                    &app.core,
                    id,
                    *op == "approve",
                    body.params_hash.as_deref(),
                    actor.clone(),
                    "web",
                ),
            )
        }
        ("POST", [id, "claim"]) => {
            let channel = match identity.kind {
                AuthKind::Bearer => ClaimChannel::AdminBearer,
                AuthKind::Cookie { .. } => ClaimChannel::WebSession {
                    step_up_fresh: app.auth.is_step_up_fresh(identity),
                },
            };
            let claimed = broker.claim(
                &app.core,
                id,
                channel,
                &identity.principal,
                actor.clone(),
                &app.fleet_addr,
                app.fleet_tls,
            );
            match claimed {
                Ok(c) => HttpResponse::json(
                    200,
                    &json!({
                        "id": c.id,
                        "secret": c.secret,
                        "command": c.command,
                        "token_id": c.token_id,
                        "expires_at": c.expires_at,
                        "max_uses": c.max_uses,
                    }),
                ),
                Err((code, msg)) => HttpResponse::error_json(code, &msg),
            }
        }
        _ => not_found(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillBody {
    content: String,
}

/// `GET [..]`, `PUT [.., name]`, `DELETE [.., name]` over one skills directory. Writes reach
/// here only after the Admin level and step-up gates.
fn skills(
    app: &AdminAppState,
    req: &HttpRequest,
    method: &str,
    rest: &[&str],
    dir: &SkillDir,
    scope: &str,
    actor: &AuditActor,
) -> HttpResponse {
    let audit = |action: &str, name: &str| {
        app.core.audit.ok(
            action,
            actor.clone(),
            Some(format!("{scope}:{name}")),
            json!({}),
        );
    };
    match (method, rest) {
        ("GET", []) => HttpResponse::json(200, &json!({ "skills": dir.list() })),
        ("PUT", [name]) => {
            let body: SkillBody = match parse(req) {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            let result = dir.put(name, &body.content);
            if result.is_ok() {
                audit("skill.put", name);
            }
            reply(200, result)
        }
        ("DELETE", [name]) => match dir.delete(name) {
            Ok(true) => {
                audit("skill.delete", name);
                HttpResponse::json(200, &json!({ "deleted": true }))
            }
            Ok(false) => not_found(),
            Err((code, msg)) => HttpResponse::error_json(code, &msg),
        },
        _ => not_found(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NetPolicyBody {
    net_policy: NetPolicy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PodmanPolicyBody {
    podman_policy: PodmanPolicy,
}

/// Create/update/delete reach here only after the Admin level and step-up gates.
fn projects(
    app: &AdminAppState,
    req: &HttpRequest,
    method: &str,
    rest: &[&str],
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    let registry = &app.core.fleet.projects;
    if let [id, "skills", tail @ ..] = rest {
        if registry.get(id).is_none() {
            return not_found();
        }
        let token_store = app.core.fleet.cfg.token_store_path.as_deref();
        let Some(dir) = SkillDir::project(token_store, id) else {
            return HttpResponse::error_json(
                409,
                "project skills need a persistent data directory",
            );
        };
        return skills(app, req, method, tail, &dir, id, actor);
    }
    match (method, rest) {
        ("GET", []) => HttpResponse::json(200, &json!({ "projects": registry.list() })),
        ("GET", [id]) => match registry.get(id) {
            Some(project) => HttpResponse::json(200, &json!(project)),
            None => not_found(),
        },
        ("POST", []) => match parse::<ProjectSpec>(req) {
            Ok(spec) => reply(201, registry.create(spec, &identity.principal.token_name)),
            Err(resp) => resp,
        },
        ("PUT", [id]) => match parse::<ProjectSpec>(req) {
            Ok(spec) => {
                let res = registry.update(id, spec);
                if let Ok(ref project) = res
                    && project.status != crate::projects::ProjectStatus::Active
                {
                    app.core.fleet.origins.revoke_project(id);
                    if let Some(tg) = app.core.fleet.telegram_hub() {
                        let _ = tg.targets.purge_project(id);
                    }
                }
                reply(200, res)
            }
            Err(resp) => resp,
        },
        ("PUT", [id, "escape", "net_policy"]) => match parse::<NetPolicyBody>(req) {
            Ok(body) => reply(
                200,
                registry
                    .set_net_policy(id, body.net_policy)
                    .map(|(project, previous)| json!({ "project": project, "previous": previous })),
            ),
            Err(resp) => resp,
        },
        ("PUT", [id, "escape", "podman_policy"]) => match parse::<PodmanPolicyBody>(req) {
            Ok(body) => reply(
                200,
                registry
                    .set_podman_policy(id, body.podman_policy)
                    .map(|(project, previous)| json!({ "project": project, "previous": previous })),
            ),
            Err(resp) => resp,
        },
        ("DELETE", [id]) => {
            let res = registry.delete(id);
            if res.is_ok() {
                app.core.fleet.origins.revoke_project(id);
                if let Some(tg) = app.core.fleet.telegram_hub() {
                    let _ = tg.targets.purge_project(id);
                }
            }
            reply(200, res.map(|()| json!({ "deleted": true })))
        }
        _ => not_found(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PromptBody {
    text: String,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveBody {
    req_id: String,
    allow: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskBody {
    #[serde(default)]
    choice: Option<usize>,
    #[serde(default)]
    text: Option<String>,
}

async fn main(
    app: &AdminAppState,
    req: &HttpRequest,
    method: &str,
    rest: &[&str],
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    let Some(hub) = app.core.fleet.main_hub() else {
        return HttpResponse::error_json(503, "the Main Agent is not running");
    };
    if let ["skills", tail @ ..] = rest {
        return skills(app, req, method, tail, &hub.skill_dir(), "main", actor);
    }
    match (method, rest) {
        ("GET", ["prompt"]) => HttpResponse::json(200, &json!(hub.status())),
        ("POST", ["prompt"]) => {
            let body: PromptBody = match parse(req) {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            let kind = match harness_core::inbox::InboxKind::parse_mode(
                body.mode.as_deref().unwrap_or("queue"),
            ) {
                Ok(k) => k,
                Err(msg) => return HttpResponse::error_json(400, &msg),
            };
            match hub
                .prompt_with_mode(
                    &body.text,
                    Vec::new(),
                    identity.principal.clone(),
                    "web",
                    None,
                    kind,
                )
                .await
            {
                Ok(PromptOutcome::Started) => {
                    HttpResponse::json(202, &json!({ "accepted": true, "queued": false }))
                }
                Ok(PromptOutcome::Queued { id, position, kind }) => HttpResponse::json(
                    202,
                    &json!({
                        "accepted": true,
                        "queued": true,
                        "id": id,
                        "position": position,
                        "mode": kind.as_str(),
                    }),
                ),
                Err(e @ PromptError::Busy) => HttpResponse::error_json(409, &e.to_string()),
                Err(PromptError::Invalid(msg)) => {
                    HttpResponse::error_json(400, &redact_secrets(&msg))
                }
            }
        }
        ("GET", ["queue"]) => {
            let items = hub.queue_list();
            HttpResponse::json(200, &json!({ "queued": items.len(), "items": items }))
        }
        ("DELETE", ["queue"]) => {
            let cleared = hub.queue_clear();
            HttpResponse::json(200, &json!({ "cleared": cleared }))
        }
        ("DELETE", ["queue", id]) => match id.parse::<u64>() {
            Ok(id) => HttpResponse::json(200, &json!({ "dropped": hub.queue_drop(id).is_some() })),
            Err(_) => HttpResponse::error_json(400, "invalid queue item id"),
        },
        ("POST", ["cancel"]) => {
            HttpResponse::json(200, &json!({ "cancelled": hub.cancel().await }))
        }
        ("POST", ["approve"]) => {
            let body: ApproveBody = match parse(req) {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            match hub.approve(&body.req_id, body.allow, &identity.principal, "web") {
                ApproveOutcome::Resolved => HttpResponse::json(200, &json!({ "resolved": true })),
                ApproveOutcome::Unknown => HttpResponse::error_json(404, "approval not found"),
                ApproveOutcome::Forbidden { required } => {
                    HttpResponse::error_json(403, &format!("this approval requires {required}"))
                }
            }
        }
        ("GET", ["config"]) => {
            let settings = if cfg!(test) {
                HarnessSettings::default()
            } else {
                load_settings()
            };
            HttpResponse::json(200, &config_view(&hub, &settings))
        }
        ("PUT", ["mode"]) => put_mode(&hub, req, &identity.principal),
        ("PATCH", ["config"]) => patch_config(&hub, req),
        ("GET", ["schedules"]) => {
            HttpResponse::json(200, &json!({ "schedules": hub.schedules.list() }))
        }
        ("DELETE", ["schedules", id]) => match hub.schedules.cancel(id) {
            Ok(true) => HttpResponse::json(200, &json!({ "cancelled": true, "id": id })),
            Ok(false) => not_found(),
            Err(_) => HttpResponse::error_json(500, "failed to persist the schedule change"),
        },
        ("GET", ["history"]) => {
            HttpResponse::json(200, &json!({ "entries": hub.history(HISTORY_LIMIT) }))
        }
        ("GET", ["memory"]) => {
            let entries: Vec<Value> = hub
                .store()
                .memory_all()
                .into_iter()
                .map(|(name, body)| json!({ "name": name, "body": body }))
                .collect();
            HttpResponse::json(200, &json!({ "memory": entries }))
        }
        ("GET", ["handoffs"]) => {
            HttpResponse::json(200, &json!({ "handoffs": hub.list_handoffs() }))
        }
        ("GET", ["designs"]) => {
            let designs: Vec<Value> = hub
                .store()
                .list("designs")
                .into_iter()
                .map(|id| {
                    let files = hub.store().list(&format!("designs/{id}"));
                    json!({ "id": id, "files": files })
                })
                .collect();
            HttpResponse::json(200, &json!({ "designs": designs }))
        }
        ("POST", ["ask", ask_id]) => {
            let body: AskBody = match parse(req) {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            if hub.answer_ask(ask_id, body.choice, body.text, actor.clone()) {
                HttpResponse::json(200, &json!({ "answered": true }))
            } else {
                HttpResponse::error_json(404, "no such pending question, or invalid answer")
            }
        }
        _ => not_found(),
    }
}

/// Allowed `subagent_default_backend` values (`default` clears the stored override).
const SUBAGENT_BACKENDS: [&str; 6] = ["auto", "claude", "agy", "opencode", "codex", "default"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModeBody {
    mode: String,
    #[serde(default)]
    confirm: Option<String>,
}

/// Validates and applies an approval-mode change. `auto-all` needs `confirm == "auto-all"`;
/// `full-auto` needs `confirm == "full-auto"` and an Admin principal.
/// Reaches here only after the Admin level and step-up gates.
fn apply_mode(
    hub: &MainAgentHub,
    mode: &str,
    confirm: Option<&str>,
    principal: &AdminPrincipal,
) -> Result<MainApprovalMode, (u16, String)> {
    let Some(mode) = MainApprovalMode::parse(mode.trim()) else {
        return Err((
            400,
            "mode must be ask, auto-safe, auto-all or full-auto".to_string(),
        ));
    };
    if mode == MainApprovalMode::AutoAll && confirm != Some("auto-all") {
        return Err((
            400,
            "auto-all requires confirm=\"auto-all\" in the request body".to_string(),
        ));
    }
    if mode == MainApprovalMode::FullAuto {
        if confirm != Some("full-auto") {
            return Err((
                400,
                "full-auto requires confirm=\"full-auto\" in the request body".to_string(),
            ));
        }
        if principal.level < AdminLevel::Admin {
            return Err((403, "full-auto requires an Admin principal".to_string()));
        }
    }
    hub.set_approval_mode_by(mode, Some(principal.clone()))
        .map_err(|_| (500, "failed to persist the approval mode".to_string()))?;
    Ok(mode)
}

/// `PUT /api/main/mode` (audited as `main.mode` by the central admin audit).
fn put_mode(hub: &MainAgentHub, req: &HttpRequest, principal: &AdminPrincipal) -> HttpResponse {
    let body: ModeBody = match parse(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match apply_mode(hub, &body.mode, body.confirm.as_deref(), principal) {
        Ok(mode) => HttpResponse::json(200, &json!({ "approval_mode": mode })),
        Err((code, msg)) => HttpResponse::error_json(code, &msg),
    }
}

fn config_view(hub: &MainAgentHub, settings: &HarnessSettings) -> Value {
    let status = hub.status();
    json!({
        "approval_mode": hub.approval_mode(),
        "backend": status.backend,
        "model": status.model,
        "compact_stale_ttl_secs": {
            "stored": settings.compact_stale_ttl_secs,
            "effective": hub
                .compact_stale_ttl_override()
                .unwrap_or_else(|| settings.compact_stale_ttl_secs()),
        },
        "subagent_default_backend": settings.subagent_default_backend,
    })
}

/// Applies a `PATCH /api/main/config` body to `settings` through the shared settings parsers.
/// `compact_stale_ttl_secs`: `null`/`"default"` clears, `0` disables, a positive integer sets.
/// `subagent_default_backend`: one of [`SUBAGENT_BACKENDS`] (`default` clears).
fn apply_config_patch(settings: &mut HarnessSettings, body: &Value) -> Result<(), String> {
    let Some(map) = body.as_object() else {
        return Err("body must be a JSON object".to_string());
    };
    if map.is_empty() {
        return Err(
            "nothing to change (expected compact_stale_ttl_secs or subagent_default_backend)"
                .to_string(),
        );
    }
    if let Some(key) = map.keys().find(|k| {
        !matches!(
            k.as_str(),
            "compact_stale_ttl_secs" | "subagent_default_backend"
        )
    }) {
        return Err(format!("unknown field `{key}`"));
    }
    if let Some(v) = map.get("compact_stale_ttl_secs") {
        let arg = match v {
            Value::Null => "stale-ttl default".to_string(),
            Value::String(s) if s.trim().eq_ignore_ascii_case("default") => {
                "stale-ttl default".to_string()
            }
            Value::Number(n) => match n.as_u64() {
                Some(secs) => format!("stale-ttl {secs}"),
                None => {
                    return Err("compact_stale_ttl_secs must be a non-negative integer".to_string());
                }
            },
            _ => {
                return Err(
                    "compact_stale_ttl_secs must be null, \"default\" or a non-negative integer"
                        .to_string(),
                );
            }
        };
        apply_compact_setting(settings, &arg).map_err(|e| format!("{e:#}"))?;
    }
    if let Some(v) = map.get("subagent_default_backend") {
        let backend = match v {
            Value::Null => "default".to_string(),
            Value::String(s) => s.trim().to_ascii_lowercase(),
            _ => return Err("subagent_default_backend must be a string".to_string()),
        };
        if !SUBAGENT_BACKENDS.contains(&backend.as_str()) {
            return Err(format!(
                "subagent_default_backend must be one of {}",
                SUBAGENT_BACKENDS.join(" | ")
            ));
        }
        apply_subagent_setting(settings, &format!("default-backend {backend}"))
            .map_err(|e| format!("{e:#}"))?;
    }
    Ok(())
}

/// `PATCH /api/main/config` (audited as `main.config` by the central admin audit).
fn patch_config(hub: &MainAgentHub, req: &HttpRequest) -> HttpResponse {
    let body: Value = match parse(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let mut settings = if cfg!(test) {
        HarnessSettings::default()
    } else {
        load_settings()
    };
    if let Err(msg) = apply_config_patch(&mut settings, &body) {
        return HttpResponse::error_json(400, &redact_secrets(&msg));
    }
    if cfg!(test) {
        return HttpResponse::error_json(500, "settings path is not configured in unit tests");
    }
    if save_settings(&settings).is_err() {
        return HttpResponse::error_json(500, "failed to save settings");
    }
    HttpResponse::json(200, &config_view(hub, &settings))
}

async fn write_event<W: AsyncWrite + Unpin>(writer: &mut W, ev: &MainEvent) -> std::io::Result<()> {
    let data = serde_json::to_string(ev).unwrap_or_default();
    writer
        .write_all(format!("id: {}\ndata: {data}\n\n", ev.id).as_bytes())
        .await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::agent::AdminAgentConfig;
    use crate::config::BackendPreset;
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;
    use crate::main_agent::MainAgentOptions;

    fn hub(root: &std::path::Path, ttl: Option<u64>) -> (Arc<FleetState>, Arc<MainAgentHub>) {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let cfg = AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..AdminAgentConfig::default()
        };
        let options = MainAgentOptions {
            root: Some(root.to_path_buf()),
            compact_stale_ttl_secs: ttl,
            ..Default::default()
        };
        let hub = MainAgentHub::new(state.admin_core(), cfg, options).expect("hub");
        (state, hub)
    }

    fn req(method: &str, path: &str, body: Value) -> HttpRequest {
        HttpRequest {
            method: method.to_string(),
            raw_target: path.to_string(),
            path: path.to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    fn body_json(resp: &HttpResponse) -> Value {
        serde_json::from_slice(&resp.body).unwrap()
    }

    #[tokio::test]
    async fn put_mode_requires_confirm_for_auto_all_and_full_auto_and_reports_status() {
        let dir = tempfile::tempdir().unwrap();
        let (_state, hub) = hub(dir.path(), Some(0));
        assert_eq!(hub.status().approval_mode, MainApprovalMode::Ask);
        let admin = AdminPrincipal {
            level: AdminLevel::Admin,
            token_id: "tk_admin".to_string(),
            token_name: "admin-alice".to_string(),
        };
        let operator = AdminPrincipal {
            level: AdminLevel::Operator,
            token_id: "tk_op".to_string(),
            token_name: "op-bob".to_string(),
        };
        let put = |body: Value| put_mode(&hub, &req("PUT", "/api/main/mode", body), &admin);

        // auto-all and full-auto without (or with a wrong) confirm are 400 and change nothing.
        for body in [
            json!({ "mode": "auto-all" }),
            json!({ "mode": "auto-all", "confirm": "yes" }),
            json!({ "mode": "auto-all", "confirm": "AUTO-ALL" }),
            json!({ "mode": "full-auto" }),
            json!({ "mode": "full-auto", "confirm": "yes" }),
            json!({ "mode": "full-auto", "confirm": "auto-all" }),
            json!({ "mode": "full-auto", "confirm": "FULL-AUTO" }),
        ] {
            assert_eq!(put(body).status, 400);
            assert_eq!(hub.approval_mode(), MainApprovalMode::Ask);
        }
        // Operator principal cannot enable full-auto even with matching confirm.
        assert_eq!(
            put_mode(
                &hub,
                &req(
                    "PUT",
                    "/api/main/mode",
                    json!({ "mode": "full-auto", "confirm": "full-auto" })
                ),
                &operator,
            )
            .status,
            403
        );
        assert_eq!(hub.approval_mode(), MainApprovalMode::Ask);

        // Unknown modes and unknown fields are rejected.
        assert_eq!(put(json!({ "mode": "yolo" })).status, 400);
        assert_eq!(put(json!({ "mode": "ask", "extra": 1 })).status, 400);
        assert_eq!(put(json!({})).status, 400);

        // Other modes need no confirmation.
        let resp = put(json!({ "mode": "auto-safe" }));
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["approval_mode"], "auto-safe");
        assert_eq!(hub.approval_mode(), MainApprovalMode::AutoSafe);
        assert_eq!(
            serde_json::to_value(hub.status()).unwrap()["approval_mode"],
            "auto-safe"
        );

        let resp = put(json!({ "mode": "auto-all", "confirm": "auto-all" }));
        assert_eq!(resp.status, 200);
        assert_eq!(hub.approval_mode(), MainApprovalMode::AutoAll);

        let resp = put(json!({ "mode": "full-auto", "confirm": "full-auto" }));
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["approval_mode"], "full-auto");
        assert_eq!(hub.approval_mode(), MainApprovalMode::FullAuto);
        assert_eq!(
            serde_json::to_value(hub.status()).unwrap()["approval_mode"],
            "full-auto"
        );
        assert_eq!(
            hub.full_auto_principal_name().as_deref(),
            Some("admin-alice")
        );

        assert_eq!(put(json!({ "mode": "ask" })).status, 200);
        assert_eq!(hub.approval_mode(), MainApprovalMode::Ask);
        assert_eq!(hub.full_auto_principal_name(), None);
    }

    #[test]
    fn config_patch_validates_and_maps_values() {
        let mut s = HarnessSettings::default();
        let patch = |s: &mut HarnessSettings, body: Value| apply_config_patch(s, &body);

        patch(&mut s, json!({ "compact_stale_ttl_secs": 3600 })).unwrap();
        assert_eq!(s.compact_stale_ttl_secs, Some(3600));
        patch(&mut s, json!({ "compact_stale_ttl_secs": 0 })).unwrap();
        assert_eq!(s.compact_stale_ttl_secs, Some(0));
        patch(&mut s, json!({ "compact_stale_ttl_secs": null })).unwrap();
        assert_eq!(s.compact_stale_ttl_secs, None);
        patch(&mut s, json!({ "compact_stale_ttl_secs": 5 })).unwrap();
        patch(&mut s, json!({ "compact_stale_ttl_secs": "default" })).unwrap();
        assert_eq!(s.compact_stale_ttl_secs, None);
        for bad in [
            json!(-1),
            json!(1.5),
            json!("soon"),
            json!(true),
            json!([1]),
        ] {
            assert!(
                patch(&mut s, json!({ "compact_stale_ttl_secs": bad })).is_err(),
                "{bad}"
            );
        }

        for backend in ["auto", "claude", "agy", "opencode", "codex", "CLAUDE"] {
            patch(&mut s, json!({ "subagent_default_backend": backend })).unwrap();
            assert_eq!(
                s.subagent_default_backend.as_deref(),
                Some(backend.to_ascii_lowercase().as_str())
            );
        }
        patch(&mut s, json!({ "subagent_default_backend": "default" })).unwrap();
        assert_eq!(s.subagent_default_backend, None);
        patch(&mut s, json!({ "subagent_default_backend": "agy" })).unwrap();
        patch(&mut s, json!({ "subagent_default_backend": null })).unwrap();
        assert_eq!(s.subagent_default_backend, None);
        // Aliases accepted by the CLI parser are not part of the HTTP allowlist.
        for bad in [json!("gemini"), json!("nope"), json!(""), json!(7)] {
            assert!(
                patch(&mut s, json!({ "subagent_default_backend": bad })).is_err(),
                "{bad}"
            );
        }

        // Empty bodies, unknown fields and non-objects are rejected.
        assert!(patch(&mut s, json!({})).is_err());
        assert!(patch(&mut s, json!({ "compact_model": "haiku" })).is_err());
        assert!(patch(&mut s, json!([1])).is_err());
        assert_eq!(s.compact_model, None);
    }

    #[tokio::test]
    async fn config_view_reports_stored_and_effective_values() {
        let dir = tempfile::tempdir().unwrap();
        let (_state, hub) = hub(dir.path(), None);
        let mut settings = HarnessSettings::default();
        let v = config_view(&hub, &settings);
        assert_eq!(v["approval_mode"], "ask");
        assert!(v["backend"].is_string());
        assert!(v["compact_stale_ttl_secs"]["stored"].is_null());
        assert_eq!(v["compact_stale_ttl_secs"]["effective"], 172_800);
        assert!(v["subagent_default_backend"].is_null());

        settings.compact_stale_ttl_secs = Some(0);
        settings.subagent_default_backend = Some("auto".into());
        let v = config_view(&hub, &settings);
        assert_eq!(v["compact_stale_ttl_secs"]["stored"], 0);
        assert_eq!(v["compact_stale_ttl_secs"]["effective"], 0);
        assert_eq!(v["subagent_default_backend"], "auto");
        // The text of the view never includes anything but these fields.
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 5, "{keys:?}");
    }

    #[tokio::test]
    async fn schedule_store_list_and_cancel_back_the_endpoints() {
        use crate::fleet::tokens::AdminLevel;
        use crate::main_agent::schedule::NewSchedule;

        let dir = tempfile::tempdir().unwrap();
        let (_state, hub) = hub(dir.path(), Some(0));
        let made = hub
            .schedules
            .create(
                NewSchedule {
                    label: "nightly".into(),
                    prompt: "check the fleet".into(),
                    delay_secs: 3600,
                    interval_secs: None,
                    reply_chat_id: None,
                    created_by: "test".into(),
                    level: AdminLevel::Operator,
                },
                1_000,
            )
            .unwrap();
        assert_eq!(hub.schedules.list().len(), 1);
        assert_eq!(hub.schedules.list()[0].id, made.id);
        assert!(hub.schedules.cancel(&made.id).unwrap());
        assert!(!hub.schedules.cancel(&made.id).unwrap());
        assert!(hub.schedules.list().is_empty());
    }
}

/// `GET /api/main/stream`: the redacted Main Agent events (operator and up).
pub(super) async fn handle_main_sse<W: AsyncWrite + Unpin>(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
    writer: &mut W,
) {
    let identity = match authorize_sse(app, req, peer) {
        Ok(i) => i,
        Err(resp) => {
            let _ = resp.write_to(writer).await;
            return;
        }
    };
    let Some(hub): Option<Arc<MainAgentHub>> = app.core.fleet.main_hub() else {
        let _ = HttpResponse::error_json(503, "the Main Agent is not running")
            .write_to(writer)
            .await;
        return;
    };
    let since = req
        .header("last-event-id")
        .and_then(|s| s.trim().parse::<u64>().ok());
    let (backlog, mut rx) = hub.subscribe(since);
    if write_sse_headers(writer).await.is_err() {
        return;
    }
    for ev in &backlog {
        if write_event(writer, ev).await.is_err() {
            return;
        }
    }
    let start = tokio::time::Instant::now() + SSE_KEEPALIVE_INTERVAL;
    let mut ping = tokio::time::interval_at(start, SSE_KEEPALIVE_INTERVAL);
    let mut revalidate = tokio::time::interval(SSE_REVALIDATE_INTERVAL);
    loop {
        tokio::select! {
            _ = revalidate.tick() => {
                if !app.auth.identity_still_valid_without_touch(&identity) {
                    break;
                }
            }
            event = rx.recv() => match event {
                Ok(ev) => {
                    if !app.auth.identity_still_valid_without_touch(&identity)
                        || write_event(writer, &ev).await.is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            },
            _ = ping.tick() => {
                if writer.write_all(b": ping\n\n").await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}
