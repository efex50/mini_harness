//! HTTP handlers for the RMM routes (R7, R8, R10, R11, F20, F22) and the R10 scope gate.

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::admin::api::{AdminAppState, build_session_cookie, query_param};
use crate::admin::auth::{AdminIdentity, AdminPrincipal, SSO_TOKEN_ID_PREFIX};
use crate::admin::groups::GroupBinding;
use crate::admin::http::{HttpRequest, HttpResponse};
use crate::admin::oidc;
use crate::admin::rbac::{self, ScopeRule, required_level, scope_role, scope_rule};
use crate::fleet::audit::AuditActor;
use crate::fleet::inventory::inventory_csv;
use crate::fleet::proto::Selector;
use crate::fleet::scheduler::DeploymentJob;
use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::fleet::usage::{Counters, GroupBy};
use crate::fleet::webhooks::WebhookInput;

const OIDC_STATE_COOKIE: &str = "mh_oidc_state";

// ---------------------------------------------------------------- R10 scope

/// Bindings and subjects of a group-bound caller; `None` for unrestricted principals.
fn scoped(
    app: &AdminAppState,
    identity: &AdminIdentity,
) -> Option<(Vec<GroupBinding>, Vec<String>)> {
    let bindings = app.core.fleet.rmm.groups.list();
    if bindings.is_empty() {
        return None;
    }
    let subjects = app.auth.subjects(identity);
    let bound = rbac::bindings_for(&bindings, &subjects).next().is_some();
    bound.then_some((bindings, subjects))
}

/// The caller's level on one worker: token level capped by the matching bindings.
fn level_on(
    app: &AdminAppState,
    scope: &(Vec<GroupBinding>, Vec<String>),
    identity: &AdminIdentity,
    worker_id: &str,
) -> Option<AdminLevel> {
    // Only server-side admin tags count; worker-reported tags never grant scope.
    let tags = app.core.inventory.get(worker_id)?.extra_tags;
    scope_role(&scope.0, &scope.1, &tags).map(|r| r.min(identity.principal.level))
}

/// Workers the caller may act on at `needed`; `None` = no restriction.
pub(super) fn allowed_workers(
    app: &AdminAppState,
    identity: &AdminIdentity,
    needed: AdminLevel,
) -> Option<HashSet<String>> {
    let scope = scoped(app, identity)?;
    Some(
        app.core
            .inventory
            .list()
            .into_iter()
            .filter(|r| {
                scope_role(&scope.0, &scope.1, &r.extra_tags)
                    .is_some_and(|role| role.min(identity.principal.level) >= needed)
            })
            .map(|r| r.id)
            .collect(),
    )
}

/// Enforces group scope. For per-worker routes the returned identity's level is capped to the
/// binding role, so the handlers' own admin checks apply to it too.
pub(super) fn scope_gate(
    app: &AdminAppState,
    req: &HttpRequest,
    mut identity: AdminIdentity,
) -> Result<AdminIdentity, HttpResponse> {
    let Some(scope) = scoped(app, &identity) else {
        return Ok(identity);
    };
    let needed = required_level(&req.method, &req.path);
    let denied = || {
        HttpResponse::error_json(
            403,
            "outside your group scope (ask an admin to adjust /api/groups)",
        )
    };
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    let field = |k: &str| body.get(k).and_then(Value::as_str);
    let level = |id: &str| level_on(app, &scope, &identity, id).filter(|l| *l >= needed);
    let capped = match scope_rule(&req.method, &req.path) {
        ScopeRule::Open | ScopeRule::Filtered => None,
        ScopeRule::Worker(id) => Some(level(id).ok_or_else(denied)?),
        ScopeRule::BodyWorker(key) => Some(field(key).and_then(level).ok_or_else(denied)?),
        ScopeRule::CopyBoth => {
            let src = field("src_worker").and_then(level).ok_or_else(denied)?;
            let dst = field("dst_worker").and_then(level).ok_or_else(denied)?;
            Some(src.min(dst))
        }
        ScopeRule::Bulk(id) => {
            let workers = app.bulk.workers_of(id).ok_or_else(denied)?;
            if !workers.iter().all(|w| level(w).is_some()) {
                return Err(denied());
            }
            None
        }
        ScopeRule::Deny => return Err(denied()),
    };
    if let Some(level) = capped {
        identity.principal.level = level;
    }
    Ok(identity)
}

/// Anti-escalation for `PATCH /api/workers/:id` tag changes by a scoped caller.
pub(super) fn may_change_tags(
    app: &AdminAppState,
    identity: &AdminIdentity,
    worker_id: &str,
    new_extra_tags: Option<&[String]>,
) -> bool {
    let Some((bindings, subjects)) = scoped(app, identity) else {
        return true;
    };
    let Some(rec) = app.core.inventory.get(worker_id) else {
        return false;
    };
    let new = new_extra_tags.map_or_else(
        || rec.extra_tags.clone(),
        |t| t.iter().map(|s| s.trim().to_string()).collect(),
    );
    rbac::may_retag(&bindings, &subjects, &rec.extra_tags, &new)
}

// ---------------------------------------------------------------- handlers

fn parse<T: serde::de::DeserializeOwned>(req: &HttpRequest) -> Result<T, HttpResponse> {
    serde_json::from_slice(&req.body)
        .map_err(|e| HttpResponse::error_json(400, &format!("invalid JSON body: {e}")))
}

fn inventory(app: &AdminAppState, req: &HttpRequest, identity: &AdminIdentity) -> HttpResponse {
    let query = req.query.as_deref();
    let selector = match query_param(query, "selector").filter(|s| !s.is_empty()) {
        Some(raw) => match Selector::parse(&raw) {
            Ok(s) => Some(s),
            Err(err) => return HttpResponse::error_json(400, &err.to_string()),
        },
        None => None,
    };
    let allowed = allowed_workers(app, identity, AdminLevel::Viewer);
    let mut docs = app.core.fleet.rmm.details.all();
    let rows: Vec<_> = app
        .core
        .list_workers()
        .into_iter()
        .filter(|w| allowed.as_ref().is_none_or(|a| a.contains(&w.id)))
        .filter(|w| {
            selector
                .as_ref()
                .is_none_or(|s| selector_matches(s, &w.id, &w.tags))
        })
        .filter_map(|w| docs.remove(&w.id).map(|d| (w.id, d)))
        .collect();
    match query_param(query, "format").as_deref() {
        None | Some("json") => {
            let list: Vec<Value> = rows
                .into_iter()
                .map(|(id, inv)| json!({ "worker_id": id, "inventory": inv }))
                .collect();
            HttpResponse::json(200, &json!({ "inventory": list }))
        }
        Some("csv") => {
            let software = query_param(query, "view").as_deref() == Some("software");
            HttpResponse::new(200)
                .header("Content-Type", "text/csv; charset=utf-8")
                .header(
                    "Content-Disposition",
                    "attachment; filename=\"inventory.csv\"",
                )
                .body(inventory_csv(&rows, software).into_bytes())
        }
        Some(_) => HttpResponse::error_json(400, "format must be json or csv"),
    }
}

fn selector_matches(selector: &Selector, id: &str, tags: &[String]) -> bool {
    match selector {
        Selector::All => true,
        Selector::Tag(tag) => tags.contains(tag),
        Selector::Id(want) => want == id,
        Selector::Any(items) => items.iter().any(|s| selector_matches(s, id, tags)),
    }
}

/// Account quota/usage for the `/api/usage` view. Never fails: an unavailable store, a failed
/// report or a non-serializable result all degrade to `null`. The report type is not assumed:
/// it is converted with `serde_json::to_value`.
async fn accounts_usage() -> Value {
    match harness_agent::accounts::AccountStore::open_default() {
        Ok(store) => {
            let report = harness_agent::accounts::usage_report(&store, None)
                .await
                .unwrap_or_default();
            serde_json::to_value(report).unwrap_or_default()
        }
        Err(_) => Value::Null,
    }
}

async fn usage(app: &AdminAppState, req: &HttpRequest, identity: &AdminIdentity) -> HttpResponse {
    let query = req.query.as_deref();
    let group = match query_param(query, "group_by").as_deref() {
        None | Some("worker") => GroupBy::Worker,
        Some("token") => GroupBy::Token,
        Some(_) => return HttpResponse::error_json(400, "group_by must be worker or token"),
    };
    let allowed = allowed_workers(app, identity, AdminLevel::Viewer);
    // Account usage is fleet-wide, so it is attached only for unscoped Admin identities.
    let unscoped_admin = allowed.is_none() && identity.principal.level == AdminLevel::Admin;
    if allowed.is_some() && group == GroupBy::Token {
        return HttpResponse::error_json(403, "per-token usage is not available to scoped roles");
    }
    let num = |k: &str| query_param(query, k).and_then(|v| v.parse::<u64>().ok());
    let from = num("from").unwrap_or(0);
    let to = num("to").unwrap_or(u64::MAX);
    let mut rows = app.core.fleet.rmm.usage.query(group, from, to);
    if let Some(allowed) = allowed {
        rows.retain(|r| allowed.contains(&r.id));
    }
    let mut total = Counters::default();
    let mut by_hour: BTreeMap<u64, Counters> = BTreeMap::new();
    for row in &rows {
        total.add(&row.total);
        for &(hour, ref counters) in &row.buckets {
            by_hour.entry(hour).or_default().add(counters);
        }
    }
    let timeline: Vec<(u64, Counters)> = by_hour.into_iter().collect();
    let group_by = match group {
        GroupBy::Worker => "worker",
        GroupBy::Token => "token",
    };
    let (rpm, burst) = app.rate_limiter.summary();
    let mut body = json!({
        "usage": rows,
        "total": total,
        "timeline": timeline,
        "group_by": group_by,
        "from": from,
        "to": to,
        "row_count": rows.len(),
        "rate_limit": {
            "rpm": rpm,
            "burst": burst,
        },
    });
    if unscoped_admin {
        body["accounts"] = accounts_usage().await;
    }
    HttpResponse::json(200, &body)
}

#[derive(Deserialize)]
struct DeviceOwnerBody {
    worker_id: String,
    #[serde(default)]
    user_sub: String,
}

/// Routes owned by this module; `None` when `req` is not one of them.
pub(super) async fn dispatch(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
) -> Option<HttpResponse> {
    let rest = req.path.strip_prefix("/api/")?;
    let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    let rmm = &app.core.fleet.rmm;
    let not_found = |what: &str| HttpResponse::error_json(404, &format!("{what} not found"));
    let deleted = |removed: bool, what: &str| {
        if removed {
            HttpResponse::json(200, &json!({ "ok": true }))
        } else {
            not_found(what)
        }
    };
    let resp = match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["inventory"]) => inventory(app, req, identity),
        ("POST", ["workers", id, "inventory"]) => match app.core.collect_inventory(id).await {
            Ok(changed) => HttpResponse::json(
                200,
                &json!({ "changed": changed, "inventory": rmm.details.get(id) }),
            ),
            Err((status, msg)) => HttpResponse::error_json(status, &msg),
        },
        ("GET", ["usage"]) => usage(app, req, identity).await,
        ("GET", ["jobs"]) => HttpResponse::json(200, &json!({ "jobs": rmm.jobs.list() })),
        ("POST", ["jobs"]) => match parse::<DeploymentJob>(req) {
            Ok(job) => {
                match rmm
                    .jobs
                    .create(job, &identity.principal.token_id, now_unix())
                {
                    Ok((record, created)) => {
                        app.core.run_due_jobs(now_unix());
                        HttpResponse::json(
                            if created { 201 } else { 200 },
                            &json!({ "job": record, "created": created }),
                        )
                    }
                    Err(msg) => HttpResponse::error_json(400, &msg),
                }
            }
            Err(resp) => resp,
        },
        ("DELETE", ["jobs", id]) => deleted(rmm.jobs.delete(id), "job"),
        ("GET", ["groups"]) => HttpResponse::json(200, &json!({ "groups": rmm.groups.list() })),
        ("POST", ["groups"]) => match parse::<GroupBinding>(req) {
            // Binding yourself would scope you out of this very endpoint.
            Ok(binding) if app.auth.subjects(identity).contains(&binding.subject) => {
                HttpResponse::error_json(400, "refusing to scope your own account")
            }
            Ok(binding) => match rmm.groups.add(binding) {
                Ok(b) => HttpResponse::json(201, &json!({ "group": b })),
                Err(msg) => HttpResponse::error_json(400, &msg),
            },
            Err(resp) => resp,
        },
        ("DELETE", ["groups", id]) => deleted(rmm.groups.remove(id), "group binding"),
        ("GET", ["webhooks"]) => {
            let hooks: Vec<Value> = rmm
                .webhooks
                .list()
                .iter()
                .map(|h| h.public_view())
                .collect();
            HttpResponse::json(
                200,
                &json!({ "webhooks": hooks, "dead_letters": rmm.webhooks.dead_letters() }),
            )
        }
        ("POST", ["webhooks"]) => match parse::<WebhookInput>(req) {
            Ok(input) => match rmm.webhooks.add(input).await {
                // The signing secret is shown only here.
                Ok(hook) => HttpResponse::json(
                    201,
                    &json!({ "webhook": hook.public_view(), "secret": hook.secret }),
                ),
                Err(msg) => HttpResponse::error_json(400, &msg),
            },
            Err(resp) => resp,
        },
        ("DELETE", ["webhooks", id]) => deleted(rmm.webhooks.remove(id), "webhook"),
        ("GET", ["device-owners"]) => {
            let mut owners = rmm.device_owners.list();
            if let Some(allowed) = allowed_workers(app, identity, AdminLevel::Viewer) {
                owners.retain(|o| allowed.contains(&o.worker_id));
            }
            HttpResponse::json(200, &json!({ "device_owners": owners }))
        }
        ("POST", ["device-owners"]) => match parse::<DeviceOwnerBody>(req) {
            Ok(body) if body.user_sub.len() > 256 => {
                HttpResponse::error_json(400, "user_sub is too long")
            }
            Ok(body) if app.core.inventory.get(&body.worker_id).is_none() => not_found("worker"),
            Ok(body) => {
                rmm.device_owners
                    .set_manual(&body.worker_id, body.user_sub.trim(), now_unix());
                HttpResponse::json(200, &json!({ "ok": true }))
            }
            Err(resp) => resp,
        },
        _ => return None,
    };
    Some(resp)
}

// ---------------------------------------------------------------- R11 SSO routes

fn state_cookie(value: &str, max_age: u32, tls: bool) -> String {
    // Lax: the callback is a top-level navigation coming from the identity provider.
    let secure = if tls { "; Secure" } else { "" };
    format!(
        "{OIDC_STATE_COOKIE}={value}; HttpOnly; SameSite=Lax; Path=/auth/oidc; Max-Age={max_age}{secure}"
    )
}

fn cookie_value<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers_all("cookie")
        .into_iter()
        .flat_map(|h| h.split(';'))
        .find_map(|part| part.trim().strip_prefix(name)?.strip_prefix('='))
}

async fn discovery(app: &AdminAppState, cfg: &oidc::OidcConfig) -> Result<oidc::Discovery, String> {
    app.core
        .fleet
        .rmm
        .oidc_discovery
        .get_or_try_init(|| oidc::discover(cfg))
        .await
        .cloned()
}

pub(super) async fn oidc_login(app: &AdminAppState) -> HttpResponse {
    let rmm = &app.core.fleet.rmm;
    let Some(cfg) = &rmm.oidc else {
        return HttpResponse::error_json(404, "SSO is not configured (add oidc.json)");
    };
    let endpoint = match discovery(app, cfg).await {
        Ok(d) => d.authorization_endpoint,
        Err(msg) => return HttpResponse::error_json(502, &msg),
    };
    match rmm.oidc_flows.begin(cfg, &endpoint, now_unix()) {
        Ok((state, url)) => HttpResponse::new(302)
            .header("Location", url)
            .header("Set-Cookie", state_cookie(&state, 600, app.tls_enabled)),
        Err(err) => HttpResponse::error_json(500, &format!("{err:#}")),
    }
}

async fn finish_login(app: &AdminAppState, req: &HttpRequest) -> Result<oidc::OidcUser, String> {
    let rmm = &app.core.fleet.rmm;
    let cfg = rmm.oidc.as_ref().ok_or("SSO is not configured")?;
    let query = req.query.as_deref();
    let state = query_param(query, "state").unwrap_or_default();
    let code = query_param(query, "code").ok_or("identity provider returned no code")?;
    let cookie = cookie_value(req, OIDC_STATE_COOKIE).unwrap_or_default();
    let flow = rmm
        .oidc_flows
        .take(&state, cookie, now_unix())
        .ok_or("login attempt expired or does not belong to this browser; try again")?;
    let endpoints = discovery(app, cfg).await?;
    let id_token =
        oidc::exchange_code(cfg, &endpoints.token_endpoint, &code, &flow.verifier).await?;
    oidc::validate_claims(cfg, &id_token, &flow.nonce, now_unix())
}

pub(super) async fn oidc_callback(
    app: &AdminAppState,
    req: &HttpRequest,
    peer: SocketAddr,
) -> HttpResponse {
    if app.core.fleet.rmm.oidc.is_none() {
        return HttpResponse::error_json(404, "SSO is not configured (add oidc.json)");
    }
    let actor = AuditActor::new("admin_sso").peer(peer);
    let result = match finish_login(app, req).await {
        Ok(user) => {
            let principal = AdminPrincipal {
                level: user.level,
                token_id: format!("{SSO_TOKEN_ID_PREFIX}{}", user.sub),
                token_name: user.upn.clone(),
            };
            app.auth
                .sso_login(principal, user.groups.clone())
                .map(|sid| (sid, user))
                .map_err(|e| format!("{e:#}"))
        }
        Err(msg) => Err(msg),
    };
    match result {
        Ok((sid, user)) => {
            app.core
                .fleet
                .rmm
                .device_owners
                .note_user(&user.sub, &user.upn);
            app.core.audit.ok(
                "admin.sso_login",
                actor,
                Some(user.upn),
                json!({ "sub": user.sub, "level": user.level.as_str() }),
            );
            // A same-site page load so the SameSite=Strict session cookie is sent.
            let page = "<!doctype html><meta http-equiv=\"refresh\" content=\"0;url=/\">\
                        <a href=\"/\">Continue</a>";
            HttpResponse::html(200, page)
                .header("Set-Cookie", build_session_cookie(&sid, app.tls_enabled))
                .header("Set-Cookie", state_cookie("", 0, app.tls_enabled))
        }
        Err(msg) => {
            app.core.audit.denied_coalesced(
                "admin.sso_login",
                actor,
                peer.ip(),
                json!({ "reason": msg }),
                "SSO login failed".to_string(),
            );
            HttpResponse::error_json(401, &msg)
        }
    }
}

pub(super) fn has_sso(app: &AdminAppState) -> bool {
    app.core.fleet.rmm.oidc.is_some()
}
