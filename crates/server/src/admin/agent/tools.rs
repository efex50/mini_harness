use harness_core::fleet::redact::redact_secrets;
use harness_core::tools::RemoteSpec;

use super::helpers::validate_admin_tool_args;
use super::*;
use crate::fleet::server::preflight_worker_call;
use crate::main_agent::workspace::{self, WorkerCall};

const STALE_SESSION_MSG: &str = "The agent session was restarted; the action was not executed.";
const STALE_TURN_MSG: &str =
    "The agent turn was cancelled or superseded; the action was not executed.";
const AUTHORITY_CHANGED_MSG: &str =
    "The calling principal's authority changed; the action was not executed.";

const EMBEDDED_TOKEN_PREFIXES: &[&str] = &[
    "github_pat_",
    "sk_live_",
    "mht_",
    "mhi_",
    "mhc_",
    "mh_",
    "sk-",
    "ghp_",
    "gho_",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "AIza",
];

fn sanitize_unknown_tool_name(name: &str) -> String {
    if EMBEDDED_TOKEN_PREFIXES.iter().any(|p| name.contains(p)) {
        return "[REDACTED]".to_string();
    }
    workspace::sanitize_event_text(name, 80)
}

/// How a Main worker call enters the shared admission path.
#[derive(Clone, Copy)]
enum WorkerRoute {
    /// Direct `worker_<tool>` proxy.
    Proxy(&'static RemoteSpec),
    /// Nested `fleet(action="tool")`.
    FleetTool,
    /// Nested `fleet(action="exec")`, admitted as `shell`.
    FleetExec,
}

impl AdminAgent {
    #[cfg(test)]
    pub(crate) async fn handle_admin_tool_call_for_test(
        &self,
        params: &Value,
    ) -> Result<Value, (i64, String)> {
        self.handle_admin_tool_call(params).await
    }

    /// Dispatches a tool call against the session epoch and turn generation current right now.
    /// The MCP bridge uses [`Self::handle_admin_tool_call_at`] with values captured earlier.
    #[cfg(test)]
    pub(super) async fn handle_admin_tool_call(
        &self,
        params: &Value,
    ) -> Result<Value, (i64, String)> {
        let epoch = self.session_epoch.load(Ordering::SeqCst);
        let turn_gen = self.turn_generation.load(Ordering::SeqCst);
        self.handle_admin_tool_call_at(params, epoch, turn_gen)
            .await
    }

    /// True while neither the ACP session nor the turn that issued a call has been replaced
    /// or cancelled.
    fn worker_call_is_current(&self, epoch: u64, turn_gen: u64) -> bool {
        self.session_epoch.load(Ordering::SeqCst) == epoch
            && self.turn_generation.load(Ordering::SeqCst) == turn_gen
            && !self.cancel_requested.load(Ordering::SeqCst)
    }

    fn stale_message(&self, epoch: u64) -> &'static str {
        if self.session_epoch.load(Ordering::SeqCst) != epoch {
            STALE_SESSION_MSG
        } else {
            STALE_TURN_MSG
        }
    }

    fn main_hub_any(&self) -> Option<Arc<MainAgentHub>> {
        self.main_hub().or_else(|| self.admin.fleet.main_hub())
    }

    pub(super) async fn handle_admin_tool_call_at(
        &self,
        params: &Value,
        epoch: u64,
        turn_gen: u64,
    ) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'name' parameter".to_string()))?;
        let main = self.cfg.policy.main_tools;
        let is_ask_human = name == ASK_HUMAN_TOOL_NAME && self.cfg.policy.enable_ask_human;
        let proxy_spec = if main {
            workspace::worker_proxy_spec(name)
        } else {
            None
        };
        let known = if main {
            crate::main_agent::tools::is_main_tool(name) || proxy_spec.is_some()
        } else {
            ADMIN_TOOL_NAMES.contains(&name)
                || name == "inbox"
                || is_ask_human
                || (name == TELEGRAM_TOOL_NAME && self.admin.telegram_hub().is_some())
        };
        if !known {
            let safe_name = sanitize_unknown_tool_name(name);
            let msg = format!("unknown admin tool: {safe_name}");
            self.emit(json!({
                "kind": "tool",
                "name": safe_name,
                "summary": msg,
                "is_error": true,
            }));
            return Ok(json!({ "output": msg, "isError": true }));
        }
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        // A call issued by a replaced session, a superseded turn or a cancelled turn authorizes
        // nothing, whichever tool it names.
        if !self.worker_call_is_current(epoch, turn_gen) {
            let summary = workspace::sanitize_event_text(
                &summarize_admin_call(name, &workspace::redact_args(&args)),
                180,
            );
            return Ok(self.refuse_worker_call(name, &summary, self.stale_message(epoch)));
        }
        // Worker-routed calls (direct proxies and Main's nested `fleet tool`/`fleet exec`) share
        // one strict admission path and never reach the orchestration fallback below.
        if main {
            let route = match proxy_spec {
                Some(spec) => Some(WorkerRoute::Proxy(spec)),
                None if name == "fleet" => match normalized_action(&args).as_deref() {
                    Ok("tool") => Some(WorkerRoute::FleetTool),
                    Ok("exec") => Some(WorkerRoute::FleetExec),
                    _ => None,
                },
                None => None,
            };
            if let Some(route) = route {
                return self
                    .handle_worker_call(name, route, &args, epoch, turn_gen)
                    .await;
            }
        }
        if main && name == "admin_tokens" && !is_admin_tool_read_only(name, &args) {
            let msg =
                "The Main Agent can only list tokens; humans manage them through the Admin API.";
            self.audit_agent_refusal(name, &summarize_admin_call(name, &args), msg);
            return Ok(json!({ "output": msg, "isError": true }));
        }
        let orchestration = main && !matches!(name, "admin_tokens" | "fleet" | "inbox");
        // Validate arguments BEFORE any approval exists: a malformed call must never prompt a
        // human. (Orchestration tools are validated by `hub.prevalidate_tool_call` below.)
        if !orchestration && let Err(err) = validate_admin_tool_args(name, &args) {
            let msg = redact_secrets(&format!("{err:#}"));
            self.emit(json!({
                "kind": "tool",
                "name": name,
                "summary": msg,
                "is_error": true,
            }));
            return Ok(json!({ "output": msg, "isError": true }));
        }
        let gate = if orchestration {
            crate::main_agent::tools::required_approval(name, &args)
        } else if name == "inbox" || is_ask_human || is_admin_tool_read_only(name, &args) {
            None
        } else if is_token_mutation(name, &args) || name == TELEGRAM_TOOL_NAME {
            Some(AdminLevel::Admin)
        } else {
            Some(AdminLevel::Operator)
        };

        let summary = summarize_admin_call(name, &args);
        let token_mutation = is_token_mutation(name, &args);
        if token_mutation && let Err(err) = self.guard_token_mutation(&args) {
            let msg = redact_secrets(&format!("{err:#}"));
            self.audit_agent_refusal(name, &summary, &msg);
            self.emit(json!({
                "kind": "tool",
                "name": name,
                "summary": msg,
                "is_error": true,
            }));
            return Ok(json!({ "output": msg, "isError": true }));
        }
        if orchestration
            && let Some(hub) = self.main_hub().or_else(|| self.admin.fleet.main_hub())
            && let Err(err) = hub.prevalidate_tool_call(name, &args)
        {
            let msg = redact_secrets(&format!("{err:#}"));
            self.emit(json!({
                "kind": "tool",
                "name": name,
                "summary": msg,
                "is_error": true,
            }));
            return Ok(json!({ "output": msg, "isError": true }));
        }
        if let Some(required_level) = gate
            && let Err(denied) = self
                .run_approval_gate(name, &args, args.clone(), &summary, required_level, false)
                .await
        {
            return Ok(denied);
        }

        // An approval granted to a session or turn that has since been dropped, superseded or
        // cancelled authorizes nothing.
        if !self.worker_call_is_current(epoch, turn_gen) {
            let msg = self.stale_message(epoch);
            self.audit_agent_refusal(name, &summary, msg);
            return Ok(json!({ "output": msg, "isError": true }));
        }

        let exec_res = match name {
            _ if orchestration => match self.main_hub() {
                Some(hub) => {
                    let principal = self
                        .active_principal
                        .lock()
                        .expect("active_principal lock poisoned")
                        .clone();
                    hub.call_tool(name, &args, principal).await
                }
                None => Err(anyhow!("the Main Agent hub is not running")),
            },
            "admin_tokens" => self.exec_admin_tokens(&args),
            "admin_connections" => self.exec_admin_connections(&args),
            "fleet" => self.exec_fleet(&args).await,
            "inbox" => {
                // Main reads only the hub's identity-filtered view and fails closed without a
                // hub; the ordinary Admin agent keeps its own inbox.
                let res = if main {
                    self.main_hub_any().map(|hub| hub.run_turn_inbox(&args))
                } else {
                    let res = harness_agent::tools::inbox::run_inbox(&self.inbox, &args);
                    if let Some(hub) = self.main_hub() {
                        hub.on_inbox_changed();
                    }
                    Some(res)
                };
                match res {
                    Some(res) if res.is_error => Err(anyhow!("{}", res.output)),
                    Some(res) => Ok(res.output),
                    None => Err(anyhow!("the Main Agent hub is not running")),
                }
            }
            TELEGRAM_TOOL_NAME => {
                let res = exec_telegram_tool(&self.admin, &args).await;
                if !is_admin_tool_read_only(name, &args) {
                    self.audit_mutation("telegram.tool", None, json!({}), &res);
                }
                res
            }
            ASK_HUMAN_TOOL_NAME if self.cfg.policy.enable_ask_human => {
                self.exec_ask_human(&args).await
            }
            _ => Err(anyhow!(
                "unknown admin tool: {}",
                sanitize_unknown_tool_name(name)
            )),
        };

        // Worker-sourced `fleet exec`/`fleet tool` failures (RPC errors can echo worker text)
        // get the same untrusted envelope as successful reports.
        let worker_sourced = name == "fleet"
            && matches!(normalized_action(&args).as_deref(), Ok("exec") | Ok("tool"));
        let (mut output, is_error) = match exec_res {
            Ok(out) if name == "fleet" => (redact_secrets(&out), false),
            Ok(out) => (out, false),
            Err(err) if worker_sourced => {
                (format_untrusted_worker_report(&format!("{err:#}")), true)
            }
            Err(err) => (redact_secrets(&format!("{err:#}")), true),
        };

        if self.worker_call_is_current(epoch, turn_gen) {
            self.append_steers(name, &mut output);
        }

        self.emit(json!({
            "kind": "tool",
            "name": name,
            "summary": summary,
            "is_error": is_error,
        }));

        Ok(json!({
            "output": output,
            "isError": is_error,
        }))
    }

    /// Shared approval gate for every call that needs a decision at `required_level`.
    ///
    /// G11: `--admin-agent-autoapprove` covers only strictly read-only tool calls; anything else
    /// (fleet exec / prompt / writes / token mutations) always needs a human approval, so the
    /// agent can never run commands unattended. The one exception is the Main Agent's tools
    /// under a human-selected `MainApprovalMode`: when a human prompter is present,
    /// auto-approval never exceeds the prompting principal's level (even under `full-auto`),
    /// whereas system/internal turns without a prompting principal under Admin-enabled
    /// `full-auto` use the enabling Admin principal's level.
    ///
    /// `policy_args` feeds the mode policy; `view_args` is what events and the pending view show
    /// (already redacted for worker calls). `worker_call` selects the worker rule: admitted
    /// operator writes/exec auto-approve only under `auto-all` and `full-auto`.
    ///
    /// Returns an opaque approval receipt on success, or the final tool result on denial.
    pub(super) async fn run_approval_gate(
        &self,
        name: &str,
        policy_args: &Value,
        view_args: Value,
        summary: &str,
        required_level: AdminLevel,
        worker_call: bool,
    ) -> Result<String, Value> {
        let main = self.cfg.policy.main_tools;
        let main_hub = if main { self.main_hub_any() } else { None };
        let full_auto_enabler = main_hub.as_ref().and_then(|hub| hub.full_auto_enabled_by());
        let effective_level = if worker_call {
            self.worker_authority().ok().map(|a| a.principal.level)
        } else {
            self.prompting_level()
                .or_else(|| full_auto_enabler.as_ref().map(|p| p.level))
        };
        let level_satisfied = effective_level.is_some_and(|level| level >= required_level);
        // The approval mode is read once so a concurrent mode switch cannot split the decision.
        let auto_mode = match main_hub {
            Some(hub) if main && name != "admin_tokens" && level_satisfied => {
                let mode = hub.approval_mode();
                let allowed = if worker_call {
                    matches!(
                        mode,
                        crate::main_agent::MainApprovalMode::AutoAll
                            | crate::main_agent::MainApprovalMode::FullAuto
                    )
                } else {
                    mode.allows(name, policy_args)
                };
                allowed.then_some(mode)
            }
            _ => None,
        };
        if let Some(mode) = auto_mode {
            let mut detail = json!({
                "tool": name,
                "summary": truncate_detail(summary),
                "allowed": true,
                "by": if mode == crate::main_agent::MainApprovalMode::FullAuto {
                    "auto:full-auto"
                } else {
                    "policy"
                },
                "source": format!("main-mode:{mode}"),
                "on_behalf_of": self.on_behalf_of(),
            });
            if mode == crate::main_agent::MainApprovalMode::FullAuto
                && let Some(ref enabler) = full_auto_enabler
                && let Some(obj) = detail.as_object_mut()
            {
                obj.insert("mode_enabled_by".to_string(), json!(enabler.token_name));
            }
            self.admin.audit.ok(
                "admin_agent.approval",
                self.audit_actor(),
                Some(name.to_string()),
                detail,
            );
            return Ok(format!("auto:{mode}"));
        }

        let req_id = format!(
            "apr_{}",
            self.next_approval_id.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = oneshot::channel::<ApprovalDecision>();
        {
            let mut pending = self
                .pending_approvals
                .lock()
                .expect("pending_approvals lock poisoned");
            pending.insert(
                req_id.clone(),
                PendingApprovalEntry {
                    view: PendingApprovalView {
                        req_id: req_id.clone(),
                        tool: name.to_string(),
                        summary: summary.to_string(),
                        args: view_args.clone(),
                        required_level,
                    },
                    reply: tx,
                },
            );
        }

        self.emit(json!({
            "kind": "approval_request",
            "req_id": req_id,
            "tool": name,
            "summary": summary,
            "args": view_args,
            "required_level": required_level,
        }));

        let wait_res = tokio::time::timeout(APPROVAL_TIMEOUT, rx).await;
        {
            let mut pending = self
                .pending_approvals
                .lock()
                .expect("pending_approvals lock poisoned");
            pending.remove(&req_id);
        }
        let (allowed, resolved_by, resolved_source) = match &wait_res {
            Ok(Ok(dec)) => (dec.allowed, dec.by.clone(), dec.source.clone()),
            Ok(Err(_)) => (false, "system".to_string(), "cancelled".to_string()),
            Err(_) => (false, "system".to_string(), "timeout".to_string()),
        };
        let timed_out = wait_res.is_err();
        let cancelled = matches!(wait_res, Ok(Err(_)));
        self.admin.audit.record(
            "admin_agent.approval",
            if allowed {
                AuditOutcome::Ok
            } else {
                AuditOutcome::Denied
            },
            self.audit_actor(),
            Some(name.to_string()),
            json!({
                "tool": name,
                "summary": truncate_detail(summary),
                "allowed": allowed,
                "timed_out": timed_out,
                "cancelled": cancelled,
                "req_id": req_id,
                "by": resolved_by,
                "source": resolved_source,
                "on_behalf_of": self.on_behalf_of(),
            }),
            (!allowed).then(|| {
                if timed_out {
                    "approval timed out".to_string()
                } else if cancelled {
                    "cancelled (agent reset)".to_string()
                } else {
                    "denied by operator".to_string()
                }
            }),
        );
        self.emit(json!({
            "kind": "approval_resolved",
            "req_id": req_id,
            "allowed": allowed,
            "by": resolved_by,
            "source": resolved_source,
        }));

        if !allowed {
            let msg = if timed_out {
                "Approval timed out waiting for a human operator."
            } else if cancelled {
                "Approval cancelled (agent turn cancelled or session reset)."
            } else {
                "Action denied by operator."
            };
            self.emit(json!({
                "kind": "tool",
                "name": name,
                "summary": msg,
                "is_error": true,
            }));
            return Err(json!({
                "output": msg,
                "isError": true,
            }));
        }
        Ok(format!("approval:{req_id}"))
    }

    /// Records a refused worker call (audit + event) and builds its error result. The message is
    /// redacted; it never carries worker output (see [`format_untrusted_worker_report`]).
    fn refuse_worker_call(&self, name: &str, summary: &str, msg: &str) -> Value {
        let msg = workspace::sanitize_event_text(msg, 600);
        self.audit_agent_refusal(name, summary, &msg);
        self.emit(json!({
            "kind": "tool",
            "name": name,
            "summary": msg,
            "is_error": true,
        }));
        json!({ "output": msg, "isError": true })
    }

    /// Appends steering messages queued for this turn to a tool result. Main drains only through
    /// the hub's identity-filtered view (and fails closed without a hub); the ordinary Admin
    /// agent keeps its own inbox.
    fn append_steers(&self, name: &str, output: &mut String) {
        if name == "inbox" {
            return;
        }
        let steers = if self.cfg.policy.main_tools {
            match self.main_hub_any() {
                Some(hub) => hub.drain_turn_steers(),
                None => Vec::new(),
            }
        } else {
            self.inbox.drain_steers()
        };
        if steers.is_empty() {
            return;
        }
        for msg in &steers {
            eprintln!(
                "[admin-agent] inbox steer injected: id={} from={} tool={} preview={}",
                msg.id,
                msg.from,
                name,
                harness_core::inbox::format_redacted_preview(msg, 80)
            );
        }
        if !self.cfg.policy.main_tools
            && let Some(hub) = self.main_hub()
        {
            hub.on_inbox_changed();
        }
        let block = harness_core::inbox::format_steer_injection(&steers);
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&block);
    }

    /// Strict worker-call path shared by direct `worker_*` proxies and Main's nested
    /// `fleet(action="tool" | "exec")`: admit and pin, preflight, approve, re-verify, dispatch.
    ///
    /// Every input, authorization, offline and worker-policy failure is returned before any
    /// approval can exist. Authority is captured from the trusted principal, never from `args`.
    async fn handle_worker_call(
        &self,
        name: &str,
        route: WorkerRoute,
        args: &Value,
        epoch: u64,
        turn_gen: u64,
    ) -> Result<Value, (i64, String)> {
        let state = Arc::clone(&self.admin.fleet);
        let raw_summary = workspace::sanitize_event_text(
            &summarize_admin_call(name, &workspace::redact_args(args)),
            180,
        );
        if !self.worker_call_is_current(epoch, turn_gen) {
            return Ok(self.refuse_worker_call(name, &raw_summary, self.stale_message(epoch)));
        }
        let authority = match self.worker_authority() {
            Ok(authority) => authority,
            Err(err) => {
                return Ok(self.refuse_worker_call(name, &raw_summary, &format!("{err:#}")));
            }
        };
        let call = match route {
            WorkerRoute::Proxy(spec) => WorkerCall::Proxy { spec, args },
            WorkerRoute::FleetTool => WorkerCall::FleetTool { args },
            WorkerRoute::FleetExec => WorkerCall::FleetExec { args },
        };
        let mut prepared = match workspace::prepare_worker(&state, &authority, call) {
            Ok(prepared) => prepared,
            Err(denied) => {
                return Ok(self.refuse_worker_call(name, &raw_summary, &denied.to_string()));
            }
        };
        let summary = workspace::summarize_prepared(name, &prepared);

        // Offline, draining, unsupported and worker-policy-denied calls fail here, before any
        // approval prompt. The text may echo a hostile worker response, so it is enveloped.
        if let Err(denied) = preflight_worker_call(&state, &prepared).await {
            let text = denied.to_string();
            self.audit_agent_refusal(name, &summary, &workspace::sanitize_event_text(&text, 200));
            self.emit(json!({
                "kind": "tool",
                "name": name,
                "summary": summary,
                "is_error": true,
            }));
            return Ok(json!({
                "output": format_untrusted_worker_report(&text),
                "isError": true,
            }));
        }

        // The preflight round-trip can outlive the turn or the principal: re-verify before any
        // approval can be raised.
        if !self.worker_call_is_current(epoch, turn_gen) {
            return Ok(self.refuse_worker_call(name, &summary, self.stale_message(epoch)));
        }
        match self.worker_authority() {
            Ok(fresh) if workspace::same_authority(&fresh, prepared.authority()) => {}
            _ => return Ok(self.refuse_worker_call(name, &summary, AUTHORITY_CHANGED_MSG)),
        }

        if let Some(required_level) = workspace::approval_level(&prepared) {
            let view_args = workspace::approval_view(&prepared);
            match self
                .run_approval_gate(
                    name,
                    &view_args,
                    view_args.clone(),
                    &summary,
                    required_level,
                    true,
                )
                .await
            {
                Ok(receipt) => prepared.attach_approval_receipt(receipt),
                Err(denied) => return Ok(denied),
            }
        }

        // Nothing approved or admitted before a wait survives a session reset, a superseded or
        // cancelled turn, or a change of the principal that owns the turn.
        if !self.worker_call_is_current(epoch, turn_gen) {
            return Ok(self.refuse_worker_call(name, &summary, self.stale_message(epoch)));
        }
        match self.worker_authority() {
            Ok(fresh) if workspace::same_authority(&fresh, prepared.authority()) => {}
            _ => return Ok(self.refuse_worker_call(name, &summary, AUTHORITY_CHANGED_MSG)),
        }

        let target = match self.fleet_client_target() {
            Ok(target) => target,
            Err(err) => {
                return Ok(self.refuse_worker_call(name, &summary, &format!("{err:#}")));
            }
        };
        // Server-plane `Guarded` dispatch without a workspace; `any_failed` and every denial
        // surface as an error result, and all of its text is untrusted worker material.
        let result = workspace::dispatch_guarded(state, target, prepared).await;
        let is_error = result.is_error;
        let mut output = format_untrusted_worker_report(&result.output);
        if self.worker_call_is_current(epoch, turn_gen) {
            self.append_steers(name, &mut output);
        }
        self.emit(json!({
            "kind": "tool",
            "name": name,
            "summary": summary,
            "is_error": is_error,
        }));
        Ok(json!({ "output": output, "isError": is_error }))
    }

    pub(super) fn fleet_client_target(&self) -> Result<FleetClientTarget> {
        let token = self.get_or_mint_internal_ctl_token()?;
        Ok(FleetClientTarget {
            server: loopback_dial_addr(
                self.admin
                    .fleet
                    .internal_fleet_addr
                    .get()
                    .unwrap_or(&self.cfg.fleet_addr),
            ),
            token: Some(token),
            tls: self.cfg.fleet_tls.clone(),
        })
    }

    pub(super) async fn exec_ask_human(&self, args: &Value) -> Result<String> {
        let question = require_nonempty_str(args, "question", "ask_human")?;
        let options_val = args
            .get("options")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("ask_human requires non-empty 'options' array"))?;
        let options: Vec<String> = options_val
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if options.is_empty() || options.len() > 8 {
            bail!("ask_human requires 1..=8 non-empty string options");
        }
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(120)
            .clamp(5, 3600);
        let target = match args.get("chat_id").and_then(Value::as_i64) {
            Some(chat_id) => crate::telegram::Target::Chat {
                chat_id,
                thread_id: None,
            },
            None => crate::telegram::Target::ApprovalAdmins,
        };
        let hub = self
            .admin
            .telegram_hub()
            .ok_or_else(|| anyhow!("Telegram bridge is not active on this server"))?;
        let opt_refs: Vec<&str> = options.iter().map(String::as_str).collect();
        let ans = hub
            .ask(
                target,
                question,
                &opt_refs,
                Duration::from_secs(timeout_secs),
            )
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok(serde_json::to_string(&ans)?)
    }

    pub(super) fn exec_admin_connections(&self, args: &Value) -> Result<String> {
        let action = normalized_action(args)?;
        match action.as_str() {
            "list" => {
                let conns = self.admin.list_connections();
                Ok(serde_json::to_string_pretty(&conns)?)
            }
            "disconnect" => {
                let conn_id = args.get("conn_id").and_then(Value::as_u64).ok_or_else(|| {
                    anyhow!("admin_connections disconnect requires integer 'conn_id'")
                })?;
                let res = if self.admin.disconnect_connection(conn_id) {
                    Ok(format!("Disconnected connection {conn_id}."))
                } else {
                    Err(anyhow!("connection {conn_id} not found"))
                };
                self.audit_mutation(
                    "conn.disconnect",
                    Some(format!("conn:{conn_id}")),
                    json!({ "conn_id": conn_id }),
                    &res,
                );
                res
            }
            other => {
                bail!("unknown admin_connections action `{other}`; expected 'list' or 'disconnect'")
            }
        }
    }

    pub(super) fn get_or_mint_internal_ctl_token(&self) -> Result<String> {
        let mut guard = self
            .internal_ctl_token
            .lock()
            .expect("internal_ctl_token lock poisoned");
        if let Some(ref tok) = *guard {
            return Ok(tok.clone());
        }
        let tok = if self.cfg.policy.main_tools {
            self.admin.tokens.register_internal_main_ctl_token()?
        } else {
            self.admin.tokens.register_internal_ctl_token()?
        };
        *guard = Some(tok.clone());
        Ok(tok)
    }

    pub(super) async fn exec_fleet(&self, args: &Value) -> Result<String> {
        let action = normalized_action(args)?;
        // Defence in depth: Main's `exec`/`tool` are admitted, pinned and dispatched through
        // `handle_worker_call` only; this legacy executor must never serve them.
        if self.cfg.policy.main_tools && matches!(action.as_str(), "exec" | "tool") {
            bail!("fleet {action} must go through the strict worker admission path");
        }
        let target = self.fleet_client_target()?;

        match action.as_str() {
            "list" => {
                let selector = optional_nonempty_str(args, "selector");
                let snap = fetch_fleet_list(&target, selector).await?;
                Ok(format_fleet_list(&snap, selector))
            }
            "exec" => {
                let selector = require_nonempty_str(args, "selector", "fleet exec")?;
                let command = require_nonempty_str(args, "command", "fleet exec")?;
                let cwd = optional_nonempty_str(args, "cwd");
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(30_000)
                    .clamp(100, 300_000);
                let parallel = args
                    .get("parallel")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(64)
                    .clamp(1, 128);
                let (report, any_failed) =
                    call_fleet_exec(&target, selector, command, cwd, timeout_ms, parallel).await?;
                // A failed fanout is an error; the caller envelopes it once as worker text.
                if any_failed {
                    return Err(anyhow!("{report}"));
                }
                Ok(format_untrusted_worker_report(&report))
            }
            "tool" => {
                let selector = require_nonempty_str(args, "selector", "fleet tool")?;
                let tool_name = require_nonempty_str(args, "tool_name", "fleet tool")?;
                let tool_args = args.get("tool_args").cloned().unwrap_or_else(|| json!({}));
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(30_000)
                    .clamp(100, 300_000);
                let parallel = args
                    .get("parallel")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(64)
                    .clamp(1, 128);
                let (report, any_failed) = call_fleet_tool(
                    &target, selector, tool_name, tool_args, timeout_ms, parallel,
                )
                .await?;
                if any_failed {
                    return Err(anyhow!("{report}"));
                }
                Ok(format_untrusted_worker_report(&report))
            }
            "prompt" => {
                let selector = require_nonempty_str(args, "selector", "fleet prompt")?;
                let prompt = require_nonempty_str(args, "prompt", "fleet prompt")?;
                let backend = optional_nonempty_str(args, "backend");
                let model = optional_nonempty_str(args, "model");
                let reasoning = optional_nonempty_str(args, "reasoning");
                let timeout_secs = match args.get("timeout_ms").and_then(Value::as_u64) {
                    Some(0) => 0,
                    Some(ms) => ms.div_ceil(1000).max(1),
                    None => 1800,
                };
                call_fleet_prompt(
                    &target,
                    selector,
                    prompt,
                    backend,
                    model,
                    reasoning,
                    timeout_secs,
                    30,
                    None,
                )
                .await
            }
            other => bail!(
                "unknown fleet action `{other}`; expected 'list', 'exec', 'tool', or 'prompt'"
            ),
        }
    }
}
