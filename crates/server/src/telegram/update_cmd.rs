//! `/update`: shows the running version and starts a self-update behind a step-up confirmation.
//! Admin + private chat only; reachable from a human's message, never from an agent tool.

use std::sync::Arc;

use serde_json::json;

use crate::fleet::audit::AuditOutcome;
use crate::fleet::tokens::AdminLevel;
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::dispatch::post_step_up_confirm;
use crate::telegram::interact::PendingAction;
use crate::update::verify::is_sha256_hex;
use crate::update::{UpdateInitiator, UpdateMode, build_version_info, submit_update};

pub(crate) const USAGE: &str = "<code>/update</code>\n\
    <code>/update source [pull]</code>\n\
    <code>/update binary &lt;https-url|file&gt; &lt;sha256&gt; [&lt;worker-lite-src&gt; &lt;worker-lite-sha256&gt;]</code>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateCommand {
    Status,
    Request(UpdateMode),
}

/// Parses the text after `/update`.
pub(crate) fn parse_update_args(args: &str) -> Result<UpdateCommand, String> {
    let parts: Vec<&str> = args.split_whitespace().collect();
    match parts.as_slice() {
        [] => Ok(UpdateCommand::Status),
        ["source", flags @ ..] => {
            let mut pull = false;
            for flag in flags {
                match *flag {
                    "pull" => pull = true,
                    // Retired no-op: the web UI is gone, so there is no frontend build to skip.
                    "noweb" => {}
                    other => return Err(format!("Unknown option: {other}")),
                }
            }
            Ok(UpdateCommand::Request(UpdateMode::Source {
                pull,
                build_web: false,
            }))
        }
        ["binary", source, sha256] => binary(source, sha256, None),
        ["binary", source, sha256, wl_source, wl_sha256] => {
            binary(source, sha256, Some((wl_source, wl_sha256)))
        }
        _ => Err("Invalid arguments.".to_string()),
    }
}

fn binary(source: &str, sha256: &str, wl: Option<(&str, &str)>) -> Result<UpdateCommand, String> {
    if !is_sha256_hex(sha256) || wl.is_some_and(|(_, sha)| !is_sha256_hex(sha)) {
        return Err("sha256 must be 64 hex digits.".to_string());
    }
    Ok(UpdateCommand::Request(UpdateMode::Binary {
        source: source.to_string(),
        sha256: sha256.to_string(),
        worker_lite_source: wl.map(|w| w.0.to_string()),
        worker_lite_sha256: wl.map(|w| w.1.to_string()),
    }))
}

fn allowed(principal: &TgPrincipal) -> bool {
    principal.level >= AdminLevel::Admin && principal.chat_id > 0
}

async fn reply(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: Option<i64>,
    html: String,
) {
    let _ = hub
        .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
        .await;
}

pub(crate) async fn handle_update(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    let reply_to = Some(reply_to);
    if !allowed(principal) {
        hub.core.audit.record(
            "tg.update",
            AuditOutcome::Denied,
            principal.audit_actor(),
            None,
            json!({ "stage": "request" }),
            Some("admin + private chat required".to_string()),
        );
        reply(
            hub,
            principal,
            reply_to,
            "❌ /update is only available to Admins in a private chat.".to_string(),
        )
        .await;
        return;
    }
    let settings = hub
        .core
        .fleet
        .main_hub()
        .and_then(|main| main.update_settings());
    match parse_update_args(args) {
        Err(msg) => {
            reply(
                hub,
                principal,
                reply_to,
                format!("❌ {}\n{USAGE}", hub.safe_html(&msg)),
            )
            .await;
        }
        Ok(UpdateCommand::Status) => {
            let info = build_version_info();
            let mut html = format!(
                "🔄 <b>mini_harness</b> <code>{}</code> (<code>{}</code>)",
                hub.safe_html(info["version"].as_str().unwrap_or("unknown")),
                hub.safe_html(info["git_sha"].as_str().unwrap_or("unknown")),
            );
            match settings {
                Some((cfg, _)) => html.push_str(&format!(
                    "\nSource: <code>{}</code> ({}/{}, pull {})",
                    hub.safe_html(&cfg.source_repo),
                    hub.safe_html(&cfg.git_remote),
                    hub.safe_html(&cfg.git_branch),
                    if cfg.allow_pull {
                        "allowed"
                    } else {
                        "disabled"
                    },
                )),
                None => html.push_str("\nSelf-update is not enabled on this server."),
            }
            html.push_str(&format!("\n\n{USAGE}"));
            reply(hub, principal, reply_to, html).await;
        }
        Ok(UpdateCommand::Request(mode)) => {
            let Some((cfg, _)) = settings else {
                reply(
                    hub,
                    principal,
                    reply_to,
                    "❌ Self-update is not enabled on this server.".to_string(),
                )
                .await;
                return;
            };
            // Reject bad sources before asking for a confirmation.
            if let Err(err) = crate::update::apply::validate_mode(&mode, &cfg) {
                reply(
                    hub,
                    principal,
                    reply_to,
                    format!("❌ {}", hub.safe_html(&format!("{err:#}"))),
                )
                .await;
                return;
            }
            let summary = mode.summary();
            let html = format!(
                "⚠️ <b>Confirm mini_harness Update (60s)</b>\n{}\nThe server and worker will restart.",
                hub.safe_html(&summary)
            );
            post_step_up_confirm(
                hub,
                principal,
                reply_to,
                PendingAction::Update(mode),
                summary,
                html,
            )
            .await;
        }
    }
}

/// Runs a confirmed `/update`. The confirming principal is re-checked here.
pub(crate) async fn execute_update(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    mode: UpdateMode,
) -> String {
    if !allowed(principal) {
        hub.core.audit.record(
            "tg.update",
            AuditOutcome::Denied,
            principal.audit_actor(),
            None,
            json!({ "stage": "confirm" }),
            Some("admin + private chat required".to_string()),
        );
        return "❌ /update is only available to Admins in a private chat.".to_string();
    }
    let Some((cfg, data_dir)) = hub
        .core
        .fleet
        .main_hub()
        .and_then(|main| main.update_settings())
    else {
        return "❌ Self-update is not enabled on this server.".to_string();
    };
    let summary = mode.summary();
    let initiator = UpdateInitiator::Telegram {
        chat_id: principal.chat_id,
        user_id: principal.user_id,
    };
    let approved_by = format!("tg:{} (step-up)", principal.user_id);
    match submit_update(&cfg, &data_dir, mode, initiator, &approved_by) {
        Ok(id) => {
            hub.core.audit.ok(
                "tg.update",
                principal.audit_actor(),
                Some(id.clone()),
                json!({ "mode": summary }),
            );
            format!("🔄 Update {id} started ({summary}). You will be notified after the restart.")
        }
        Err(err) => {
            hub.core.audit.record(
                "tg.update",
                AuditOutcome::Error,
                principal.audit_actor(),
                None,
                json!({ "mode": summary }),
                Some(format!("{err:#}")),
            );
            format!("❌ Could not start the update: {err:#}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn parses_status_source_and_binary() {
        assert_eq!(parse_update_args(""), Ok(UpdateCommand::Status));
        assert_eq!(
            parse_update_args("source"),
            Ok(UpdateCommand::Request(UpdateMode::Source {
                pull: false,
                build_web: false
            }))
        );
        // `noweb` is a transition no-op and parses like plain `source pull`.
        assert_eq!(
            parse_update_args("source pull noweb"),
            Ok(UpdateCommand::Request(UpdateMode::Source {
                pull: true,
                build_web: false
            }))
        );
        assert_eq!(
            parse_update_args(&format!("binary https://h/mh {SHA}")),
            Ok(UpdateCommand::Request(UpdateMode::Binary {
                source: "https://h/mh".into(),
                sha256: SHA.into(),
                worker_lite_source: None,
                worker_lite_sha256: None,
            }))
        );
        assert!(matches!(
            parse_update_args(&format!("binary /a/b {SHA} /a/c {SHA}")),
            Ok(UpdateCommand::Request(UpdateMode::Binary {
                worker_lite_source: Some(_),
                ..
            }))
        ));
    }

    #[test]
    fn rejects_malformed_arguments() {
        for bad in [
            "source --force",
            "source pull now",
            "binary",
            "binary https://h/mh",
            "binary https://h/mh abc",
            &format!("binary https://h/mh {SHA} /only-source"),
            &format!("binary https://h/mh {SHA} /a bad"),
            "rollback",
        ] {
            assert!(parse_update_args(bad).is_err(), "{bad}");
        }
    }
}
