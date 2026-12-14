use harness_core::fleet::redact::redact_secrets;

use super::helpers::validate_admin_tool_args;
use super::*;

impl AdminAgent {
    #[cfg(test)]
    pub(crate) async fn handle_admin_tool_call_for_test(
        &self,
        params: &Value,
    ) -> Result<Value, (i64, String)> {
        self.handle_admin_tool_call(params).await
    }

    pub(super) async fn handle_admin_tool_call(
        &self,
        params: &Value,
    ) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing 'name' parameter".to_string()))?;
        let epoch = self.session_epoch.load(Ordering::SeqCst);
        let main = self.cfg.policy.main_tools;
        let is_ask_human = name == ASK_HUMAN_TOOL_NAME && self.cfg.policy.enable_ask_human;
        let known = if main {
            MAIN_TOOL_NAMES.contains(&name)
        } else {
            ADMIN_TOOL_NAMES.contains(&name)
                || name == "inbox"
                || is_ask_human
                || (name == TELEGRAM_TOOL_NAME && self.admin.telegram_hub().is_some())
        };
        if !known {
            let msg = format!("unknown admin tool: {name}");
            self.emit(json!({
                "kind": "tool",
                "name": name,
                "summary": msg,
                "is_error": true,
            }));
            return Ok(json!({ "output": msg, "isError": true }));
        }
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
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
        if let Some(required_level) = gate {
            // G11: `--admin-agent-autoapprove` covers only strictly read-only tool calls;
            // anything else (fleet exec / prompt / writes / token mutations) always needs a
            // human approval, so the agent can never run commands unattended.
            // The one exception is the Main Agent's orchestration tools under a
            // human-selected `MainApprovalMode`: when a human prompter is present,
            // auto-approval never exceeds the prompting principal's level (even under
            // `full-auto`), whereas system/internal turns without a prompting principal
            // under Admin-enabled `full-auto` use the enabling Admin principal's level.
            let main_hub = if main {
                self.main_hub().or_else(|| self.admin.fleet.main_hub())
            } else {
                None
            };
            let full_auto_enabler = main_hub.as_ref().and_then(|hub| hub.full_auto_enabled_by());
            let effective_level = self
                .prompting_level()
                .or_else(|| full_auto_enabler.as_ref().map(|p| p.level));
            let level_satisfied = effective_level.is_some_and(|level| level >= required_level);
            let auto_mode = if main && name != "admin_tokens" && level_satisfied {
                main_hub
                    .filter(|hub| hub.should_auto_approve_tool(name, &args))
                    .map(|hub| hub.approval_mode())
            } else {
                None
            };
            if let Some(mode) = auto_mode {
                let mut detail = json!({
                    "tool": name,
                    "summary": truncate_detail(&summary),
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
            } else {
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
                                summary: summary.clone(),
                                args: args.clone(),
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
                    "args": args,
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
                        "summary": truncate_detail(&summary),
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
                    return Ok(json!({
                        "output": msg,
                        "isError": true,
                    }));
                }
            }
        }

        // An approval granted to a session that has since been dropped authorizes nothing.
        if self.session_epoch.load(Ordering::SeqCst) != epoch {
            let msg = "The agent session was restarted; the action was not executed.";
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
                let res = harness_agent::tools::inbox::run_inbox(&self.inbox, &args);
                if let Some(hub) = self.main_hub() {
                    hub.on_inbox_changed();
                }
                if res.is_error {
                    Err(anyhow!("{}", res.output))
                } else {
                    Ok(res.output)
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
            _ => Err(anyhow!("unknown admin tool: {name}")),
        };

        let (mut output, is_error) = match exec_res {
            Ok(out) if name == "fleet" => (redact_secrets(&out), false),
            Ok(out) => (out, false),
            Err(err) => (redact_secrets(&format!("{err:#}")), true),
        };

        if name != "inbox" {
            let steers = self.inbox.drain_steers();
            if !steers.is_empty() {
                for msg in &steers {
                    eprintln!(
                        "[admin-agent] inbox steer injected: id={} from={} tool={} preview={}",
                        msg.id,
                        msg.from,
                        name,
                        harness_core::inbox::format_redacted_preview(msg, 80)
                    );
                }
                if let Some(hub) = self.main_hub() {
                    hub.on_inbox_changed();
                }
                let block = harness_core::inbox::format_steer_injection(&steers);
                if !output.is_empty() {
                    output.push_str("\n\n");
                }
                output.push_str(&block);
            }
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
        let token = self.get_or_mint_internal_ctl_token()?;
        let target = FleetClientTarget {
            server: loopback_dial_addr(
                self.admin
                    .fleet
                    .internal_fleet_addr
                    .get()
                    .unwrap_or(&self.cfg.fleet_addr),
            ),
            token: Some(token),
            tls: self.cfg.fleet_tls.clone(),
        };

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
                let (report, _) =
                    call_fleet_exec(&target, selector, command, cwd, timeout_ms, parallel).await?;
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
                let (report, _) = call_fleet_tool(
                    &target, selector, tool_name, tool_args, timeout_ms, parallel,
                )
                .await?;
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
