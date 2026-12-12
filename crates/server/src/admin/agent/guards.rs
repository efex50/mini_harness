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

    #[cfg(test)]
    pub(crate) fn set_active_principal_for_test(&self, principal: AdminPrincipal) {
        *self
            .active_principal
            .lock()
            .expect("active_principal lock poisoned") = Some(principal);
    }

    /// Pre-flight checks for `admin_tokens` mutations: the prompting principal must be admin
    /// level, admin-panel tokens are never touched by the agent, and created tokens must be
    /// bounded (finite TTL <= 30 days, scoped ctl actions, finite max_uses).
    pub(super) fn guard_token_mutation(&self, args: &Value) -> Result<()> {
        if self.prompting_level() != Some(AdminLevel::Admin) {
            bail!(
                "admin_tokens create/freeze/unfreeze/revoke require the prompting user to be an admin-level principal; this prompt was submitted by a lower-level principal. Ask an admin to do this."
            );
        }
        let action = normalized_action(args).unwrap_or_default();
        if !self.cfg.policy.allow_token_create && matches!(action.as_str(), "create" | "rotate") {
            bail!("token creation and rotation are disabled in Telegram sessions; use the Web UI.");
        }
        if action == "create" {
            if args.get("debug_unlimited").and_then(Value::as_bool) == Some(true) {
                bail!("admin agent can never create unlimited/debug tokens");
            }
            match args.get("ttl_secs") {
                None | Some(Value::Null) => {
                    bail!(
                        "never-expiring tokens are forbidden for the admin agent: 'ttl_secs' is required (60..={AGENT_MAX_TOKEN_TTL_SECS}); only a human admin can create debug unlimited tokens in the Tokens panel"
                    );
                }
                Some(v) => {
                    let Some(ttl) = v.as_u64() else {
                        bail!(
                            "'ttl_secs' must be an integer in 60..={AGENT_MAX_TOKEN_TTL_SECS} (max 30 days)"
                        );
                    };
                    if !(60..=AGENT_MAX_TOKEN_TTL_SECS).contains(&ttl) {
                        bail!(
                            "'ttl_secs' must be in 60..={AGENT_MAX_TOKEN_TTL_SECS} (max 30 days), got {ttl}"
                        );
                    }
                }
            }
            if args
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| r.trim().eq_ignore_ascii_case("ctl"))
            {
                let Some(scope_val) = args.get("scope").filter(|v| !v.is_null()) else {
                    bail!(
                        "admin agent cannot create unscoped/allow-all ctl tokens: 'scope' with non-empty 'scope.actions' is required"
                    );
                };
                if !scope_val.is_object() {
                    bail!("'scope' must be an object with non-empty 'actions' for ctl tokens");
                }
                let parsed: TokenScope = serde_json::from_value(scope_val.clone())
                    .map_err(|e| anyhow!("invalid scope: {e}"))?;
                let normalized = parsed
                    .normalized()?
                    .filter(|s| !s.actions.is_empty())
                    .ok_or_else(|| {
                        anyhow!(
                            "admin agent cannot create unscoped/allow-all ctl tokens: 'scope.actions' must be non-empty"
                        )
                    })?;
                let _ = normalized;
            }
            if let Some(mu) = args.get("max_uses") {
                let Some(n) = mu.as_u64() else {
                    bail!(
                        "unlimited-use tokens are forbidden for the admin agent: 'max_uses' must be an integer in 1..=100"
                    );
                };
                if !(1..=100).contains(&n) {
                    bail!(
                        "unlimited-use tokens are forbidden for the admin agent: 'max_uses' must be in 1..=100"
                    );
                }
                // max_uses validated here; wired to CreateTokenOpts in G13
            }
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
                "the admin agent cannot freeze, unfreeze or revoke admin-panel tokens; an admin must do that in the Tokens view"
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
            Err(e) => {
                self.admin
                    .audit
                    .error(action, self.audit_actor(), target, detail, format!("{e:#}"))
            }
        }
    }

    /// Creates a token, hands the secret to the operator UI and audits the action (no secret).
    fn create_token_for_agent(
        &self,
        name: &str,
        role: Role,
        opts: CreateTokenOpts,
    ) -> Result<String> {
        let mut base = json!({ "name": name, "role": role.to_string() });
        if let Some(ttl) = opts.ttl_secs {
            base["ttl_secs"] = json!(ttl);
        }
        if let Some(scope) = &opts.scope {
            base["scope"] = json!(scope);
        }
        let res = self.admin.create_token_with(name, role, opts);
        self.deliver_created_token_for_agent(base, res)
    }

    pub(super) fn deliver_created_token_for_agent(
        &self,
        base: Value,
        created_res: Result<crate::fleet::tokens::CreatedToken>,
    ) -> Result<String> {
        let created = match created_res {
            Ok(c) => c,
            Err(e) => {
                self.audit_mutation::<()>("token.create", None, base, &Err(anyhow!("{e:#}")));
                return Err(e);
            }
        };
        let id = created.view.id.clone();
        let delivered = self.emit_secret(
            json!({
                "kind": "token_secret",
                "id": created.view.id,
                "name": created.view.name,
                "role": created.view.role,
                "secret": created.secret,
            }),
            json!({
                "kind": "token_secret",
                "id": created.view.id,
                "name": created.view.name,
                "role": created.view.role,
                "redacted": true,
            }),
        );
        if !delivered {
            let revoked = self.admin.revoke_token(&id);
            let err = match &revoked {
                Ok(_) => anyhow!(
                    "No operator web UI is currently connected to receive the one-time token secret; the token was automatically revoked for safety."
                ),
                Err(e) => {
                    let reason = redact_secrets(&format!("{e:#}"));
                    eprintln!(
                        "[admin-agent] failed to auto-revoke undelivered token {id}: {reason}"
                    );
                    anyhow!(
                        "The one-time token secret could not be delivered and revoking token {id} FAILED; an admin must revoke it in the Tokens view."
                    )
                }
            };
            let mut detail = base;
            detail["delivered"] = json!(false);
            detail["auto_revoked"] = json!(revoked.is_ok());
            self.audit_mutation::<()>("token.create", Some(id), detail, &Err(anyhow!("{err}")));
            return Err(err);
        }
        let mut detail = base;
        detail["delivered"] = json!(true);
        detail["expires_at"] = json!(created.view.expires_at);
        self.audit_mutation("token.create", Some(id.clone()), detail, &Ok(()));
        Ok(format!(
            "Created token {} (name={}, role={}). Secret delivered directly to operator web UI.",
            created.view.id, created.view.name, created.view.role
        ))
    }

    pub(super) fn exec_admin_tokens(&self, args: &Value) -> Result<String> {
        let action = normalized_action(args)?;
        if !self.cfg.policy.allow_token_create && matches!(action.as_str(), "create" | "rotate") {
            bail!("token creation and rotation are disabled in Telegram sessions; use the Web UI.");
        }
        if action != "list" {
            // Defence in depth: re-check right before executing (after any approval wait).
            self.guard_token_mutation(args)?;
        }
        match action.as_str() {
            "list" => {
                let tokens = self.admin.list_tokens();
                Ok(serde_json::to_string_pretty(&tokens)?)
            }
            "create" => {
                let name = require_nonempty_str(args, "name", "admin_tokens create")?;
                let role_str = require_nonempty_str(args, "role", "admin_tokens create")?;
                let role: Role = role_str.parse()?;
                if role == Role::Admin {
                    bail!(
                        "the admin agent cannot create admin-panel tokens; an admin must create them in the Tokens view"
                    );
                }
                let ttl_secs = match args.get("ttl_secs") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_u64()
                            .ok_or_else(|| anyhow!("ttl_secs must be a positive integer"))?,
                    ),
                };
                let max_uses = match args.get("max_uses") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        u32::try_from(
                            v.as_u64()
                                .ok_or_else(|| anyhow!("max_uses must be an integer in 1..=100"))?,
                        )
                        .map_err(|_| anyhow!("max_uses out of range"))?,
                    ),
                };
                let scope = match args.get("scope") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        serde_json::from_value::<TokenScope>(v.clone())
                            .map_err(|e| anyhow!("invalid scope: {e}"))?,
                    ),
                };
                if role == Role::Worker {
                    let ttl = ttl_secs.ok_or_else(|| anyhow!("ttl_secs is required"))?;
                    let uses = max_uses.unwrap_or(1);
                    let base = json!({
                        "name": name,
                        "role": role.to_string(),
                        "ttl_secs": ttl,
                        "max_uses": uses,
                        "activation": true,
                    });
                    let res = self.admin.create_activation_token(
                        name,
                        crate::fleet::tokens::ActivationTokenOpts {
                            ttl_secs: Some(ttl),
                            max_uses: Some(uses),
                            debug_unlimited: false,
                            allowed_tags: Vec::new(),
                            reactivate_worker_id: None,
                            require_approval: None,
                            enroll_compat: false,
                        },
                    );
                    return self.deliver_created_token_for_agent(base, res);
                }
                self.create_token_for_agent(
                    name,
                    role,
                    CreateTokenOpts {
                        ttl_secs,
                        scope,
                        admin_level: None,
                        enroll: false,
                    },
                )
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
                "unknown admin_tokens action `{other}`; expected 'list', 'create', 'freeze', 'unfreeze', or 'revoke'"
            ),
        }
    }
}
