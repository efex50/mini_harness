//! `/role` Telegram Admin DM command for viewing and updating Main Agent `role_candidates.json`.
//!
//! Security:
//! - Read-only listing (`/role`, `/role list`, `/role <role> [list]`) requires Admin.
//! - Mutations (`/role <role> add|remove|move|clear ...`, `/role migrate [--force]`) require a
//!   **private Admin DM** (`chat_id > 0 && chat_id == user_id && level == Admin`) and go through a
//!   60-second `[Confirm] [Abort]` step-up confirmation card before touching `role_candidates.json`.
//!   The authorization check is re-verified when the confirmation button is pressed.

use std::sync::Arc;

use harness_core::fleet::redact::redact_secrets;
use serde_json::json;

use crate::admin::rmm_api::{CONFIGURABLE_ROLES, server_role_candidates_path};
use crate::fleet::tokens::AdminLevel;
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::dispatch::post_step_up_confirm;
use crate::telegram::interact::PendingAction;
use crate::telegram::render::escape_html;

const USAGE_HTML: &str = "Usage:\n\
    <code>/role [list]</code>\n\
    <code>/role &lt;main|coder|designer|fast|advisor|research|user&gt; [list]</code>\n\
    <code>/role &lt;role&gt; add &lt;backend/model[-effort]&gt; [--at N]</code>\n\
    <code>/role &lt;role&gt; remove &lt;N|entry&gt;</code>\n\
    <code>/role &lt;role&gt; move &lt;from&gt; &lt;to&gt;</code>\n\
    <code>/role &lt;role&gt; clear</code>\n\
    <code>/role migrate [--force]</code>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedRoleCmd {
    ListAll,
    ListRole(String),
    Mutate {
        canonical_args: String,
        summary: String,
    },
}

fn is_private_admin_dm(principal: &TgPrincipal) -> bool {
    principal.level >= AdminLevel::Admin
        && principal.chat_id > 0
        && principal.chat_id == principal.user_id
}

/// Parses and validates `/role <args>` without touching disk.
pub(crate) fn parse_role_args(raw_args: &str) -> Result<ParsedRoleCmd, String> {
    let parts: Vec<&str> = raw_args.split_whitespace().collect();
    if parts.is_empty() || (parts.len() == 1 && parts[0].eq_ignore_ascii_case("list")) {
        return Ok(ParsedRoleCmd::ListAll);
    }

    if parts[0].eq_ignore_ascii_case("migrate") {
        let canonical = match parts.as_slice() {
            [_] => "migrate".to_string(),
            [_, "--force"] => "migrate --force".to_string(),
            _ => return Err("Usage: /role migrate [--force]".to_string()),
        };
        return Ok(ParsedRoleCmd::Mutate {
            summary: format!("role {canonical}"),
            canonical_args: canonical,
        });
    }

    let role = parts[0].to_ascii_lowercase();
    if !CONFIGURABLE_ROLES.contains(&role.as_str()) {
        return Err(format!(
            "Unknown role `{}`. Valid roles: {}",
            parts[0],
            CONFIGURABLE_ROLES.join(", ")
        ));
    }

    if parts.len() == 1 || (parts.len() == 2 && parts[1].eq_ignore_ascii_case("list")) {
        return Ok(ParsedRoleCmd::ListRole(role));
    }

    let sub = parts[1].to_ascii_lowercase();
    match sub.as_str() {
        "add" => {
            if parts.len() != 3 && !(parts.len() == 5 && parts[3] == "--at") {
                return Err(format!(
                    "Usage: /role {role} add <backend/model[-effort]> [--at N]"
                ));
            }
            let entry = parts[2];
            harness_agent::settings::parse_role_candidate_for(&role, entry)
                .map_err(|e| format!("Invalid candidate `{entry}`: {e:#}"))?;
            if parts.len() == 5 {
                let pos: usize = parts[4].parse().map_err(|_| {
                    format!(
                        "Invalid --at position `{}` (expected 1-based integer)",
                        parts[4]
                    )
                })?;
                if pos == 0 {
                    return Err("--at position is 1-based (>= 1)".to_string());
                }
            }
        }
        "remove" => {
            if parts.len() != 3 {
                return Err(format!("Usage: /role {role} remove <N|entry>"));
            }
        }
        "move" => {
            if parts.len() != 4 {
                return Err(format!("Usage: /role {role} move <from> <to>"));
            }
            let from: usize = parts[2]
                .parse()
                .map_err(|_| format!("Invalid source index `{}`", parts[2]))?;
            let to: usize = parts[3]
                .parse()
                .map_err(|_| format!("Invalid destination index `{}`", parts[3]))?;
            if from == 0 || to == 0 {
                return Err("Indices are 1-based (>= 1)".to_string());
            }
        }
        "clear" => {
            if parts.len() != 2 {
                return Err(format!("Usage: /role {role} clear"));
            }
        }
        _ => {
            return Err(format!("Unknown /role subcommand `{}`", parts[1]));
        }
    }

    let canonical_args = parts.join(" ");
    Ok(ParsedRoleCmd::Mutate {
        summary: format!("role {canonical_args}"),
        canonical_args,
    })
}

fn format_role_list_html(hub: &TelegramHub, only_role: Option<&str>) -> String {
    let settings = if cfg!(test) {
        harness_agent::settings::HarnessSettings::default()
    } else {
        harness_agent::settings::load_settings()
    };
    let rc_path = server_role_candidates_path(&hub.core.fleet);
    let loaded = if cfg!(test) {
        harness_agent::settings::load_role_candidates_from(rc_path.as_deref(), &settings)
    } else {
        harness_agent::settings::load_effective_role_candidates_with_override(
            rc_path.as_deref(),
            &settings,
        )
    };
    let store = if cfg!(test) {
        None
    } else {
        harness_agent::accounts::AccountStore::open_default().ok()
    };

    let mut out = format!(
        "<b>Role Candidates</b> (source: <code>{}</code>, dynamic quota ranking)",
        escape_html(loaded.source.short_label())
    );
    if let Some(warn) = &loaded.warning {
        out.push_str(&format!(
            "\n⚠️ <i>{}</i>",
            escape_html(&redact_secrets(warn))
        ));
    }
    let roles: Vec<&str> = match only_role {
        Some(r) => vec![r],
        None => CONFIGURABLE_ROLES.to_vec(),
    };
    for role in roles {
        let origin_tag = if loaded.for_role(role).is_some() {
            loaded.source.short_label()
        } else {
            "default"
        };
        out.push_str(&format!(
            "\n\n<b>{}</b> (<i>{}</i>):",
            escape_html(role),
            escape_html(origin_tag)
        ));
        match harness_agent::tools::roles::role_candidates_for_with_source(role, &settings, &loaded)
        {
            Ok(candidates) => {
                let ranked = harness_agent::tools::roles::rank_role_candidates(
                    &candidates,
                    |backend, model, acct| {
                        harness_agent::tools::roles::candidate_eval_in_store(
                            store.as_ref(),
                            &settings,
                            backend,
                            model,
                            acct,
                        )
                    },
                );
                if ranked.is_empty() && role == harness_agent::settings::USER_ROLE {
                    out.push_str("\n  not set, worker default");
                }
                for row in ranked {
                    let tier_badge = harness_agent::tools::roles::format_candidate_tier_badge(
                        row.tier,
                        row.priority,
                    );
                    let score_str = if row.tier.is_usable() {
                        format!("{:.2}", row.score)
                    } else {
                        "-".to_string()
                    };
                    let marker = if row.selected { " ★" } else { "" };
                    let acct = row
                        .best_account
                        .as_deref()
                        .map(|a| format!(" · {}", escape_html(a)))
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "\n  #{}. <code>{}</code> [{} | {} | score {}{}]{}",
                        row.rank,
                        escape_html(&row.candidate),
                        escape_html(&tier_badge),
                        escape_html(&row.quota_bucket),
                        score_str,
                        acct,
                        marker
                    ));
                }
            }
            Err(err) => {
                out.push_str(&format!(
                    "\n  <i>invalid list: {}</i>",
                    escape_html(&redact_secrets(&format!("{err:#}")))
                ));
            }
        }
    }
    if loaded.should_suggest_migration(&settings) {
        out.push_str("\n\n<i>Tip: run <code>/role migrate</code> to copy settings.json lists into role_candidates.json.</i>");
    }
    out
}

pub(crate) async fn handle_role(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    if !is_private_admin_dm(principal) {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                "<code>/role</code> is restricted to private Admin DMs.".to_string(),
                None,
            )
            .await;
        return;
    }

    let parsed = match parse_role_args(args) {
        Ok(p) => p,
        Err(msg) => {
            let html = format!("{}\n\n{USAGE_HTML}", escape_html(&redact_secrets(&msg)));
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
            return;
        }
    };

    match parsed {
        ParsedRoleCmd::ListAll => {
            let html = format_role_list_html(hub, None);
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
        }
        ParsedRoleCmd::ListRole(role) => {
            let html = format_role_list_html(hub, Some(&role));
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
        }
        ParsedRoleCmd::Mutate {
            canonical_args,
            summary,
        } => {
            let html = format!(
                "<b>Confirm role candidates change</b>\n<code>/{}</code>",
                escape_html(&redact_secrets(&summary))
            );
            post_step_up_confirm(
                hub,
                principal,
                Some(reply_to),
                PendingAction::RoleCandidates {
                    args: canonical_args,
                },
                summary,
                html,
            )
            .await;
        }
    }
}

pub(crate) async fn execute_role_action(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    args: String,
) -> String {
    if !is_private_admin_dm(principal) {
        hub.core.audit.denied(
            "tg.role_candidates",
            principal.audit_actor(),
            None,
            json!({ "reason": "not_private_admin_dm" }),
            "restricted to private Admin DM",
        );
        return "Denied: /role mutations require a private Admin DM.".to_string();
    }

    let Some(path) = server_role_candidates_path(&hub.core.fleet) else {
        return "Failed: role candidates path is not configured.".to_string();
    };
    let settings = if cfg!(test) {
        harness_agent::settings::HarnessSettings::default()
    } else {
        harness_agent::settings::load_settings()
    };
    match harness_agent::settings::apply_role_candidates_file_command(&path, &settings, &args) {
        Ok((msg, wrote)) => {
            hub.core.audit.ok(
                "tg.role_candidates",
                principal.audit_actor(),
                None,
                json!({ "wrote": wrote }),
            );
            redact_secrets(&msg)
        }
        Err(err) => {
            let clean = redact_secrets(&format!("{err:#}"));
            hub.core.audit.error(
                "tg.role_candidates",
                principal.audit_actor(),
                None,
                json!({}),
                &clean,
            );
            format!("Failed: {clean}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_role_args_handles_read_and_mutations_and_rejects_bad_input() {
        assert_eq!(parse_role_args("").unwrap(), ParsedRoleCmd::ListAll);
        assert_eq!(parse_role_args("list").unwrap(), ParsedRoleCmd::ListAll);
        assert_eq!(
            parse_role_args("main").unwrap(),
            ParsedRoleCmd::ListRole("main".into())
        );
        assert_eq!(
            parse_role_args("advisor").unwrap(),
            ParsedRoleCmd::ListRole("advisor".into())
        );
        assert!(matches!(
            parse_role_args("advisor add claude/opus-high --at 1").unwrap(),
            ParsedRoleCmd::Mutate { canonical_args, .. } if canonical_args == "advisor add claude/opus-high --at 1"
        ));
        assert!(matches!(
            parse_role_args("main add claude/sonnet-high --at 1").unwrap(),
            ParsedRoleCmd::Mutate { canonical_args, .. } if canonical_args == "main add claude/sonnet-high --at 1"
        ));
        assert_eq!(
            parse_role_args("coder").unwrap(),
            ParsedRoleCmd::ListRole("coder".into())
        );
        assert_eq!(
            parse_role_args("coder list").unwrap(),
            ParsedRoleCmd::ListRole("coder".into())
        );
        assert!(matches!(
            parse_role_args("coder add agy/sonnet-high --at 1").unwrap(),
            ParsedRoleCmd::Mutate { canonical_args, .. } if canonical_args == "coder add agy/sonnet-high --at 1"
        ));
        assert!(matches!(
            parse_role_args("coder remove 1").unwrap(),
            ParsedRoleCmd::Mutate { .. }
        ));
        assert!(matches!(
            parse_role_args("coder move 2 1").unwrap(),
            ParsedRoleCmd::Mutate { .. }
        ));
        assert!(matches!(
            parse_role_args("coder clear").unwrap(),
            ParsedRoleCmd::Mutate { .. }
        ));
        assert!(matches!(
            parse_role_args("migrate --force").unwrap(),
            ParsedRoleCmd::Mutate { canonical_args, .. } if canonical_args == "migrate --force"
        ));

        assert!(parse_role_args("user add claude/opus-high").is_ok());
        assert!(parse_role_args("user add agy/sonnet").is_err());
        assert!(parse_role_args("user add claude@work/opus").is_err());

        // Reject unknown roles, bad candidates, 0-based indices.
        assert!(parse_role_args("custom add agy/sonnet").is_err());
        assert!(parse_role_args("bogus list").is_err());
        assert!(parse_role_args("coder add not_a_candidate").is_err());
        assert!(parse_role_args("coder add agy/sonnet --at 0").is_err());
        assert!(parse_role_args("coder move 0 1").is_err());
    }
}
