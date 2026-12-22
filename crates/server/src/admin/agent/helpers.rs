use harness_core::fleet::redact::redact_secrets;

use super::*;

pub(super) async fn cleanup_failed_spawn(child: &mut Child, mut tasks: Vec<JoinHandle<()>>) {
    for task in tasks.drain(..) {
        task.abort();
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(super) fn push_ring_event(buf: &mut VecDeque<AdminAgentEvent>, ev: AdminAgentEvent) {
    if buf.len() >= EVENT_RING_CAPACITY {
        buf.pop_front();
    }
    buf.push_back(ev);
}

pub(super) fn startup_timeout(program: &str) -> Duration {
    if let Ok(raw) = std::env::var("MINI_HARNESS_STARTUP_TIMEOUT_SECS")
        && let Ok(secs) = raw.trim().parse::<u64>()
        && secs > 0
    {
        return Duration::from_secs(secs);
    }
    let default_secs = if matches!(program, "npx" | "bunx") {
        45
    } else {
        20
    };
    Duration::from_secs(default_secs)
}

/// True for any non-read-only `admin_tokens` call (create/freeze/unfreeze/revoke/unknown).
pub(super) fn is_token_mutation(name: &str, args: &Value) -> bool {
    name == "admin_tokens" && !is_admin_tool_read_only(name, args)
}

pub(super) fn normalized_action(args: &Value) -> Result<String> {
    match args.get("action") {
        None | Some(Value::Null) => Ok("list".to_string()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok("list".to_string())
            } else {
                Ok(trimmed.to_ascii_lowercase())
            }
        }
        Some(_) => bail!("'action' must be a string"),
    }
}

/// Pure argument validation for the non-orchestration admin tools, run BEFORE any approval is
/// created so a malformed call (e.g. `fleet {"action":"exec"}`) never reaches a human.
///
/// Mirrors exactly what `exec_fleet` / `exec_admin_connections` / `exec_admin_tokens` require
/// (the executors keep their own checks as defence in depth). Anything not covered here
/// (`telegram`, `ask_human`, unknown names, `admin_tokens rotate`) is left to the existing guards.
pub(super) fn validate_admin_tool_args(name: &str, args: &Value) -> Result<()> {
    match name {
        "fleet" => {
            let action = normalized_action(args)?;
            match action.as_str() {
                "list" => {}
                "exec" => {
                    require_nonempty_str(args, "selector", "fleet exec")?;
                    require_nonempty_str(args, "command", "fleet exec")?;
                }
                "tool" => {
                    require_nonempty_str(args, "selector", "fleet tool")?;
                    require_nonempty_str(args, "tool_name", "fleet tool")?;
                }
                "prompt" => {
                    require_nonempty_str(args, "selector", "fleet prompt")?;
                    require_nonempty_str(args, "prompt", "fleet prompt")?;
                }
                other => bail!(
                    "unknown fleet action `{other}`; expected 'list', 'exec', 'tool', or 'prompt'"
                ),
            }
        }
        "admin_connections" => {
            let action = normalized_action(args)?;
            match action.as_str() {
                "list" => {}
                "disconnect" => {
                    args.get("conn_id").and_then(Value::as_u64).ok_or_else(|| {
                        anyhow!("admin_connections disconnect requires integer 'conn_id'")
                    })?;
                }
                other => bail!(
                    "unknown admin_connections action `{other}`; expected 'list' or 'disconnect'"
                ),
            }
        }
        "admin_tokens" => {
            let action = normalized_action(args)?;
            match action.as_str() {
                "freeze" | "unfreeze" | "revoke" => {
                    require_nonempty_str(args, "id", &format!("admin_tokens {action}"))?;
                }
                // `list` needs nothing; the retired `create`/`rotate` and unknown actions are rejected by the
                // existing guard / executor (not narrowed here).
                _ => {}
            }
        }
        "tg_send" => crate::admin::tools::validate_tg_send_args(args)?,
        "telegram" => {
            if let Ok(action) = normalized_action(args)
                && action == crate::admin::tools::TELEGRAM_ACTION_SEND_DOCUMENT
            {
                crate::admin::tools::validate_telegram_send_document_args(args)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn optional_nonempty_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn require_nonempty_str<'a>(args: &'a Value, key: &str, ctx: &str) -> Result<&'a str> {
    optional_nonempty_str(args, key).with_context(|| format!("{ctx} requires non-empty '{key}'"))
}

pub(super) fn summarize_admin_call(name: &str, args: &Value) -> String {
    // Name and chat id lead, so a long note cannot push them out of the approval summary.
    let raw = match (args.get("name"), args.get("chat_id")) {
        (Some(who), Some(chat_id)) if name == "tg_contacts" => {
            format!("{name} add name={who} chat_id={chat_id}")
        }
        _ => format!("{name} {args}"),
    };
    let mut chars = raw.chars();
    let head: String = chars.by_ref().take(180).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

pub(super) fn format_fleet_list(snap: &FleetListSnapshot, selector: Option<&str>) -> String {
    let mut lines = Vec::new();
    if snap.workers.is_empty() {
        if selector.is_some() {
            lines.push("No workers matched.".to_string());
        } else {
            lines.push("No workers connected.".to_string());
        }
    } else {
        for w in &snap.workers {
            let tags = if w.tags.is_empty() {
                "-".to_string()
            } else {
                w.tags.join(",")
            };
            lines.push(format!(
                "{} ({}/{}) tags={} perm={} cwd={} status={} tasks={}/{}",
                w.id, w.os, w.arch, tags, w.permission, w.cwd, w.status, w.active_tasks, w.inflight
            ));
        }
    }
    lines.push(format!("ACP: {}/{}", snap.acp_active, snap.acp_max));
    lines.join("\n")
}

fn selected_response(option_id: &str) -> Value {
    json!({
        "outcome": {
            "outcome": "selected",
            "optionId": option_id
        }
    })
}

pub(super) fn allow_permission_response(options: &[PermissionOption]) -> Value {
    if let Some(opt) = options
        .iter()
        .find(|o| o.kind == "allow_once" || o.kind == "allow_always")
        .or_else(|| options.iter().find(|o| o.kind.starts_with("allow")))
        .or_else(|| options.first())
    {
        selected_response(&opt.option_id)
    } else {
        json!({ "outcome": { "outcome": "cancelled" } })
    }
}

pub(super) fn reject_permission_response(options: &[PermissionOption]) -> Value {
    if let Some(opt) = options
        .iter()
        .find(|o| o.kind == "reject_once")
        .or_else(|| {
            options
                .iter()
                .find(|o| o.kind.starts_with("reject") && !o.kind.contains("always"))
        })
    {
        selected_response(&opt.option_id)
    } else {
        json!({ "outcome": { "outcome": "cancelled" } })
    }
}

pub(super) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

/// G11 (neon review): worker-sourced `fleet exec`/`fleet tool` and `worker_*` output is
/// untrusted LLM input. Applied at the LLM boundary so raw `fleet/tool` ctl RPC results stay
/// untouched for programmatic callers. The body is redacted, any case-variant `</data` is
/// escaped, the UTF-8-safe cap is applied, and a complete `<data source="worker">` envelope
/// follows the banner. Worker-originated errors must pass through here too.
pub(super) fn format_untrusted_worker_report(report: &str) -> String {
    const HEAD: &str = "[untrusted worker output]\n<data source=\"worker\">\n";
    const TAIL: &str = "\n</data>";
    const MARKER: &str = "\n[output truncated]";
    let redacted = redact_secrets(report);
    let escaped = crate::knowledge::sanitize::escape_data_close(&redacted);
    // The whole formatted envelope (header, body, marker and closing tag) fits the cap.
    let framing = HEAD.len() + TAIL.len();
    if framing + escaped.len() <= ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES {
        return format!("{HEAD}{escaped}{TAIL}");
    }
    let budget = ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES.saturating_sub(framing + MARKER.len());
    let body = truncate_utf8_bytes(&escaped, budget);
    format!("{HEAD}{body}{MARKER}{TAIL}")
}
