//! `/dangerously-skip-permissions` (alias `/yolo`): temporary in-memory YOLO mode for a
//! project or the Main Agent.
//!
//! Security contract (`AGENTS.md` §3):
//! - Private Admin DM ONLY (`chat_id > 0` and `AdminLevel::Admin`). Any unauthorized, group, or
//!   `Notify` caller receives no reply and is audited as `tg.denied`.
//! - Enabling requires a 60-second inline step-up confirmation button with a second auth check on
//!   callback execution. Disabling (`off`) is a safe downgrade and executes directly for an
//!   authorized private Admin DM.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::MainApprovalMode;
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::dispatch::post_step_up_confirm;
use crate::telegram::interact::PendingAction;

pub(crate) const DEFAULT_YOLO_TTL_MINS: u64 = 30;
pub(crate) const MIN_YOLO_TTL_MINS: u64 = 1;
pub(crate) const MAX_YOLO_TTL_MINS: u64 = 240;

const USAGE: &str = "<code>/dangerously-skip-permissions &lt;project_id|main&gt; [ttl_dk|off]</code>\n\
    <code>/yolo &lt;project_id|main&gt; [ttl_dk|off]</code> (1–240 dk, default 30)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YoloTarget {
    Main,
    Project(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YoloAction {
    Enable { ttl_mins: u64 },
    Disable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YoloCommand {
    pub target: YoloTarget,
    pub action: YoloAction,
}

/// Parses the arguments after `/dangerously-skip-permissions` or `/yolo`.
pub(crate) fn parse_yolo_args(args: &str) -> Result<YoloCommand, String> {
    let parts: Vec<&str> = args.split_whitespace().collect();
    let (target_raw, arg) = match parts.as_slice() {
        [target] => (*target, None),
        [target, arg] => (*target, Some(*arg)),
        _ => return Err("Invalid arguments.".to_string()),
    };
    let target = if target_raw == "main" {
        YoloTarget::Main
    } else {
        YoloTarget::Project(target_raw.to_string())
    };
    let action = match arg {
        None => YoloAction::Enable {
            ttl_mins: DEFAULT_YOLO_TTL_MINS,
        },
        Some(raw) if raw.eq_ignore_ascii_case("off") => YoloAction::Disable,
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!(
                    "Invalid TTL in minutes (expected {MIN_YOLO_TTL_MINS}..={MAX_YOLO_TTL_MINS} or off): {raw}"
                ));
            }
            let mins = raw
                .parse::<u64>()
                .ok()
                .filter(|m| (MIN_YOLO_TTL_MINS..=MAX_YOLO_TTL_MINS).contains(m));
            let Some(ttl_mins) = mins else {
                return Err(format!(
                    "TTL must be between {MIN_YOLO_TTL_MINS} and {MAX_YOLO_TTL_MINS} minutes: {raw}"
                ));
            };
            YoloAction::Enable { ttl_mins }
        }
    };
    Ok(YoloCommand { target, action })
}

fn allowed(principal: &TgPrincipal) -> bool {
    principal.level >= AdminLevel::Admin && principal.chat_id > 0
}

fn deny(hub: &TelegramHub, principal: &TgPrincipal, stage: &str) {
    hub.core.audit.denied(
        "tg.denied",
        principal.audit_actor(),
        None,
        json!({ "command": "yolo", "stage": stage, "chat_id": principal.chat_id }),
        "admin + private chat required",
    );
}

pub(crate) async fn handle_yolo(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    if !allowed(principal) {
        deny(hub, principal, "request");
        return;
    }
    let reply_to = Some(reply_to);
    let cmd = match parse_yolo_args(args) {
        Ok(cmd) => cmd,
        Err(msg) => {
            let html = format!("❌ {}\n{USAGE}", hub.safe_html(&msg));
            let _ = hub
                .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
                .await;
            return;
        }
    };

    match &cmd.target {
        YoloTarget::Project(id) => {
            if hub.core.fleet.projects.get(id).is_none() {
                let html = format!(
                    "❌ Unknown project: <code>{}</code>\n{USAGE}",
                    hub.safe_html(id)
                );
                let _ = hub
                    .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
                    .await;
                return;
            }
        }
        YoloTarget::Main => {
            if hub.core.fleet.main_hub().is_none() {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        "❌ The Main Agent is not running.".to_string(),
                        None,
                    )
                    .await;
                return;
            }
        }
    }

    match cmd.action {
        YoloAction::Disable => {
            let html = execute_yolo_disable(hub, principal, cmd.target);
            let _ = hub
                .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
                .await;
        }
        YoloAction::Enable { ttl_mins } => {
            let (summary, html) = match &cmd.target {
                YoloTarget::Project(id) => (
                    format!("Enable YOLO mode for project `{id}` for {ttl_mins} min"),
                    format!(
                        "⚠️ <b>Confirm YOLO Mode (60s)</b>\n\
                         <b>Target:</b> project <code>{}</code>\n\
                         <b>Duration:</b> {ttl_mins} min\n\
                         <b>Effect:</b> <code>auto-all</code> + <code>net: on</code> + <code>podman: on</code> + <code>git: on</code> (in-memory only; server restart clears it).",
                        hub.safe_html(id)
                    ),
                ),
                YoloTarget::Main => (
                    format!("Enable YOLO mode for Main Agent for {ttl_mins} min"),
                    format!(
                        "⚠️ <b>Confirm YOLO Mode (60s)</b>\n\
                         <b>Target:</b> <code>main</code>\n\
                         <b>Duration:</b> {ttl_mins} min\n\
                         <b>Effect:</b> Main Agent <code>auto-all</code> (reverts to <code>ask</code> after {ttl_mins} min or on restart). \
                         <code>provision</code>, <code>update_request</code>, account mutations &amp; token creation still require human approval."
                    ),
                ),
            };
            post_step_up_confirm(
                hub,
                principal,
                reply_to,
                PendingAction::YoloEnable {
                    target: cmd.target,
                    ttl_mins,
                },
                summary,
                html,
            )
            .await;
        }
    }
}

fn execute_yolo_disable(hub: &TelegramHub, principal: &TgPrincipal, target: YoloTarget) -> String {
    match target {
        YoloTarget::Project(project_id) => {
            match hub.core.fleet.projects.disable_yolo(&project_id) {
                Ok(was_active) => {
                    hub.core.audit.ok(
                        "tg.yolo.disable",
                        principal.audit_actor(),
                        Some(project_id.clone()),
                        json!({ "target": "project", "was_active": was_active }),
                    );
                    if was_active {
                        format!(
                            "✅ YOLO disabled for project <code>{}</code> (reverted to configured permission &amp; escape policy).",
                            hub.safe_html(&project_id)
                        )
                    } else {
                        format!(
                            "ℹ️ Project <code>{}</code> had no active YOLO override.",
                            hub.safe_html(&project_id)
                        )
                    }
                }
                Err((_, msg)) => format!("❌ {}", hub.safe_html(&msg)),
            }
        }
        YoloTarget::Main => {
            hub.bump_yolo_main_gen();
            let Some(main) = hub.core.fleet.main_hub() else {
                return "❌ The Main Agent is not running.".to_string();
            };
            let previous = main.approval_mode();
            if previous != MainApprovalMode::Ask
                && let Err(err) = main.set_approval_mode(MainApprovalMode::Ask)
            {
                return format!(
                    "❌ Could not revert Main Agent mode: {}",
                    hub.safe_html(&format!("{err:#}"))
                );
            }
            hub.core.audit.ok(
                "tg.yolo.disable",
                principal.audit_actor(),
                None,
                json!({
                    "target": "main",
                    "previous": previous,
                    "new": MainApprovalMode::Ask,
                }),
            );
            "✅ Main Agent YOLO disabled: approval mode set to <b>ask</b>.".to_string()
        }
    }
}

/// Applies a confirmed YOLO enable. The confirming principal is re-checked here; `None` means it
/// was refused and nothing must be sent.
pub(crate) fn execute_yolo_enable(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    target: YoloTarget,
    ttl_mins: u64,
) -> Option<String> {
    if !allowed(principal) {
        deny(hub, principal, "confirm");
        return None;
    }
    if !(MIN_YOLO_TTL_MINS..=MAX_YOLO_TTL_MINS).contains(&ttl_mins) {
        return Some("❌ Invalid TTL in minutes.".to_string());
    }
    let ttl_secs = ttl_mins.saturating_mul(60);

    Some(match target {
        YoloTarget::Project(project_id) => {
            let approved_by = format!("tg:{}", principal.user_id);
            match hub.core.fleet.projects.enable_yolo(
                &project_id,
                ttl_secs,
                &approved_by,
                now_unix(),
            ) {
                Ok(expires_at) => {
                    hub.core.audit.ok(
                        "tg.yolo.enable",
                        principal.audit_actor(),
                        Some(project_id.clone()),
                        json!({
                            "target": "project",
                            "ttl_mins": ttl_mins,
                            "ttl_secs": ttl_secs,
                            "expires_at": expires_at,
                        }),
                    );
                    format!(
                        "🔥 YOLO enabled for project <code>{}</code> for <b>{ttl_mins} min</b> \
                         (<code>auto-all</code>, <code>net: on</code>, <code>podman: on</code>, <code>git: on</code>; \
                         in-memory only — server restart clears it).",
                        hub.safe_html(&project_id)
                    )
                }
                Err((_, msg)) => format!("❌ {}", hub.safe_html(&msg)),
            }
        }
        YoloTarget::Main => {
            let Some(main) = hub.core.fleet.main_hub() else {
                return Some("❌ The Main Agent is not running.".to_string());
            };
            if let Err(err) = main.set_approval_mode(MainApprovalMode::AutoAll) {
                return Some(format!(
                    "❌ Could not set Main Agent mode: {}",
                    hub.safe_html(&format!("{err:#}"))
                ));
            }
            hub.core.audit.ok(
                "tg.yolo.enable",
                principal.audit_actor(),
                None,
                json!({
                    "target": "main",
                    "mode": MainApprovalMode::AutoAll,
                    "ttl_mins": ttl_mins,
                    "ttl_secs": ttl_secs,
                }),
            );

            let generation = hub.bump_yolo_main_gen();
            let hub_timer = Arc::clone(hub);
            let actor = principal.audit_actor();
            let mut sd = hub.subscribe_shutdown();
            tokio::spawn(async move {
                let sleep = tokio::time::sleep(Duration::from_secs(ttl_secs));
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        _ = sd.changed() => {
                            if *sd.borrow() {
                                return;
                            }
                        }
                        _ = &mut sleep => break,
                    }
                }
                if hub_timer.yolo_main_gen() != generation {
                    return;
                }
                let Some(main) = hub_timer.core.fleet.main_hub() else {
                    return;
                };
                if main.approval_mode() == MainApprovalMode::AutoAll {
                    if let Err(err) = main.set_approval_mode(MainApprovalMode::Ask) {
                        eprintln!("[telegram] failed to revert main YOLO mode to ask: {err:#}");
                        return;
                    }
                    hub_timer.core.audit.ok(
                        "tg.yolo.expired",
                        actor,
                        None,
                        json!({
                            "target": "main",
                            "reverted_to": MainApprovalMode::Ask,
                            "ttl_mins": ttl_mins,
                        }),
                    );
                }
            });

            format!(
                "🔥 YOLO enabled for <code>main</code> for <b>{ttl_mins} min</b> \
                 (mode: <code>auto-all</code>; reverts to <code>ask</code> after {ttl_mins} min or on restart).\n\
                 ℹ️ Note: <code>provision</code>, <code>update_request</code>, account mutations &amp; token creation still require human approval."
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_yolo_default_ttl_bounds_and_off() {
        assert_eq!(
            parse_yolo_args("proj-a"),
            Ok(YoloCommand {
                target: YoloTarget::Project("proj-a".to_string()),
                action: YoloAction::Enable { ttl_mins: 30 },
            })
        );
        assert_eq!(
            parse_yolo_args("main"),
            Ok(YoloCommand {
                target: YoloTarget::Main,
                action: YoloAction::Enable { ttl_mins: 30 },
            })
        );
        assert_eq!(
            parse_yolo_args("proj-a 1"),
            Ok(YoloCommand {
                target: YoloTarget::Project("proj-a".to_string()),
                action: YoloAction::Enable { ttl_mins: 1 },
            })
        );
        assert_eq!(
            parse_yolo_args("main 240"),
            Ok(YoloCommand {
                target: YoloTarget::Main,
                action: YoloAction::Enable { ttl_mins: 240 },
            })
        );
        assert_eq!(
            parse_yolo_args("proj-a off"),
            Ok(YoloCommand {
                target: YoloTarget::Project("proj-a".to_string()),
                action: YoloAction::Disable,
            })
        );
        assert_eq!(
            parse_yolo_args("main OFF"),
            Ok(YoloCommand {
                target: YoloTarget::Main,
                action: YoloAction::Disable,
            })
        );
    }

    #[test]
    fn rejects_invalid_yolo_args() {
        for bad in [
            "",
            "   ",
            "proj-a 0",
            "main 0",
            "proj-a -1",
            "proj-a -30",
            "proj-a 241",
            "main 999",
            "proj-a +10",
            "proj-a 10.5",
            "proj-a abc",
            "proj-a 30 extra",
            "main off extra",
        ] {
            assert!(parse_yolo_args(bad).is_err(), "{bad}");
        }
    }
}
