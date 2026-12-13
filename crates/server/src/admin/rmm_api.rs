//! HTTP handlers for the RMM routes (R7, R8, R10, R11, F20, F22) and the R10 scope gate.

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use harness_core::fleet::redact::redact_secrets;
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
    serde_json::from_slice(&req.body).map_err(|e| {
        HttpResponse::error_json(400, &redact_secrets(&format!("invalid JSON body: {e}")))
    })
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

/// How long a fetched account report is served from memory.
const ACCOUNTS_TTL: Duration = Duration::from_secs(60);
/// Minimum spacing between forced (`?refresh=1`) refetches.
const ACCOUNTS_MIN_REFRESH: Duration = Duration::from_secs(15);

#[derive(Default)]
struct AccountsSlot {
    data: Option<(Instant, Value)>,
    last_forced: Option<Instant>,
}

/// Single-flight TTL cache: every fetch (Claude OAuth, `agy usage`, DeepSeek) happens while the
/// lock is held, so concurrent callers wait for one fetch instead of each starting their own.
#[derive(Default)]
struct AccountsCache {
    slot: tokio::sync::Mutex<AccountsSlot>,
}

impl AccountsCache {
    async fn get<F, Fut>(&self, refresh: bool, fetch: F) -> Value
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Value>,
    {
        self.get_at(Instant::now(), refresh, fetch).await
    }

    async fn get_at<F, Fut>(&self, now: Instant, refresh: bool, fetch: F) -> Value
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Value>,
    {
        let mut slot = self.slot.lock().await;
        let force = refresh
            && slot
                .last_forced
                .is_none_or(|t| now.saturating_duration_since(t) >= ACCOUNTS_MIN_REFRESH);
        if !force
            && let Some((at, value)) = &slot.data
            && now.saturating_duration_since(*at) < ACCOUNTS_TTL
        {
            return value.clone();
        }
        let value = fetch().await;
        if force {
            slot.last_forced = Some(now);
        }
        // A failed fetch (`null`) is not cached so the next call can recover.
        if !value.is_null() {
            slot.data = Some((now, value.clone()));
        }
        value
    }
}

static ACCOUNTS_CACHE: LazyLock<AccountsCache> = LazyLock::new(AccountsCache::default);

/// Drops every `native` key (raw `agy usage` output may carry the account e-mail) and runs all
/// remaining strings through `redact_secrets`.
fn sanitize_accounts(value: &mut Value) {
    match value {
        Value::String(s) => {
            let clean = redact_secrets(s);
            if clean != *s {
                *s = clean;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(sanitize_accounts),
        Value::Object(map) => {
            map.remove("native");
            map.values_mut().for_each(sanitize_accounts);
        }
        _ => {}
    }
}

#[cfg(test)]
tokio::task_local! {
    static TEST_SETTINGS_PATH: Option<std::path::PathBuf>;
    static TEST_ACCOUNTS_DIR: Option<std::path::PathBuf>;
}

fn settings_path() -> std::path::PathBuf {
    #[cfg(test)]
    if let Ok(Some(path)) = TEST_SETTINGS_PATH.try_with(Clone::clone) {
        return path;
    }
    #[cfg(test)]
    {
        static TEST_SANDBOX_DIR: std::sync::OnceLock<tempfile::TempDir> =
            std::sync::OnceLock::new();
        return TEST_SANDBOX_DIR
            .get_or_init(|| tempfile::tempdir().expect("rmm test settings tempdir"))
            .path()
            .join("settings.json");
    }
    #[cfg(not(test))]
    harness_agent::settings::default_settings_path()
}

/// Account quota/usage, sanitized, via the shared cache. Never fails: an unavailable store, a
/// failed report or a non-serializable result all degrade to `null`. The report type is not
/// assumed: it is converted with `serde_json::to_value`.
async fn accounts_usage(refresh: bool) -> Value {
    #[cfg(test)]
    if let Ok(Some(dir)) = TEST_ACCOUNTS_DIR.try_with(Clone::clone) {
        let store = harness_agent::accounts::AccountStore::open(dir);
        let report = harness_agent::accounts::usage_report(&store, None)
            .await
            .unwrap_or_default();
        let mut value = serde_json::to_value(report).unwrap_or_default();
        sanitize_accounts(&mut value);
        return value;
    }
    if cfg!(test) {
        return Value::Null;
    }
    ACCOUNTS_CACHE
        .get(refresh, || async {
            let mut value = match harness_agent::accounts::AccountStore::open_default() {
                Ok(store) => {
                    let report = harness_agent::accounts::usage_report(&store, None)
                        .await
                        .unwrap_or_default();
                    serde_json::to_value(report).unwrap_or_default()
                }
                Err(_) => Value::Null,
            };
            sanitize_accounts(&mut value);
            value
        })
        .await
}

/// `GET /api/accounts[?refresh=1]`: read-only, unscoped Admin only (defence in depth on top of
/// the RBAC table and [`ScopeRule::Deny`]).
async fn accounts(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
) -> HttpResponse {
    if identity.principal.level != AdminLevel::Admin
        || allowed_workers(app, identity, AdminLevel::Viewer).is_some()
    {
        return HttpResponse::error_json(403, "account usage is available to unscoped admins only");
    }
    let refresh = matches!(
        query_param(req.query.as_deref(), "refresh").as_deref(),
        Some("1" | "true")
    );
    let settings = harness_agent::settings::load_settings_from(&settings_path());
    HttpResponse::json(
        200,
        &json!({
            "accounts": accounts_usage(refresh).await,
            "account_strategy": harness_agent::settings::format_account_strategy(settings.account_strategy),
            "account_strategies": harness_agent::settings::ACCOUNT_STRATEGIES,
        }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateAccountStrategyBody {
    strategy: String,
}

async fn update_account_strategy(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    if identity.principal.level != AdminLevel::Admin
        || allowed_workers(app, identity, AdminLevel::Viewer).is_some()
    {
        return HttpResponse::error_json(
            403,
            "account strategy is available to unscoped admins only",
        );
    }
    let body = match parse::<UpdateAccountStrategyBody>(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let mut probe = harness_agent::settings::HarnessSettings::default();
    if let Err(err) =
        harness_agent::settings::apply_account_strategy_setting(&mut probe, &body.strategy)
    {
        return HttpResponse::error_json(400, &redact_secrets(&err.to_string()));
    }
    let path = settings_path();
    let strategy = match harness_agent::settings::save_account_strategy_to(&path, &body.strategy) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("[accounts] failed to save settings: {err:#}");
            return HttpResponse::error_json(500, "failed to save settings");
        }
    };
    let formatted = harness_agent::settings::format_account_strategy(strategy);
    app.core.audit.ok(
        "accounts.strategy.updated",
        actor.clone(),
        Some(formatted.to_string()),
        json!({ "strategy": formatted }),
    );
    HttpResponse::json(200, &json!({ "account_strategy": formatted }))
}

/// Configurable role names for `role_candidates.json` (Main Agent + subagent roles, excludes `custom`).
pub(crate) const CONFIGURABLE_ROLES: &[&str] =
    harness_agent::settings::CONFIGURABLE_ROLE_CANDIDATES;

/// Resolves the server's Main Agent `role_candidates.json` path (consistent with `remote.rs`).
///
/// Returns `None` in unit tests unless the fleet has an explicit `token_store_path` (so unit tests
/// never read or write the host `~/.config/mini_harness/.../role_candidates.json`).
pub(crate) fn server_role_candidates_path(
    fleet: &crate::fleet::server::FleetState,
) -> Option<std::path::PathBuf> {
    #[cfg(not(test))]
    if let Some(override_path) = std::env::var_os(harness_core::paths::ROLE_CANDIDATES_PATH_ENV)
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
    {
        return Some(override_path);
    }
    if let Some(dir) =
        crate::fleet::store_util::sibling(fleet.cfg.token_store_path.as_deref(), "main_agent")
    {
        return Some(dir.join(harness_core::paths::ROLE_CANDIDATES_FILE));
    }
    if cfg!(test) {
        None
    } else {
        Some(harness_agent::settings::default_role_candidates_path())
    }
}

fn role_candidates_account_store() -> Option<harness_agent::accounts::AccountStore> {
    #[cfg(test)]
    if let Ok(Some(dir)) = TEST_ACCOUNTS_DIR.try_with(Clone::clone) {
        return Some(harness_agent::accounts::AccountStore::open(dir));
    }
    if cfg!(test) {
        None
    } else {
        harness_agent::accounts::AccountStore::open_default().ok()
    }
}

fn role_candidates_json(
    app: &AdminAppState,
    settings: &harness_agent::settings::HarnessSettings,
) -> Value {
    let loaded = if let Some(ref explicit_path) = app.role_candidates_path {
        harness_agent::settings::load_role_candidates_from(Some(explicit_path), settings)
    } else {
        let rc_path = server_role_candidates_path(&app.core.fleet);
        if cfg!(test) {
            harness_agent::settings::load_role_candidates_from(rc_path.as_deref(), settings)
        } else {
            harness_agent::settings::load_effective_role_candidates_with_override(
                rc_path.as_deref(),
                settings,
            )
        }
    };
    let store = role_candidates_account_store();
    let mut candidates = BTreeMap::new();
    let mut ranked = BTreeMap::new();
    for &role in CONFIGURABLE_ROLES {
        let entries = loaded.map.get(role).cloned().unwrap_or_default();
        candidates.insert(role.to_string(), entries);
        let ranked_rows =
            harness_agent::tools::roles::role_candidates_for_with_source(role, settings, &loaded)
                .map(|pool| {
                    harness_agent::tools::roles::rank_role_candidates(
                        &pool,
                        |backend, model, acct| {
                            harness_agent::tools::roles::candidate_eval_in_store(
                                store.as_ref(),
                                settings,
                                backend,
                                model,
                                acct,
                            )
                        },
                    )
                })
                .unwrap_or_default();
        ranked.insert(role.to_string(), ranked_rows);
    }
    json!({
        "roles": CONFIGURABLE_ROLES,
        "candidates": candidates,
        "ranked": ranked,
        "source": loaded.source.short_label(),
        "source_label": loaded.source.label(),
        "warning": loaded.warning,
        "suggest_migration": loaded.should_suggest_migration(settings),
    })
}

fn get_role_candidates(app: &AdminAppState, identity: &AdminIdentity) -> HttpResponse {
    if identity.principal.level != AdminLevel::Admin
        || allowed_workers(app, identity, AdminLevel::Viewer).is_some()
    {
        return HttpResponse::error_json(
            403,
            "role candidates are available to unscoped admins only",
        );
    }
    let settings = harness_agent::settings::load_settings_from(&settings_path());
    HttpResponse::json(200, &role_candidates_json(app, &settings))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRoleCandidatesBody {
    candidates: BTreeMap<String, Vec<String>>,
}

fn update_role_candidates(
    app: &AdminAppState,
    req: &HttpRequest,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> HttpResponse {
    if identity.principal.level != AdminLevel::Admin
        || allowed_workers(app, identity, AdminLevel::Viewer).is_some()
    {
        return HttpResponse::error_json(
            403,
            "role candidates are available to unscoped admins only",
        );
    }
    let body = match parse::<UpdateRoleCandidatesBody>(req) {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    let mut normalized: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (raw_role, entries) in body.candidates {
        let role = raw_role.trim().to_ascii_lowercase();
        if !CONFIGURABLE_ROLES.contains(&role.as_str()) {
            return HttpResponse::error_json(
                400,
                &redact_secrets(&format!(
                    "unknown or non-configurable role `{raw_role}` (expected one of: {})",
                    CONFIGURABLE_ROLES.join(", ")
                )),
            );
        }
        if entries.len() > 32 {
            return HttpResponse::error_json(
                400,
                &format!("role `{role}` exceeds maximum of 32 candidates"),
            );
        }
        let mut clean = Vec::new();
        for raw_entry in entries {
            let trimmed = raw_entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Err(err) = harness_agent::tools::roles::parse_role_candidate(trimmed) {
                return HttpResponse::error_json(
                    400,
                    &redact_secrets(&format!(
                        "invalid candidate `{trimmed}` for role `{role}`: {err:#}"
                    )),
                );
            }
            if !clean
                .iter()
                .any(|e: &String| e.eq_ignore_ascii_case(trimmed))
            {
                clean.push(trimmed.to_string());
            }
        }
        if !clean.is_empty() {
            normalized.insert(role, clean);
        }
    }

    let Some(path) = app
        .role_candidates_path
        .clone()
        .or_else(|| server_role_candidates_path(&app.core.fleet))
    else {
        return HttpResponse::error_json(500, "role candidates path is not configured");
    };
    if let Err(err) = harness_agent::settings::save_role_candidates_to(&path, &normalized) {
        eprintln!("[roles] failed to save role_candidates.json: {err:#}");
        return HttpResponse::error_json(500, "failed to save role candidates");
    }

    let summary: BTreeMap<String, usize> = normalized
        .iter()
        .map(|(k, v)| (k.clone(), v.len()))
        .collect();
    app.core.audit.ok(
        "roles.candidates.updated",
        actor.clone(),
        None,
        json!({ "counts": summary }),
    );
    let settings = harness_agent::settings::load_settings_from(&settings_path());
    HttpResponse::json(200, &role_candidates_json(app, &settings))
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
        body["accounts"] = accounts_usage(false).await;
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
    actor: &AuditActor,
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
        ("GET", ["accounts"]) => accounts(app, req, identity).await,
        ("PATCH", ["accounts", "strategy"]) => {
            update_account_strategy(app, req, identity, actor).await
        }
        ("GET", ["roles"]) => get_role_candidates(app, identity),
        ("PUT", ["roles"]) => update_role_candidates(app, req, identity, actor),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn sanitize_accounts_drops_native_and_redacts_strings() {
        let mut v = json!([{
            "name": "work",
            "native": { "raw": "me@example.com 40% left" },
            "provider_label": "token mht_0123456789abcdef done",
            "quotas": [{ "label": "5h", "detail": "gh ghp_0123456789abcdef", "native": "x" }],
        }]);
        sanitize_accounts(&mut v);
        let text = v.to_string();
        assert!(!text.contains("native"), "{text}");
        assert!(!text.contains("me@example.com"), "{text}");
        assert!(!text.contains("mht_0123456789abcdef"), "{text}");
        assert!(!text.contains("ghp_0123456789abcdef"), "{text}");
        assert_eq!(v[0]["name"], "work");
        assert_eq!(v[0]["quotas"][0]["label"], "5h");
    }

    #[tokio::test]
    async fn accounts_cache_serves_ttl_and_throttles_refresh() {
        let cache = AccountsCache::default();
        let calls = AtomicUsize::new(0);
        let fetch = || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            async move { json!({ "n": n }) }
        };
        let t0 = Instant::now();

        assert_eq!(cache.get_at(t0, false, fetch).await["n"], 1);
        // Within the TTL: served from the cache.
        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(cache.get_at(t1, false, fetch).await["n"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The first forced refresh refetches...
        assert_eq!(cache.get_at(t1, true, fetch).await["n"], 2);
        // ...but another one within 15 s is answered from the cache.
        let t2 = t1 + Duration::from_secs(10);
        assert_eq!(cache.get_at(t2, true, fetch).await["n"], 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // After 15 s a forced refresh is allowed again.
        let t3 = t1 + Duration::from_secs(16);
        assert_eq!(cache.get_at(t3, true, fetch).await["n"], 3);

        // TTL expiry refetches without `refresh`.
        let t4 = t3 + ACCOUNTS_TTL + Duration::from_secs(1);
        assert_eq!(cache.get_at(t4, false, fetch).await["n"], 4);
    }

    #[tokio::test]
    async fn accounts_cache_is_single_flight_and_skips_null() {
        let cache = Arc::new(AccountsCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let (cache, calls) = (cache.clone(), calls.clone());
            tasks.push(tokio::spawn(async move {
                cache
                    .get(false, || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        async {
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            json!([])
                        }
                    })
                    .await
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap(), json!([]));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A failed fetch is not cached.
        let failing = AccountsCache::default();
        assert_eq!(
            failing.get(false, || async { Value::Null }).await,
            Value::Null
        );
        assert_eq!(
            failing.get(false, || async { json!([1]) }).await,
            json!([1])
        );
    }

    fn bearer_identity(level: AdminLevel, name: &str) -> AdminIdentity {
        use crate::admin::auth::{AdminPrincipal, AuthKind};
        AdminIdentity {
            kind: AuthKind::Bearer,
            principal: AdminPrincipal {
                level,
                token_id: format!("tk_{name}"),
                token_name: name.to_string(),
            },
        }
    }

    #[tokio::test]
    async fn accounts_get_and_patch_strategy_preserve_keys_emit_audit_and_reject_bad_inputs() {
        use crate::admin::api::{test_app, test_req};
        use crate::fleet::audit::AuditQuery;

        let dir = tempfile::tempdir().unwrap();
        let settings_file = dir.path().join("settings.json");
        let accounts_dir = dir.path().join("accounts");
        std::fs::create_dir_all(&accounts_dir).unwrap();
        std::fs::write(
            &settings_file,
            r#"{"compact_model":"haiku","show_thoughts":true,"design":{"panels":{}}}"#,
        )
        .unwrap();

        let app = test_app();
        let admin = bearer_identity(AdminLevel::Admin, "root");
        let actor = AuditActor::new("admin_bearer")
            .token(&admin.principal.token_id, &admin.principal.token_name)
            .admin_level(admin.principal.level.as_str());

        TEST_SETTINGS_PATH
            .scope(
                Some(settings_file.clone()),
                TEST_ACCOUNTS_DIR.scope(Some(accounts_dir), async {
                    let resp = dispatch(
                        &app,
                        &test_req("GET", "/api/accounts", Value::Null),
                        &admin,
                        &actor,
                    )
                    .await
                    .unwrap();
                    assert_eq!(resp.status, 200);
                    let body: Value = serde_json::from_slice(&resp.body).unwrap();
                    // `cache_robin` is the default strategy.
                    assert_eq!(body["account_strategy"], "cache_robin");
                    assert_eq!(
                        body["account_strategies"],
                        json!([
                            "failover",
                            "least_loaded",
                            "round_robin",
                            "highest_quota",
                            "cache_robin"
                        ])
                    );

                    // Reject unknown JSON fields (`#[serde(deny_unknown_fields)]`).
                    let unknown = dispatch(
                        &app,
                        &test_req(
                            "PATCH",
                            "/api/accounts/strategy",
                            json!({ "strategy": "cache_robin", "extra": 1 }),
                        ),
                        &admin,
                        &actor,
                    )
                    .await
                    .unwrap();
                    assert_eq!(unknown.status, 400);

                    // Reject invalid strategy and redact secrets from error text.
                    let bad = dispatch(
                        &app,
                        &test_req(
                            "PATCH",
                            "/api/accounts/strategy",
                            json!({ "strategy": "mht_0123456789abcdef" }),
                        ),
                        &admin,
                        &actor,
                    )
                    .await
                    .unwrap();
                    assert_eq!(bad.status, 400);
                    let bad_text = String::from_utf8(bad.body).unwrap();
                    assert!(!bad_text.contains("mht_0123456789abcdef"), "{bad_text}");

                    // Accept canonical `cache_robin` and `sticky_robin` alias -> `cache_robin`.
                    for input in ["cache_robin", "sticky_robin"] {
                        let ok = dispatch(
                            &app,
                            &test_req(
                                "PATCH",
                                "/api/accounts/strategy",
                                json!({ "strategy": input }),
                            ),
                            &admin,
                            &actor,
                        )
                        .await
                        .unwrap();
                        assert_eq!(ok.status, 200, "{input}");
                        let ok_body: Value = serde_json::from_slice(&ok.body).unwrap();
                        assert_eq!(ok_body["account_strategy"], "cache_robin");
                    }

                    let after = dispatch(
                        &app,
                        &test_req("GET", "/api/accounts", Value::Null),
                        &admin,
                        &actor,
                    )
                    .await
                    .unwrap();
                    assert_eq!(after.status, 200);
                    let after_body: Value = serde_json::from_slice(&after.body).unwrap();
                    assert_eq!(after_body["account_strategy"], "cache_robin");
                }),
            )
            .await;

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_file).unwrap()).unwrap();
        assert_eq!(saved["account_strategy"], "cache_robin");
        assert_eq!(saved["compact_model"], "haiku");
        assert_eq!(saved["show_thoughts"], true);
        assert_eq!(saved["design"], json!({"panels": {}}));

        let audits = app.core.audit.recent(&AuditQuery::default());
        let updated: Vec<_> = audits
            .iter()
            .filter(|r| r.action == "accounts.strategy.updated")
            .collect();
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[0].target.as_deref(), Some("cache_robin"));
    }

    #[tokio::test]
    async fn accounts_routes_deny_non_admin_and_scoped_callers() {
        use crate::admin::api::{test_app, test_req};

        let dir = tempfile::tempdir().unwrap();
        let settings_file = dir.path().join("settings.json");
        let accounts_dir = dir.path().join("accounts");
        std::fs::create_dir_all(&accounts_dir).unwrap();

        let app = test_app();
        app.core
            .fleet
            .rmm
            .groups
            .add(GroupBinding {
                id: "g-scoped".into(),
                subject: "token:scoped-adm".into(),
                role: AdminLevel::Admin,
                scope_tags: vec!["dept:finance".into()],
            })
            .unwrap();

        let viewer = bearer_identity(AdminLevel::Viewer, "viewer");
        let operator = bearer_identity(AdminLevel::Operator, "operator");
        let scoped_admin = bearer_identity(AdminLevel::Admin, "scoped-adm");

        TEST_SETTINGS_PATH
            .scope(
                Some(settings_file.clone()),
                TEST_ACCOUNTS_DIR.scope(Some(accounts_dir), async {
                    for caller in [&viewer, &operator, &scoped_admin] {
                        let actor = AuditActor::new("admin_bearer")
                            .token(&caller.principal.token_id, &caller.principal.token_name)
                            .admin_level(caller.principal.level.as_str());
                        for req in [
                            test_req("GET", "/api/accounts", Value::Null),
                            test_req(
                                "PATCH",
                                "/api/accounts/strategy",
                                json!({ "strategy": "cache_robin" }),
                            ),
                        ] {
                            let resp = dispatch(&app, &req, caller, &actor).await.unwrap();
                            assert_eq!(resp.status, 403, "{} {}", req.method, req.path);
                        }
                    }

                    for req in [
                        test_req("GET", "/api/accounts", Value::Null),
                        test_req(
                            "PATCH",
                            "/api/accounts/strategy",
                            json!({ "strategy": "cache_robin" }),
                        ),
                    ] {
                        let gated = scope_gate(&app, &req, scoped_admin.clone()).unwrap_err();
                        assert_eq!(gated.status, 403, "{} {}", req.method, req.path);
                    }
                }),
            )
            .await;

        assert!(!settings_file.exists());
    }

    #[tokio::test]
    async fn roles_get_and_put_validate_persist_audit_and_enforce_unscoped_admin() {
        use crate::admin::api::{test_app_with_role_candidates_path, test_req};

        let dir = tempfile::tempdir().unwrap();
        let settings_file = dir.path().join("settings.json");
        let rc_file = dir.path().join("main_agent/role_candidates.json");
        let app = test_app_with_role_candidates_path(rc_file.clone());
        app.core
            .fleet
            .rmm
            .groups
            .add(GroupBinding {
                id: "g-scoped-roles".into(),
                subject: "token:scoped-adm".into(),
                role: AdminLevel::Admin,
                scope_tags: vec!["dept:ops".into()],
            })
            .unwrap();

        let admin = bearer_identity(AdminLevel::Admin, "adm");
        let admin_actor = AuditActor::new("admin_bearer")
            .token("adm", "adm")
            .admin_level("admin");
        let viewer = bearer_identity(AdminLevel::Viewer, "viewer");
        let scoped_admin = bearer_identity(AdminLevel::Admin, "scoped-adm");

        TEST_SETTINGS_PATH
            .scope(Some(settings_file), async {
                // Non-admin and scoped-admin cannot GET or PUT /api/roles.
                for caller in [&viewer, &scoped_admin] {
                    let actor = AuditActor::new("admin_bearer")
                        .token(&caller.principal.token_id, &caller.principal.token_name)
                        .admin_level(caller.principal.level.as_str());
                    for req in [
                        test_req("GET", "/api/roles", Value::Null),
                        test_req("PUT", "/api/roles", json!({ "candidates": {} })),
                    ] {
                        let resp = dispatch(&app, &req, caller, &actor).await.unwrap();
                        assert_eq!(resp.status, 403, "{} {}", req.method, req.path);
                    }
                }

                // Initial GET returns default source.
                let resp = dispatch(
                    &app,
                    &test_req("GET", "/api/roles", Value::Null),
                    &admin,
                    &admin_actor,
                )
                .await
                .unwrap();
                assert_eq!(resp.status, 200);
                let body: Value = serde_json::from_slice(&resp.body).unwrap();
                assert_eq!(body["source"], "default");

                // Reject unknown role and invalid candidate (and redact secrets in error text).
                let bad_role = dispatch(
                    &app,
                    &test_req(
                        "PUT",
                        "/api/roles",
                        json!({ "candidates": { "custom": ["agy/sonnet-high"] } }),
                    ),
                    &admin,
                    &admin_actor,
                )
                .await
                .unwrap();
                assert_eq!(bad_role.status, 400);

                let bad_cand = dispatch(
                    &app,
                    &test_req(
                        "PUT",
                        "/api/roles",
                        json!({ "candidates": { "coder": ["mht_0123456789abcdef"] } }),
                    ),
                    &admin,
                    &admin_actor,
                )
                .await
                .unwrap();
                assert_eq!(bad_cand.status, 400);
                let bad_txt = String::from_utf8_lossy(&bad_cand.body);
                assert!(!bad_txt.contains("mht_0123456789abcdef"), "{bad_txt}");

                // Valid PUT writes role_candidates.json (including Main Agent `"main"`) and emits audit event.
                let ok_put = dispatch(
                    &app,
                    &test_req(
                        "PUT",
                        "/api/roles",
                        json!({
                            "candidates": {
                                "main": ["agy/gemini-4-neon-high", "claude/sonnet-high"],
                                "coder": ["agy/sonnet-high", "claude/sonnet-high"],
                                "advisor": ["agy/gemini-4-neon-high", "claude/opus-high"],
                                "fast": ["agy/hydrogen-low"]
                            }
                        }),
                    ),
                    &admin,
                    &admin_actor,
                )
                .await
                .unwrap();
                assert_eq!(ok_put.status, 200);
                let ok_body: Value = serde_json::from_slice(&ok_put.body).unwrap();
                assert_eq!(ok_body["source"], "main_agent json");
                assert!(
                    ok_body["roles"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|v| v == "advisor")
                );
                assert_eq!(
                    ok_body["candidates"]["main"],
                    json!(["agy/gemini-4-neon-high", "claude/sonnet-high"])
                );
                assert_eq!(
                    ok_body["candidates"]["coder"],
                    json!(["agy/sonnet-high", "claude/sonnet-high"])
                );
                assert_eq!(
                    ok_body["candidates"]["advisor"],
                    json!(["agy/gemini-4-neon-high", "claude/opus-high"])
                );
                assert_eq!(ok_body["candidates"]["fast"], json!(["agy/hydrogen-low"]));

                assert!(rc_file.is_file());

                let audits = app.core.audit.recent(&crate::fleet::audit::AuditQuery {
                    limit: 20,
                    action_prefix: Some("roles.candidates.updated".into()),
                    ..Default::default()
                });
                assert_eq!(audits.len(), 1);
            })
            .await;
    }

    #[tokio::test]
    async fn roles_get_without_explicit_path_never_reads_host_config() {
        use crate::admin::api::{test_app, test_req};

        let app = test_app();
        let admin = bearer_identity(AdminLevel::Admin, "adm");
        let admin_actor = AuditActor::new("admin_bearer")
            .token("adm", "adm")
            .admin_level("admin");

        let resp = dispatch(
            &app,
            &test_req("GET", "/api/roles", Value::Null),
            &admin,
            &admin_actor,
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["source"], "default");
    }
}
