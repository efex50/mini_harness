//! HTTP handlers for provisioning, projects and the server Main Agent.

use std::net::SocketAddr;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::admin::agent::ApproveOutcome;
use crate::admin::api::{
    AdminAppState, SSE_KEEPALIVE_INTERVAL, SSE_REVALIDATE_INTERVAL, authorize_sse,
};
use crate::admin::auth::{AdminIdentity, AuthKind};
use crate::admin::http::{HttpRequest, HttpResponse, write_sse_headers};
use crate::fleet::audit::AuditActor;
use crate::main_agent::skills::SkillDir;
use crate::main_agent::{MainAgentHub, MainEvent, PromptError};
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
            Ok(spec) => reply(200, registry.update(id, spec)),
            Err(resp) => resp,
        },
        ("DELETE", [id]) => reply(
            200,
            registry.delete(id).map(|()| json!({ "deleted": true })),
        ),
        _ => not_found(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PromptBody {
    text: String,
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
            match hub
                .prompt(&body.text, identity.principal.clone(), "web")
                .await
            {
                Ok(()) => HttpResponse::json(202, &json!({ "accepted": true })),
                Err(e @ PromptError::Busy) => HttpResponse::error_json(409, &e.to_string()),
                Err(PromptError::Invalid(msg)) => HttpResponse::error_json(400, &msg),
            }
        }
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

async fn write_event<W: AsyncWrite + Unpin>(writer: &mut W, ev: &MainEvent) -> std::io::Result<()> {
    let data = serde_json::to_string(ev).unwrap_or_default();
    writer
        .write_all(format!("id: {}\ndata: {data}\n\n", ev.id).as_bytes())
        .await?;
    writer.flush().await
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
