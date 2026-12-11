//! Root decider of one fleet task: escalations go to the server as `fleet/permission_request`.
//!
//! A server `allow` never exceeds the local ceiling: L2 is checked like `scope/grant`, and L3
//! needs a signed `worker/lease_grant` to have reached the task first.

use crate::tools::subagent_broker::{
    EscalationDecision, EscalationFuture, EscalationKind, EscalationRequest, Escalator, ScopeLevel,
};

use super::*;

pub(super) struct FleetEscalator {
    pub(super) rt: Arc<WorkerRuntime>,
    pub(super) task_id: String,
    pub(super) permission: PermissionMode,
    pub(super) scope: ScopeSet,
}

impl Escalator for FleetEscalator {
    fn escalate(&self, req: EscalationRequest) -> EscalationFuture {
        let rt = Arc::clone(&self.rt);
        let task_id = self.task_id.clone();
        let permission = self.permission;
        let scope = self.scope.clone();
        Box::pin(async move {
            match req.kind {
                EscalationKind::Tool { title, summary, .. } => {
                    decide_tool(&rt, task_id, permission, &title, &summary).await
                }
                EscalationKind::Browser {
                    ttl_secs,
                    max_actions,
                } => {
                    let summary = format!(
                        "isolated browser access for {ttl_secs}s, up to {max_actions} actions\nreason (written by the agent):\n{}",
                        req.reason
                    );
                    decide_tool(&rt, task_id, permission, "browser access", &summary).await
                }
                EscalationKind::Scope {
                    path_canon,
                    access,
                    level,
                    ttl_secs,
                } => {
                    let ask = ScopeAsk {
                        task_id,
                        path: path_canon,
                        access,
                        level,
                        ttl_secs,
                        reason: req.reason,
                    };
                    decide_scope(&rt, &scope, ask)
                        .await
                        .unwrap_or_else(EscalationDecision::deny)
                }
            }
        })
    }
}

fn approval_timeout(rt: &WorkerRuntime) -> u64 {
    rt.cfg
        .approval_timeout_secs
        .clamp(APPROVAL_MIN_TIMEOUT_SECS, APPROVAL_MAX_TIMEOUT_SECS)
}

async fn decide_tool(
    rt: &WorkerRuntime,
    task_id: String,
    permission: PermissionMode,
    title: &str,
    summary: &str,
) -> EscalationDecision {
    // As for exec requests, only `ask` routes to an operator; other modes are a hard ceiling.
    if permission != PermissionMode::Ask {
        return EscalationDecision::deny(format!(
            "tool approval is not available in permission mode {permission}"
        ));
    }
    let timeout_secs = approval_timeout(rt);
    let params = PermissionRequestParams {
        task_id,
        title: truncate_chars(title, APPROVAL_TITLE_MAX_CHARS),
        kind: Some("tool".to_string()),
        summary: truncate_chars(summary, APPROVAL_SUMMARY_MAX_CHARS),
        timeout_secs: Some(timeout_secs),
    };
    let reply = match serde_json::to_value(&params) {
        Ok(payload) => request_remote_permission(&rt.rpc, payload, timeout_secs).await,
        Err(_) => None,
    };
    if reply.is_some_and(|v| v.get("decision").and_then(Value::as_str) == Some("allow")) {
        EscalationDecision::Grant { grant: None }
    } else {
        EscalationDecision::deny("remote approval was denied or timed out")
    }
}

struct ScopeAsk {
    task_id: String,
    path: String,
    access: ScopeAccess,
    level: ScopeLevel,
    ttl_secs: u64,
    reason: String,
}

impl ScopeAsk {
    fn spec(&self) -> ScopeGrantSpec {
        ScopeGrantSpec {
            grant_id: format!("esc-{}", random_hex(8)),
            path: self.path.clone(),
            access: self.access,
            origin: GrantOrigin::Human,
            task_id: self.task_id.clone(),
            ttl_secs: self.ttl_secs,
            max_uses: None,
        }
    }

    /// A grant the server pushed into the task (`scope/grant` or a signed lease) that covers
    /// this request. The returned offer never outlives it.
    fn covered_by(&self, scope: &ScopeSet, outside_root: bool) -> Option<ScopeGrantSpec> {
        let now = Instant::now();
        scope
            .active_grants()
            .into_iter()
            .filter(|g| (g.origin == GrantOrigin::Lease) == outside_root)
            .find(|g| {
                Path::new(&self.path).starts_with(&g.path)
                    && (g.access == ScopeAccess::Write || self.access == ScopeAccess::Read)
            })
            .map(|g| ScopeGrantSpec {
                origin: g.origin,
                ttl_secs: g.expires_at.saturating_duration_since(now).as_secs(),
                max_uses: g.max_uses.map(|max| max.saturating_sub(g.uses)),
                ..self.spec()
            })
    }
}

async fn decide_scope(
    rt: &WorkerRuntime,
    scope: &ScopeSet,
    ask: ScopeAsk,
) -> Result<EscalationDecision, String> {
    // L1 stays within what the parent agent already holds.
    let parent_held = ask.level == ScopeLevel::L1;
    let outside_root = !parent_held && !Path::new(&ask.path).starts_with(rt.guard.root());
    // Do not bother an operator with a request this host can never accept.
    if outside_root {
        if !rt
            .host
            .as_deref()
            .is_some_and(PolicyHost::allows_scope_leases)
        {
            return Err("this worker does not accept scope leases outside its root".to_string());
        }
    } else if !parent_held {
        rt.check_l2_grant(&ask.task_id, &ask.spec())?;
    }

    let timeout_secs = approval_timeout(rt);
    let title = format!("scope {:?}: {}", ask.level, ask.path);
    let summary = format!(
        "{:?} access to {} for {}s\nreason given by the agent: {:?}",
        ask.access, ask.path, ask.ttl_secs, ask.reason
    );
    let payload = json!({
        "kind": "scope",
        "task_id": ask.task_id,
        "path_canon": ask.path,
        "access": ask.access,
        "level": ask.level,
        "ttl_secs": ask.ttl_secs,
        "reason": ask.reason,
        "title": truncate_chars(&title, APPROVAL_TITLE_MAX_CHARS),
        "summary": truncate_chars(&summary, APPROVAL_SUMMARY_MAX_CHARS),
        "timeout_secs": timeout_secs,
    });
    let reply = request_remote_permission(&rt.rpc, payload, timeout_secs)
        .await
        .ok_or("remote approval failed or timed out")?;
    let offered = reply.get("grant").filter(|g| !g.is_null());
    let allowed = match reply.get("decision").and_then(Value::as_str) {
        Some(decision) => decision == "allow",
        None => offered.is_some(),
    };
    if !allowed {
        return Err("remote approval was denied".to_string());
    }
    if parent_held {
        return Ok(EscalationDecision::Grant { grant: None });
    }

    // Held while deciding so the task cannot end in between.
    let tasks = rt.active_tasks.lock().await;
    if tasks
        .get(&ask.task_id)
        .is_none_or(|e| *e.cancel_tx.borrow())
    {
        return Err("the task is no longer active".to_string());
    }
    if let Some(grant) = ask.covered_by(scope, outside_root) {
        return Ok(EscalationDecision::Grant { grant: Some(grant) });
    }
    if outside_root {
        return Err("access outside the worker root needs a signed scope lease".to_string());
    }

    let grant = match offered {
        None => ask.spec(),
        Some(value) => {
            let mut grant: ScopeGrantSpec = serde_json::from_value(value.clone())
                .map_err(|e| format!("invalid grant from the server: {e}"))?;
            if grant.path != ask.path {
                return Err("the server granted a different path".to_string());
            }
            if grant.origin != GrantOrigin::Project {
                grant.origin = GrantOrigin::Human;
            }
            grant
        }
    };
    // The filesystem may have changed while the operator was deciding.
    rt.check_l2_grant(&ask.task_id, &ask.spec())?;
    // Audited first: a grant that cannot be logged is never handed out.
    rt.append_scope_audit(
        "scope_granted",
        None,
        json!({
            "task_id": ask.task_id,
            "path": ask.path,
            "access": grant.access,
            "origin": grant.origin,
        }),
    )?;
    Ok(EscalationDecision::Grant { grant: Some(grant) })
}
