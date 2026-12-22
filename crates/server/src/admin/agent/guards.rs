use harness_core::fleet::redact::redact_secrets;

use super::*;

impl AdminAgent {
    /// Returns `true` when `req_id` is still awaiting an operator approval decision.
    pub fn is_approval_pending(&self, req_id: &str) -> bool {
        self.pending_approvals
            .lock()
            .expect("pending_approvals lock poisoned")
            .contains_key(req_id)
    }

    /// Resolves a pending operator approval gate by `req_id`. Returns `false` if unknown/expired.
    ///
    /// The approver's level must satisfy the entry's `required_level` (token mutations need
    /// admin); otherwise the entry is left pending and `Forbidden` is returned.
    pub fn approve(&self, req_id: &str, allow: bool, approver: &AdminPrincipal) -> ApproveOutcome {
        self.approve_with_source(req_id, allow, approver, self.cfg.policy.source_tag)
    }

    /// Resolves a pending operator approval gate with an explicit `source` tag (e.g. `"web"` or `"telegram"`).
    pub fn approve_with_source(
        &self,
        req_id: &str,
        allow: bool,
        approver: &AdminPrincipal,
        source: &str,
    ) -> ApproveOutcome {
        let entry = {
            let mut pending = self
                .pending_approvals
                .lock()
                .expect("pending_approvals lock poisoned");
            match pending.get(req_id) {
                None => return ApproveOutcome::Unknown,
                Some(e) if approver.level < e.view.required_level => {
                    return ApproveOutcome::Forbidden {
                        required: e.view.required_level,
                    };
                }
                Some(_) => {}
            }
            pending.remove(req_id)
        };
        if let Some(entry) = entry {
            let _ = entry.reply.send(ApprovalDecision {
                allowed: allow,
                by: approver.token_name.clone(),
                source: source.to_string(),
            });
            ApproveOutcome::Resolved
        } else {
            ApproveOutcome::Unknown
        }
    }

    /// Resolves any pending approvals whose `required_level` is satisfied by the active prompting
    /// principal and that `allows(tool, args)` permits, notifying waiters as `"policy"`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn resolve_pending_approvals_by_policy(
        &self,
        source_tag: &str,
        allows: impl Fn(&str, &Value) -> bool,
    ) -> usize {
        self.resolve_pending_approvals_by_policy_with(source_tag, "policy", None, allows)
    }

    /// Resolves any pending approvals whose `required_level` is satisfied by the active prompting
    /// principal (or, when no prompter is set, an explicit mode-enabling approver level) and that
    /// `allows(tool, args)` permits, notifying waiters with `by_tag`.
    pub(crate) fn resolve_pending_approvals_by_policy_with(
        &self,
        source_tag: &str,
        by_tag: &str,
        approver_level_override: Option<AdminLevel>,
        allows: impl Fn(&str, &Value) -> bool,
    ) -> usize {
        // G11: never elevate a human prompter above their own level; only turns without a
        // prompting principal fall back to the enabling Admin level.
        let effective_level = self.prompting_level().or(approver_level_override);
        let matched: Vec<PendingApprovalEntry> = {
            let mut pending = self
                .pending_approvals
                .lock()
                .expect("pending_approvals lock poisoned");
            let keys: Vec<String> = pending
                .iter()
                .filter(|(_, entry)| {
                    effective_level.is_some_and(|lvl| lvl >= entry.view.required_level)
                        && allows(&entry.view.tool, &entry.view.args)
                })
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| pending.remove(&k))
                .collect()
        };
        let count = matched.len();
        for entry in matched {
            let _ = entry.reply.send(ApprovalDecision {
                allowed: true,
                by: by_tag.to_string(),
                source: source_tag.to_string(),
            });
        }
        count
    }

    pub(super) fn reject_all_pending_approvals(&self, emit_events: bool) {
        let drained: Vec<(String, oneshot::Sender<ApprovalDecision>)> = {
            let mut pending = self
                .pending_approvals
                .lock()
                .expect("pending_approvals lock poisoned");
            pending
                .drain()
                .map(|(id, entry)| (id, entry.reply))
                .collect()
        };
        for (req_id, reply) in drained {
            // Drop (not send) so the waiter can tell a cancellation from an operator denial.
            drop(reply);
            if emit_events {
                self.emit(json!({
                    "kind": "approval_resolved",
                    "req_id": req_id,
                    "allowed": false,
                    "by": "system",
                    "source": "cancelled",
                }));
            }
        }
    }

    /// Actor recorded for mutating actions performed by this admin/main agent.
    pub(super) fn audit_actor(&self) -> AuditActor {
        if self.cfg.policy.main_tools {
            AuditActor::new("admin_agent").token(INTERNAL_MAIN_AGENT_TOKEN_ID, "Main Agent")
        } else {
            AuditActor::new("admin_agent").token(INTERNAL_ADMIN_AGENT_TOKEN_ID, "Admin Agent")
        }
    }

    /// Principal behind the active turn as `{token_id, token_name, level}` (or null).
    pub(super) fn on_behalf_of(&self) -> Value {
        match self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned")
            .as_ref()
        {
            Some(p) => json!({
                "token_id": p.token_id,
                "token_name": p.token_name,
                "level": p.level.as_str(),
            }),
            None => Value::Null,
        }
    }

    pub(super) fn prompting_level(&self) -> Option<AdminLevel> {
        self.active_principal
            .lock()
            .expect("active_principal lock poisoned")
            .as_ref()
            .map(|p| p.level)
    }

    /// Snapshot of the principal that initiated the active turn; `None` when the turn has no
    /// provenance (idle, reset, or never recorded).
    pub(crate) fn active_principal_snapshot(&self) -> Option<AdminPrincipal> {
        self.active_principal
            .lock()
            .expect("active_principal lock poisoned")
            .clone()
    }

    /// Caller authority for worker workspace calls (`worker_*` proxies and nested
    /// `fleet(action="tool")`), derived from the REAL principal that initiated the active turn.
    ///
    /// Fails closed when there is no principal, or when it is internal / synthesized
    /// provenance (`internal:*`, the queue placeholder, empty or unattributed ids): such turns
    /// can never reach a worker. Worker-wide targeting is requested for genuine callers; the
    /// fleet resolver still re-verifies the live token, level, ctl scope, group bindings and
    /// project binding on every prepare and again right before dispatch, so a managed `ctl`
    /// principal keeps its live scope and narrower authority always wins.
    pub(super) fn worker_authority(&self) -> Result<crate::fleet::server::InvocationAuthority> {
        let Some(principal) = self.active_principal_snapshot() else {
            bail!(
                "worker tools require the initiating principal of the active turn; none is recorded"
            );
        };
        if !has_real_provenance(&principal) {
            bail!(
                "worker tools are unavailable: this turn was not initiated by an authenticated principal"
            );
        }
        Ok(crate::fleet::server::InvocationAuthority::new(principal)
            .with_main_origin(self.cfg.policy.main_tools)
            .with_allow_worker_wide(true))
    }

    #[cfg(test)]
    pub(crate) fn set_active_principal_for_test(&self, principal: AdminPrincipal) {
        *self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned") = Some(principal);
    }

    /// Pre-flight checks for `admin_tokens` mutations: agents can never create or rotate
    /// tokens (a human admin does that through the bearer Admin API), the prompting principal
    /// must be admin level, and admin-panel tokens are never touched by the agent.
    pub(super) fn guard_token_mutation(&self, args: &Value) -> Result<()> {
        if self.prompting_level() != Some(AdminLevel::Admin) {
            bail!(
                "admin_tokens create/freeze/unfreeze/revoke require the prompting user to be an admin-level principal; this prompt was submitted by a lower-level principal. Ask an admin to do this."
            );
        }
        let action = normalized_action(args).unwrap_or_default();
        if matches!(action.as_str(), "create" | "rotate") {
            bail!(TOKEN_CREATE_RETIRED_MSG);
        }
        if matches!(action.as_str(), "freeze" | "unfreeze" | "revoke")
            && let Some(id) = args.get("id").and_then(Value::as_str).map(str::trim)
            && (id == crate::admin::auth::CLI_ADMIN_TOKEN_ID
                || self
                    .admin
                    .list_tokens()
                    .iter()
                    .any(|t| t.id == id && t.role == Role::Admin))
        {
            bail!(
                "the admin agent cannot freeze, unfreeze or revoke admin-panel tokens; an admin must do that through the Admin API"
            );
        }
        Ok(())
    }

    pub(super) fn audit_agent_refusal(&self, tool: &str, summary: &str, reason: &str) {
        self.admin.audit.record(
            "admin_agent.refused",
            AuditOutcome::Denied,
            self.audit_actor(),
            Some(tool.to_string()),
            json!({
                "tool": tool,
                "summary": truncate_detail(summary),
                "on_behalf_of": self.on_behalf_of(),
            }),
            Some(reason.to_string()),
        );
    }

    /// Records the outcome of one mutating admin-agent action. Never pass secrets in `detail`.
    pub(super) fn audit_mutation<T>(
        &self,
        action: &str,
        target: Option<String>,
        mut detail: Value,
        res: &Result<T>,
    ) {
        if let Value::Object(map) = &mut detail {
            map.insert("on_behalf_of".to_string(), self.on_behalf_of());
        }
        match res {
            Ok(_) => self
                .admin
                .audit
                .ok(action, self.audit_actor(), target, detail),
            Err(e) => self.admin.audit.error(
                action,
                self.audit_actor(),
                target,
                detail,
                redact_secrets(&format!("{e:#}")),
            ),
        }
    }

    pub(super) fn exec_admin_tokens(&self, args: &Value) -> Result<String> {
        let action = normalized_action(args)?;
        if action != "list" {
            // Defence in depth: re-check right before executing (after any approval wait).
            self.guard_token_mutation(args)?;
        }
        match action.as_str() {
            "list" => {
                let tokens = self.admin.list_tokens();
                Ok(serde_json::to_string_pretty(&tokens)?)
            }
            "freeze" => {
                let id = require_nonempty_str(args, "id", "admin_tokens freeze")?;
                let res = self.admin.freeze_token(id);
                let detail = match &res {
                    Ok((view, kicked)) => {
                        json!({ "name": view.name, "kicked": kicked, "status": view.status.to_string() })
                    }
                    Err(_) => json!({}),
                };
                self.audit_mutation("token.freeze", Some(id.to_string()), detail, &res);
                let (view, kicked) = res?;
                Ok(format!(
                    "Frozen token {} (name={}, status={}, kicked_connections={kicked}).",
                    view.id, view.name, view.status
                ))
            }
            "unfreeze" => {
                let id = require_nonempty_str(args, "id", "admin_tokens unfreeze")?;
                let res = self.admin.unfreeze_token(id);
                let detail = match &res {
                    Ok(view) => json!({ "name": view.name, "status": view.status.to_string() }),
                    Err(_) => json!({}),
                };
                self.audit_mutation("token.unfreeze", Some(id.to_string()), detail, &res);
                let view = res?;
                Ok(format!(
                    "Unfrozen token {} (name={}, status={}).",
                    view.id, view.name, view.status
                ))
            }
            "revoke" => {
                let id = require_nonempty_str(args, "id", "admin_tokens revoke")?;
                let res = self.admin.revoke_token(id);
                let detail = match &res {
                    Ok((view, kicked)) => {
                        json!({ "name": view.name, "kicked": kicked, "status": view.status.to_string() })
                    }
                    Err(_) => json!({}),
                };
                self.audit_mutation("token.revoke", Some(id.to_string()), detail, &res);
                let (view, kicked) = res?;
                Ok(format!(
                    "Revoked token {} (name={}, status={}, kicked_connections={kicked}).",
                    view.id, view.name, view.status
                ))
            }
            other => bail!(
                "unknown admin_tokens action `{other}`; expected 'list', 'freeze', 'unfreeze', or 'revoke'"
            ),
        }
    }
}

/// Whether `principal` names a real authenticated caller, as opposed to server-internal or
/// synthesized provenance (`internal:*` agent tokens, the inbox placeholder, unattributed ids).
/// Only real principals may seed worker authority; the fleet resolver additionally verifies the
/// live token behind the id.
pub(crate) fn has_real_provenance(principal: &AdminPrincipal) -> bool {
    let id = principal.token_id.as_str();
    !id.is_empty()
        && id == id.trim()
        && !id.starts_with("internal:")
        && id != "main-inbox"
        && id != "unknown"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;

    fn test_agent(main: bool) -> Arc<AdminAgent> {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        AdminAgent::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some("cat".to_string()),
                fleet_addr: "127.0.0.1:1".to_string(),
                fleet_tls: None,
                policy: if main {
                    AdminToolPolicy::main()
                } else {
                    AdminToolPolicy::default()
                },
                ..AdminAgentConfig::default()
            },
        )
    }

    fn principal(id: &str, level: AdminLevel) -> AdminPrincipal {
        AdminPrincipal {
            level,
            token_id: id.to_string(),
            token_name: format!("{id}-name"),
        }
    }

    #[tokio::test]
    async fn worker_authority_refuses_missing_and_internal_provenance() {
        let agent = test_agent(true);
        let err = agent.worker_authority().unwrap_err().to_string();
        assert!(err.contains("none is recorded"), "{err}");

        for id in [
            "",
            " tk_padded",
            "internal:main-agent",
            "internal:admin-agent",
            "main-inbox",
            "unknown",
        ] {
            agent.set_active_principal_for_test(principal(id, AdminLevel::Admin));
            assert!(
                agent.worker_authority().is_err(),
                "provenance `{id}` must never yield worker authority"
            );
        }
    }

    #[tokio::test]
    async fn worker_authority_uses_the_real_initiating_principal() {
        let agent = test_agent(true);
        let operator = principal("tk_operator", AdminLevel::Operator);
        agent.set_active_principal_for_test(operator.clone());
        let auth = agent.worker_authority().expect("real principal");
        assert_eq!(auth.principal, operator);
        assert!(auth.main_origin);
        assert!(auth.allow_worker_wide);
        assert!(auth.bound_project_id.is_none());
        assert!(
            auth.ctl_scope.is_none(),
            "scope is re-read live by the resolver"
        );

        // A different caller on the same agent gets its own authority, never the previous one.
        let viewer = principal("tk_viewer", AdminLevel::Viewer);
        agent.set_active_principal_for_test(viewer.clone());
        let other = agent.worker_authority().expect("real principal");
        assert_eq!(other.principal, viewer);
        assert_ne!(other.principal, auth.principal);

        // Non-Main agents never claim Main origin.
        let plain = test_agent(false);
        plain.set_active_principal_for_test(operator);
        assert!(!plain.worker_authority().unwrap().main_origin);
    }

    #[tokio::test]
    async fn worker_authority_is_gone_once_provenance_is_cleared() {
        let agent = test_agent(true);
        agent.set_active_principal_for_test(principal("tk_admin", AdminLevel::Admin));
        assert!(agent.worker_authority().is_ok());
        *agent.active_principal.lock().unwrap() = None;
        assert!(agent.worker_authority().is_err());
        assert!(agent.active_principal_snapshot().is_none());
    }

    #[test]
    fn audit_mutation_redacts_secrets_in_error() {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let agent = AdminAgent::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some("cat".to_string()),
                fleet_addr: "127.0.0.1:1".to_string(),
                fleet_tls: None,
                ..AdminAgentConfig::default()
            },
        );
        let secret = "mht_deadbeefcafe0123456789abcdef";
        agent.audit_mutation(
            "tg_send.tool",
            None,
            json!({}),
            &Err::<(), _>(anyhow!("command failed with token={secret}")),
        );
        let recs = state.audit.recent(&crate::fleet::audit::AuditQuery {
            limit: 10,
            action_prefix: Some("tg_send.tool".to_string()),
            ..Default::default()
        });
        assert_eq!(recs.len(), 1);
        let err = recs[0].error.as_deref().unwrap();
        assert!(!err.contains(secret), "{err}");
        assert!(err.contains("[REDACTED]"), "{err}");
    }
}
