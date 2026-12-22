//! `/user_agent`: the admin's per-person model and reasoning choice for personal workspaces.
//!
//! Security: private Admin DM only. The backend is never changeable (only `claude` candidates
//! pass the validator), and only an existing non-admin user can be targeted.

use std::sync::Arc;

use harness_agent::settings::{USER_ROLE, parse_role_candidate_for};
use serde_json::json;

use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::projects::ManagerSpec;
use crate::telegram::TelegramHub;
use crate::telegram::acl::{Binding, UserRole};
use crate::telegram::auth::TgPrincipal;
use crate::telegram::user_workspace::{self, AgentOrigin, UserAgent};

const USAGE: &str = "<code>/user_agent [&lt;user_id|@username|proje&gt; &lt;model[-effort]|claude/model[-effort]|reset&gt;]</code>";

/// A bound user below Admin, the only kind that has a personal workspace.
struct PersonalUser {
    id: i64,
    username: Option<String>,
    name: Option<String>,
}

fn personal_users(hub: &TelegramHub) -> Vec<PersonalUser> {
    let cfg = hub.config();
    hub.acl
        .snapshot(now_unix())
        .users
        .into_iter()
        .filter_map(|user| match user.binding {
            Binding::Bound { user_id, .. }
                if user.role < UserRole::Admin && cfg.find_user(user_id).is_none() =>
            {
                Some(PersonalUser {
                    id: user_id,
                    username: user.display_username,
                    name: user.display_name,
                })
            }
            _ => None,
        })
        .collect()
}

/// Resolves `<user_id|@username|u<user_id>>` among `users`.
fn find_user<'a>(users: &'a [PersonalUser], who: &str) -> Result<&'a PersonalUser, &'static str> {
    let matches: Vec<&PersonalUser> = if let Some(name) = who.strip_prefix('@') {
        users
            .iter()
            .filter(|u| {
                u.username
                    .as_deref()
                    .is_some_and(|n| n.trim_start_matches('@').eq_ignore_ascii_case(name))
            })
            .collect()
    } else {
        let id = who.strip_prefix('u').unwrap_or(who).parse::<i64>().ok();
        users.iter().filter(|u| Some(u.id) == id).collect()
    };
    match matches.as_slice() {
        [user] => Ok(*user),
        [] => Err("Bilinen bir kişisel kullanıcı değil (yöneticilerin ajanı buradan ayarlanmaz)."),
        _ => Err("Bu kullanıcı adı birden fazla kişiyle eşleşiyor; user_id kullan."),
    }
}

/// `model[-effort]` or `claude/model[-effort]`, through the `user` role validator.
fn parse_choice(raw: &str) -> Result<(String, Option<String>), String> {
    let entry = if raw.contains('/') {
        raw.to_string()
    } else {
        format!("{}/{raw}", user_workspace::BACKEND)
    };
    parse_role_candidate_for(USER_ROLE, &entry)
        .map(|c| (c.model, c.reasoning))
        .map_err(|e| format!("{e:#}"))
}

fn describe(agent: &UserAgent) -> String {
    let model = agent.model.as_deref().unwrap_or("worker varsayılanı");
    let effort = agent
        .reasoning
        .as_deref()
        .map(|r| format!(" ({r})"))
        .unwrap_or_default();
    match agent.origin {
        AgentOrigin::Own => format!("{model}{effort} — kişiye özel"),
        AgentOrigin::Default => format!("{model}{effort} — varsayılan"),
        AgentOrigin::Unset => "ayarlanmamış (worker varsayılanı)".to_string(),
    }
}

async fn reply(hub: &TelegramHub, principal: &TgPrincipal, reply_to: i64, html: String) {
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

async fn list(hub: &TelegramHub, principal: &TgPrincipal, reply_to: i64) {
    let users = personal_users(hub);
    let owns: Vec<ManagerSpec> = users
        .iter()
        .map(|u| {
            let id = user_workspace::project_id(u.id);
            hub.core
                .fleet
                .projects
                .get(&id)
                // A project that only shares the name is not this user's workspace.
                .filter(|p| user_workspace::check_owned(p, u.id).is_ok())
                .map(|p| p.manager)
                .unwrap_or_default()
        })
        .collect();
    let agents = user_workspace::user_agents(hub, owns).await;
    let mut lines = vec![format!("🤖 <b>Kullanıcı ajanları ({})</b>", users.len())];
    for (user, agent) in users.iter().zip(&agents) {
        let name = user
            .username
            .as_deref()
            .map(|n| format!(" @{}", n.trim_start_matches('@')))
            .or_else(|| user.name.as_deref().map(|n| format!(" {n}")))
            .unwrap_or_default();
        lines.push(format!(
            "• <code>{}</code>{}: {}",
            user.id,
            hub.safe_html(&name),
            hub.safe_html(&describe(agent)),
        ));
    }
    let _ = hub
        .send_rendered(
            principal.chat_id,
            principal.thread_id,
            Some(reply_to),
            &lines.join("\n"),
            true,
            false,
            "user_agents.txt",
        )
        .await;
}

/// Stores `choice` (`None` resets) and returns the reply.
async fn apply(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    user_id: i64,
    choice: Option<(String, Option<String>)>,
) -> Result<String, String> {
    let projects = &hub.core.fleet.projects;
    let id = user_workspace::project_id(user_id);
    match projects.get(&id) {
        Some(project) => user_workspace::check_owned(&project, user_id)?,
        None if choice.is_none() => {
            return Ok(format!("<code>{user_id}</code> için özel bir seçim yok."));
        }
        None => {
            user_workspace::ensure_user_project(hub, user_id, principal.audit_actor()).await?;
        }
    }
    let action = if choice.is_some() {
        "tg.user_agent.set"
    } else {
        "tg.user_agent.reset"
    };
    let (model, reasoning) = match choice {
        Some((model, reasoning)) => (Some(model), reasoning),
        None => (None, None),
    };
    let project = projects
        .set_manager_model(&id, model.clone(), reasoning.clone())
        .map_err(|(_, message)| message)?;
    hub.core.audit.ok(
        action,
        principal.audit_actor(),
        Some(id),
        json!({ "user_id": user_id, "model": model, "reasoning": reasoning }),
    );
    let agent = user_workspace::user_agents(hub, vec![project.manager])
        .await
        .pop()
        .unwrap_or_default();
    Ok(format!(
        "✅ <code>{user_id}</code>: {}",
        hub.safe_html(&describe(&agent))
    ))
}

/// `/user_agent [<who> <model[-effort]|reset>]`: private Admin DM only.
pub(crate) async fn handle_user_agent(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    let private_admin = principal.chat_id > 0
        && principal.chat_id == principal.user_id
        && principal.level == AdminLevel::Admin;
    if !private_admin {
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({ "command": "user_agent", "chat_id": principal.chat_id }),
            "admin + private chat required",
        );
        return;
    }
    let words: Vec<&str> = args.split_whitespace().collect();
    let (who, value) = match words.as_slice() {
        [] | ["list"] => {
            list(hub, principal, reply_to).await;
            return;
        }
        [who, value] => (*who, *value),
        _ => {
            reply(hub, principal, reply_to, format!("Kullanım: {USAGE}")).await;
            return;
        }
    };
    let users = personal_users(hub);
    let user_id = match find_user(&users, who) {
        Ok(user) => user.id,
        Err(message) => {
            reply(hub, principal, reply_to, format!("❌ {message}")).await;
            return;
        }
    };
    let choice = if value.eq_ignore_ascii_case("reset") {
        None
    } else {
        match parse_choice(value) {
            Ok(choice) => Some(choice),
            Err(err) => {
                let html = format!("❌ {}", hub.safe_html(&err));
                reply(hub, principal, reply_to, html).await;
                return;
            }
        }
    };
    let html = match apply(hub, principal, user_id, choice).await {
        Ok(html) => html,
        Err(err) => format!("❌ {}", hub.safe_html(&err)),
    };
    reply(hub, principal, reply_to, html).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choice_takes_only_claude_without_an_account() {
        assert_eq!(parse_choice("opus").unwrap(), ("opus".into(), None));
        assert_eq!(
            parse_choice("opus-high").unwrap(),
            ("opus".into(), Some("high".into()))
        );
        assert_eq!(
            parse_choice("claude/sonnet-low").unwrap(),
            ("sonnet".into(), Some("low".into()))
        );
        for bad in [
            "agy/sonnet",
            "codex/sol-high",
            "claude@work/opus",
            "claude/",
        ] {
            assert!(parse_choice(bad).is_err(), "{bad}");
        }
    }
}
