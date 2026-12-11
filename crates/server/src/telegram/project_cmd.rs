//! `/project`: list projects and change a project's network, Podman, host-git, timeout,
//! outside-workspace, or `allow-all` permission policy directly.
//! Admin + private chat only; reachable from a human's message, never from an
//! agent tool. Anyone else gets no reply, only a `tg.denied` audit record.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::sync::Arc;

use harness_core::net_policy::{GitPolicy, NetPolicy, PodmanPolicy};
use harness_core::permission::PermissionMode;
use serde_json::json;

use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::projects::{EscapeMode, Project, ProjectPermission, ProjectStatus};
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::render;
use crate::telegram::targets::ChatTarget;

pub(crate) const MODE_MAX_TTL_MINS: u64 = 1440;

/// Parsed `/project` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectCommand {
    List,
    Help,
    Set {
        project_id: String,
        change: PolicyChange,
    },
}

/// The one policy a `/project` command changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyChange {
    Net(NetPolicy),
    Podman(PodmanPolicy),
    Git(GitPolicy),
    /// Per-project Middle Manager timeout in seconds (`Some(0)` = unlimited, `None` = default).
    Timeout(Option<u64>),
    /// Whether project tasks may access paths outside the project subdir (still bounded by worker flag & `<data>/accounts` hard-deny).
    AllowOutsideWorkspace(bool),
    /// Shortcut to set `permission.mode` to `auto-all` (with optional TTL in minutes, 1..=1440) or back to `ask`.
    AllowAll {
        enabled: bool,
        ttl_mins: Option<u64>,
    },
}

impl PolicyChange {
    fn describe(self) -> (&'static str, String) {
        match self {
            Self::Net(p) => ("net", p.as_str().to_string()),
            Self::Podman(p) => ("podman", p.as_str().to_string()),
            Self::Git(p) => ("git", p.as_str().to_string()),
            Self::Timeout(Some(0)) => ("timeout", "0 (unlimited)".to_string()),
            Self::Timeout(Some(s)) => ("timeout", format!("{s}s")),
            Self::Timeout(None) => ("timeout", "default".to_string()),
            Self::AllowOutsideWorkspace(true) => ("allow-outside-workspace", "on".to_string()),
            Self::AllowOutsideWorkspace(false) => ("allow-outside-workspace", "off".to_string()),
            Self::AllowAll {
                enabled: true,
                ttl_mins: None,
            } => ("allow-all", "on (auto-all)".to_string()),
            Self::AllowAll {
                enabled: true,
                ttl_mins: Some(m),
            } => ("allow-all", format!("on (auto-all, TTL {m}m)")),
            Self::AllowAll { enabled: false, .. } => ("allow-all", "off (ask)".to_string()),
        }
    }

    fn example_command(self, project_id_html: &str) -> String {
        match self {
            Self::Net(p) => format!("/project net {project_id_html} {p}"),
            Self::Podman(p) => format!("/project podman {project_id_html} {p}"),
            Self::Git(p) => format!("/project git {project_id_html} {p}"),
            Self::Timeout(None) => format!("/project timeout {project_id_html} default"),
            Self::Timeout(Some(0)) => format!("/project timeout {project_id_html} 0"),
            Self::Timeout(Some(s)) => format!("/project timeout {project_id_html} {s}"),
            Self::AllowOutsideWorkspace(allow) => {
                let val = if allow { "on" } else { "off" };
                format!("/project allow-outside-workspace {project_id_html} {val}")
            }
            Self::AllowAll {
                enabled: true,
                ttl_mins: Some(m),
            } => format!("/project allow-all {project_id_html} on {m}"),
            Self::AllowAll {
                enabled: true,
                ttl_mins: None,
            } => format!("/project allow-all {project_id_html} on"),
            Self::AllowAll { enabled: false, .. } => {
                format!("/project allow-all {project_id_html} off")
            }
        }
    }
}

fn parse_bool_toggle(value: &str, setting: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err(format!(
            "Invalid `{setting}` value `{value}` (expected on|off)."
        )),
    }
}

fn parse_allow_all_ttl(raw: &str) -> Result<u64, String> {
    let lower = raw.to_ascii_lowercase();
    let num_part = lower.strip_suffix('m').unwrap_or(&lower);
    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "Invalid TTL `{raw}` (expected minutes 1..={MODE_MAX_TTL_MINS}, e.g. 60 or 60m)."
        ));
    }
    let mins = num_part.parse::<u64>().map_err(|_| {
        format!("Invalid TTL `{raw}` (expected minutes 1..={MODE_MAX_TTL_MINS}, e.g. 60 or 60m).")
    })?;
    if !(1..=MODE_MAX_TTL_MINS).contains(&mins) {
        return Err(format!(
            "TTL `{raw}` out of range (must be 1..={MODE_MAX_TTL_MINS} minutes)."
        ));
    }
    Ok(mins)
}

/// Parses the text after `/project` into a [`ProjectCommand`].
pub(crate) fn parse_project_command(args: &str) -> Result<ProjectCommand, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
        return Ok(ProjectCommand::List);
    }
    if trimmed.eq_ignore_ascii_case("help") {
        return Ok(ProjectCommand::Help);
    }
    let (project_id, change) = parse_project_args(trimmed)?;
    Ok(ProjectCommand::Set { project_id, change })
}

/// Parses the text after `/project` into `(project_id, change)`.
pub(crate) fn parse_project_args(args: &str) -> Result<(String, PolicyChange), String> {
    let parts: Vec<&str> = args.split_whitespace().collect();
    let Some(first) = parts.first() else {
        return Err("Missing setting and project ID.".to_string());
    };
    let kind = first.to_ascii_lowercase();
    match kind.as_str() {
        "net" => {
            let [_, id, value] = parts.as_slice() else {
                return Err("Expected: /project net <project_id> <off|ask|on>".to_string());
            };
            let p = value.parse().map_err(|e: anyhow::Error| e.to_string())?;
            Ok(((*id).to_string(), PolicyChange::Net(p)))
        }
        "podman" => {
            let [_, id, value] = parts.as_slice() else {
                return Err("Expected: /project podman <project_id> <off|ask|on>".to_string());
            };
            let p = value.parse().map_err(|e: anyhow::Error| e.to_string())?;
            Ok(((*id).to_string(), PolicyChange::Podman(p)))
        }
        "git" => {
            let [_, id, value] = parts.as_slice() else {
                return Err("Expected: /project git <project_id> <off|on>".to_string());
            };
            let p = value.parse().map_err(|e: anyhow::Error| e.to_string())?;
            Ok(((*id).to_string(), PolicyChange::Git(p)))
        }
        "timeout" => {
            let [_, id, value] = parts.as_slice() else {
                return Err(
                    "Expected: /project timeout <project_id> <seconds|0|unlimited|default>"
                        .to_string(),
                );
            };
            let change = match value.to_ascii_lowercase().as_str() {
                "default" | "reset" => PolicyChange::Timeout(None),
                "unlimited" | "none" | "off" => PolicyChange::Timeout(Some(0)),
                raw => {
                    let secs = raw
                        .strip_suffix('s')
                        .unwrap_or(raw)
                        .parse::<u64>()
                        .map_err(|_| {
                            format!("invalid timeout `{value}` (expected seconds, 0, or default)")
                        })?;
                    PolicyChange::Timeout(Some(secs))
                }
            };
            Ok(((*id).to_string(), change))
        }
        "allow-outside-workspace" | "allow_outside_workspace" => {
            let [_, id, value] = parts.as_slice() else {
                return Err(
                    "Expected: /project allow-outside-workspace <project_id> <on|off>".to_string(),
                );
            };
            let allow = parse_bool_toggle(value, "allow-outside-workspace")?;
            Ok((
                (*id).to_string(),
                PolicyChange::AllowOutsideWorkspace(allow),
            ))
        }
        "allow-all" | "allow_all" => {
            let (id, value, ttl) = match parts.as_slice() {
                [_, id, value] => (*id, *value, None),
                [_, id, value, ttl] => (*id, *value, Some(*ttl)),
                _ => {
                    return Err(
                        "Expected: /project allow-all <project_id> <on|off> [ttl_mins]".to_string(),
                    );
                }
            };
            let enabled = parse_bool_toggle(value, "allow-all")?;
            let ttl_mins = match ttl {
                None => None,
                Some(_) if !enabled => {
                    return Err("TTL only applies when turning allow-all on.".to_string());
                }
                Some(raw_ttl) => Some(parse_allow_all_ttl(raw_ttl)?),
            };
            Ok((id.to_string(), PolicyChange::AllowAll { enabled, ttl_mins }))
        }
        _ => Err(format!("Unknown setting: {first}")),
    }
}

pub(crate) fn status_label(status: ProjectStatus) -> &'static str {
    match status {
        ProjectStatus::Active => "active",
        ProjectStatus::Paused => "paused",
        ProjectStatus::Archived => "archived",
    }
}

pub(crate) fn escape_mode_label(mode: EscapeMode) -> &'static str {
    match mode {
        EscapeMode::Deny => "deny",
        EscapeMode::Ask => "ask",
        EscapeMode::Preapproved => "preapproved",
    }
}

pub(crate) fn format_timeout_label(timeout_secs: Option<u64>) -> Option<String> {
    match timeout_secs {
        None => None,
        Some(0) => Some("unlimited".to_string()),
        Some(s) => Some(format!("{s}s")),
    }
}

pub(crate) fn format_permission_html(
    permission: &ProjectPermission,
    yolo_expires_at: Option<u64>,
    now: u64,
) -> String {
    let ttl = match permission.unattended_until {
        Some(until) if permission.mode == PermissionMode::AutoAll => {
            if until > now {
                let mins = (until - now).div_ceil(60);
                format!(" (TTL {mins}m left)")
            } else {
                " (expired -&gt; ask)".to_string()
            }
        }
        _ => String::new(),
    };
    let yolo = match yolo_expires_at {
        Some(expires_at) if expires_at > now => {
            let mins = (expires_at - now).div_ceil(60);
            format!(" + <b>YOLO</b> ({mins}m left)")
        }
        _ => String::new(),
    };
    format!("<b>{}</b>{ttl}{yolo}", permission.mode)
}

pub(crate) fn format_target_label(target: &ChatTarget, bot_token: Option<&str>) -> String {
    match target {
        ChatTarget::Main => "MainAgent".to_string(),
        ChatTarget::Project { project_id } => {
            format!("<code>{}</code>", render::safe_html(project_id, bot_token))
        }
    }
}

pub(crate) fn example_project_id(projects: &[Project]) -> &str {
    projects
        .first()
        .map(|p| p.id.as_str())
        .unwrap_or("mini-harness")
}

pub(crate) fn format_usage_html(example_id: &str) -> String {
    let ex = render::safe_html(example_id, None);
    format!(
        "<b>/project komutları:</b>\n\
         • <code>/project</code> · <code>/project list</code>\n\
         • <code>/project net &lt;id&gt; &lt;off|ask|on&gt;</code>\n\
         • <code>/project podman &lt;id&gt; &lt;off|ask|on&gt;</code>\n\
         • <code>/project git &lt;id&gt; &lt;off|on&gt;</code>\n\
         • <code>/project allow-outside-workspace &lt;id&gt; &lt;on|off&gt;</code>\n\
         • <code>/project allow-all &lt;id&gt; &lt;on|off&gt; [ttl_dk]</code> (1–{MODE_MAX_TTL_MINS})\n\
         • <code>/project timeout &lt;id&gt; &lt;seconds|0|unlimited|default&gt;</code>\n\n\
         <b>Örnekler:</b>\n\
         <code>/project list</code>\n\
         <code>/project allow-all {ex} on 60</code>\n\
         <code>/project allow-outside-workspace {ex} on</code>\n\
         <code>/project net {ex} on</code>\n\
         <code>/project podman {ex} ask</code>\n\
         <code>/project git {ex} on</code>\n\
         <code>/project timeout {ex} 900</code>"
    )
}

pub(crate) fn format_setting_usage_html(
    setting: &str,
    example_id: &str,
    bot_token: Option<&str>,
) -> Option<String> {
    let ex = render::safe_html(example_id, bot_token);
    let body = match setting.to_ascii_lowercase().as_str() {
        "net" => format!(
            "<b>Kullanım:</b> <code>/project net &lt;project_id&gt; &lt;off|ask|on&gt;</code>\n\
             <b>Örnekler:</b>\n\
             <code>/project net {ex} on</code>\n\
             <code>/project net {ex} ask</code>\n\
             <code>/project net {ex} off</code>"
        ),
        "podman" => format!(
            "<b>Kullanım:</b> <code>/project podman &lt;project_id&gt; &lt;off|ask|on&gt;</code>\n\
             <b>Örnekler:</b>\n\
             <code>/project podman {ex} on</code>\n\
             <code>/project podman {ex} ask</code>\n\
             <code>/project podman {ex} off</code>"
        ),
        "git" => format!(
            "<b>Kullanım:</b> <code>/project git &lt;project_id&gt; &lt;off|on&gt;</code>\n\
             <b>Örnekler:</b>\n\
             <code>/project git {ex} on</code>\n\
             <code>/project git {ex} off</code>"
        ),
        "timeout" => format!(
            "<b>Kullanım:</b> <code>/project timeout &lt;project_id&gt; &lt;seconds|0|unlimited|default&gt;</code>\n\
             <b>Örnekler:</b>\n\
             <code>/project timeout {ex} 900</code>\n\
             <code>/project timeout {ex} unlimited</code>\n\
             <code>/project timeout {ex} default</code>"
        ),
        "allow-outside-workspace" | "allow_outside_workspace" => format!(
            "<b>Kullanım:</b> <code>/project allow-outside-workspace &lt;project_id&gt; &lt;on|off&gt;</code>\n\
             <b>Örnekler:</b>\n\
             <code>/project allow-outside-workspace {ex} on</code>\n\
             <code>/project allow-outside-workspace {ex} off</code>"
        ),
        "allow-all" | "allow_all" => format!(
            "<b>Kullanım:</b> <code>/project allow-all &lt;project_id&gt; &lt;on|off&gt; [ttl_mins]</code> (1–{MODE_MAX_TTL_MINS})\n\
             <b>Örnekler:</b>\n\
             <code>/project allow-all {ex} on</code>\n\
             <code>/project allow-all {ex} on 60m</code>\n\
             <code>/project allow-all {ex} off</code>"
        ),
        _ => return None,
    };
    Some(body)
}

pub(crate) fn format_parse_error_html(
    args: &str,
    err_msg: &str,
    projects: &[Project],
    bot_token: Option<&str>,
) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    let setting = parts.first().copied().unwrap_or("");
    let target_example = parts
        .get(1)
        .copied()
        .filter(|id| projects.iter().any(|p| p.id == *id))
        .unwrap_or_else(|| example_project_id(projects));
    let usage = format_setting_usage_html(setting, target_example, bot_token)
        .unwrap_or_else(|| format_usage_html(target_example));
    format!("❌ {}\n\n{usage}", render::safe_html(err_msg, bot_token))
}

pub(crate) fn format_unknown_project_html(
    requested_id: &str,
    attempted: Option<PolicyChange>,
    projects: &[Project],
    bot_token: Option<&str>,
) -> String {
    let req_html = render::safe_html(requested_id, bot_token);
    if projects.is_empty() {
        return format!(
            "❌ Unknown project: <code>{req_html}</code>\n\
             Kayıtlı proje yok.\n\
             Önce bir proje ekleyin: <code>/projects add &lt;worker_id&gt; &lt;subdir&gt;</code>"
        );
    }
    let listed: Vec<String> = projects
        .iter()
        .take(10)
        .map(|p| format!("<code>{}</code>", render::safe_html(&p.id, bot_token)))
        .collect();
    let more = if projects.len() > 10 {
        format!(" (+{} more)", projects.len() - 10)
    } else {
        String::new()
    };
    let first_id_html = render::safe_html(&projects[0].id, bot_token);
    let suggestion = match attempted {
        Some(change) => change.example_command(&first_id_html),
        None => format!("/project net {first_id_html} on"),
    };
    format!(
        "❌ Unknown project: <code>{req_html}</code>\n\
         <b>Available projects:</b> {}{more}\n\
         <b>Example:</b> <code>{suggestion}</code>\n\
         Liste için: <code>/project list</code>",
        listed.join(", "),
    )
}

pub(crate) fn format_project_list_html(
    projects: &[Project],
    yolo_expires: impl Fn(&str) -> Option<u64>,
    current: &ChatTarget,
    now: u64,
    bot_token: Option<&str>,
) -> String {
    let current_label = format_target_label(current, bot_token);
    let ex = render::safe_html(example_project_id(projects), bot_token);
    let quick_footer = format!(
        "<b>Quick commands:</b>\n\
         <code>/project allow-all {ex} on 60</code>\n\
         <code>/project allow-outside-workspace {ex} on</code>\n\
         <code>/project net {ex} on</code>"
    );
    if projects.is_empty() {
        return format!(
            "📁 <b>Projeler</b>\n\
             Kayıtlı proje yok.\n\
             <b>Aktif hedef:</b> {current_label}\n\n\
             <b>Proje eklemek için:</b>\n\
             <code>/projects add &lt;worker_id&gt; &lt;subdir&gt;</code>\n\n\
             {quick_footer}"
        );
    }

    let mut blocks = Vec::with_capacity(projects.len() + 2);
    blocks.push(format!("📁 <b>Projeler ({})</b>", projects.len()));
    for p in projects {
        let active_mark = match current {
            ChatTarget::Project { project_id } if project_id == &p.id => " ◀ <b>aktif</b>",
            _ => "",
        };
        let perm_html = format_permission_html(&p.permission, yolo_expires(&p.id), now);
        let outside = if p.escape.allow_outside_workspace {
            "on"
        } else {
            "off"
        };
        let mut escape_line = format!(
            "  Escape: mode=<code>{}</code> · outside=<code>{outside}</code> · net=<code>{}</code> · podman=<code>{}</code> · git=<code>{}</code>",
            escape_mode_label(p.escape.mode),
            p.escape.net_policy,
            p.escape.podman_policy,
            p.escape.git_policy,
        );
        if let Some(timeout) = format_timeout_label(p.manager.timeout_secs) {
            escape_line.push_str(&format!(" · timeout=<code>{timeout}</code>"));
        }
        blocks.push(format!(
            concat!(
                "• <code>{}</code> — {} [{}]{}\n",
                "  Worker: <code>{}</code> · Subdir: <code>{}</code>\n",
                "  Mode: {}\n",
                "{}",
            ),
            render::safe_html(&p.id, bot_token),
            render::safe_html(&p.name, bot_token),
            status_label(p.status),
            active_mark,
            render::safe_html(&p.worker_id, bot_token),
            render::safe_html(&p.subdir, bot_token),
            perm_html,
            escape_line,
        ));
    }
    blocks.push(format!(
        "\n<b>Aktif hedef:</b> {current_label}\n\n{quick_footer}"
    ));
    blocks.join("\n")
}

fn allowed(principal: &TgPrincipal) -> bool {
    principal.level >= AdminLevel::Admin
        && principal.chat_id > 0
        && principal.chat_id == principal.user_id
}

fn deny(hub: &TelegramHub, principal: &TgPrincipal, stage: &str) {
    hub.core.audit.denied(
        "tg.denied",
        principal.audit_actor(),
        None,
        json!({ "command": "project", "stage": stage, "chat_id": principal.chat_id }),
        "admin + private chat required",
    );
}

async fn handle_project_list(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: Option<i64>,
) {
    let projects = hub.core.fleet.projects.list();
    let current = hub.targets.resolve(principal.chat_id, principal.thread_id);
    let now = now_unix();
    let html = format_project_list_html(
        &projects,
        |id| hub.core.fleet.projects.yolo_expires_at(id, now),
        &current,
        now,
        hub.token_str(),
    );
    let _ = hub
        .send_rendered(
            principal.chat_id,
            principal.thread_id,
            reply_to,
            &html,
            true,
            false,
            "projects.txt",
        )
        .await;
}

pub(crate) async fn handle_project(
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
    match parse_project_command(args) {
        Ok(ProjectCommand::List) => {
            handle_project_list(hub, principal, reply_to).await;
        }
        Ok(ProjectCommand::Help) => {
            let projects = hub.core.fleet.projects.list();
            let html = format_usage_html(example_project_id(&projects));
            let _ = hub
                .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
                .await;
        }
        Ok(ProjectCommand::Set { project_id, change }) => {
            let Some(project) = hub.core.fleet.projects.get(&project_id) else {
                let projects = hub.core.fleet.projects.list();
                let html = format_unknown_project_html(
                    &project_id,
                    Some(change),
                    &projects,
                    hub.token_str(),
                );
                let _ = hub
                    .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
                    .await;
                return;
            };
            if let Some(html) = execute_project_policy(hub, principal, &project.id, change) {
                let _ = hub
                    .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
                    .await;
            }
        }
        Err(msg) => {
            let projects = hub.core.fleet.projects.list();
            let html = format_parse_error_html(args, &msg, &projects, hub.token_str());
            let _ = hub
                .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
                .await;
        }
    }
}

/// Applies `/project` policy changes. Re-checks Admin + private-DM authorization; `None` means
/// refused and nothing must be sent.
pub(crate) fn execute_project_policy(
    hub: &TelegramHub,
    principal: &TgPrincipal,
    project_id: &str,
    change: PolicyChange,
) -> Option<String> {
    if !allowed(principal) {
        deny(hub, principal, "execute");
        return None;
    }
    let projects = &hub.core.fleet.projects;
    let previous = match change {
        PolicyChange::Net(policy) => projects
            .set_net_policy(project_id, policy)
            .map(|(_, previous)| previous.as_str().to_string()),
        PolicyChange::Podman(policy) => projects
            .set_podman_policy(project_id, policy)
            .map(|(_, previous)| previous.as_str().to_string()),
        PolicyChange::Git(policy) => projects
            .set_git_policy(project_id, policy)
            .map(|(_, previous)| previous.as_str().to_string()),
        PolicyChange::Timeout(timeout_secs) => projects
            .set_manager_timeout(project_id, timeout_secs)
            .map(|(_, previous)| match previous {
                Some(0) => "0".to_string(),
                Some(s) => s.to_string(),
                None => "default".to_string(),
            }),
        PolicyChange::AllowOutsideWorkspace(allow) => projects
            .set_allow_outside_workspace(project_id, allow)
            .map(|(_, previous)| if previous { "on" } else { "off" }.to_string()),
        PolicyChange::AllowAll { enabled, ttl_mins } => match projects.get(project_id) {
            Some(existing) => {
                let prev_mode = existing.permission.mode.to_string();
                let permission = if enabled {
                    ProjectPermission {
                        mode: PermissionMode::AutoAll,
                        unattended_until: ttl_mins
                            .map(|m| now_unix().saturating_add(m.saturating_mul(60))),
                    }
                } else {
                    ProjectPermission {
                        mode: PermissionMode::Ask,
                        unattended_until: None,
                    }
                };
                projects
                    .set_permission(project_id, permission)
                    .map(|_| prev_mode)
            }
            None => Err((404, format!("unknown project `{project_id}`"))),
        },
    };
    let (kind, value) = change.describe();
    Some(match previous {
        Ok(previous) => {
            let details = match change {
                PolicyChange::AllowAll { ttl_mins, .. } => json!({
                    "kind": kind,
                    "previous": previous,
                    "new": value,
                    "ttl_mins": ttl_mins,
                }),
                _ => json!({ "kind": kind, "previous": previous, "new": value }),
            };
            hub.core.audit.ok(
                "tg.project.policy",
                principal.audit_actor(),
                Some(project_id.to_string()),
                details,
            );
            let note = match change {
                PolicyChange::AllowAll { enabled: true, .. } => {
                    "\n<i>Not: provision, accounts dizini ve sır maskeleme asla atlanmaz.</i>"
                }
                PolicyChange::AllowOutsideWorkspace(true) => {
                    "\n<i>Not: worker --allow-outside-workspace bayrağı gereklidir; accounts dizini her zaman engellidir.</i>"
                }
                _ => "",
            };
            format!(
                "✅ <code>{}</code> {kind} politikası: <code>{value}</code>{note}",
                hub.safe_html(project_id),
            )
        }
        Err((_, msg)) => format!("❌ {}", hub.safe_html(&msg)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::{ProjectRegistry, ProjectSpec};

    #[test]
    fn parses_net_podman_and_git() {
        assert_eq!(
            parse_project_args("net proj-a on"),
            Ok(("proj-a".to_string(), PolicyChange::Net(NetPolicy::On)))
        );
        assert_eq!(
            parse_project_args("podman proj-a ask"),
            Ok((
                "proj-a".to_string(),
                PolicyChange::Podman(PodmanPolicy::Ask)
            ))
        );
        assert_eq!(
            parse_project_args("git myproj on"),
            Ok(("myproj".to_string(), PolicyChange::Git(GitPolicy::On)))
        );
        assert_eq!(
            parse_project_args("git myproj off"),
            Ok(("myproj".to_string(), PolicyChange::Git(GitPolicy::Off)))
        );
        assert_eq!(
            parse_project_args("timeout myproj 0"),
            Ok(("myproj".to_string(), PolicyChange::Timeout(Some(0))))
        );
        assert_eq!(
            parse_project_args("timeout myproj unlimited"),
            Ok(("myproj".to_string(), PolicyChange::Timeout(Some(0))))
        );
        assert_eq!(
            parse_project_args("timeout myproj 900"),
            Ok(("myproj".to_string(), PolicyChange::Timeout(Some(900))))
        );
        assert_eq!(
            parse_project_args("timeout myproj 900s"),
            Ok(("myproj".to_string(), PolicyChange::Timeout(Some(900))))
        );
        assert_eq!(
            parse_project_args("timeout myproj default"),
            Ok(("myproj".to_string(), PolicyChange::Timeout(None)))
        );
        assert_eq!(
            parse_project_args("timeout myproj reset"),
            Ok(("myproj".to_string(), PolicyChange::Timeout(None)))
        );
        for bad in [
            "",
            "net",
            "net proj-a",
            "net proj-a yes",
            "git proj-a ask",
            "timeout proj-a -5",
            "timeout proj-a nope",
            "disk proj-a on",
            "net proj-a on extra",
        ] {
            assert!(parse_project_args(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_project_command_list_help_and_set() {
        assert_eq!(parse_project_command(""), Ok(ProjectCommand::List));
        assert_eq!(parse_project_command("   "), Ok(ProjectCommand::List));
        assert_eq!(parse_project_command("list"), Ok(ProjectCommand::List));
        assert_eq!(parse_project_command("LIST"), Ok(ProjectCommand::List));
        assert_eq!(parse_project_command("help"), Ok(ProjectCommand::Help));
        assert_eq!(parse_project_command("HELP"), Ok(ProjectCommand::Help));
        assert_eq!(
            parse_project_command("NET proj-a ON"),
            Ok(ProjectCommand::Set {
                project_id: "proj-a".to_string(),
                change: PolicyChange::Net(NetPolicy::On),
            })
        );
        assert!(parse_project_command("list extra").is_err());
        assert!(parse_project_command("help extra").is_err());
    }

    #[test]
    fn parses_allow_outside_workspace_and_allow_all() {
        for (raw, expected) in [
            ("allow-outside-workspace p1 on", true),
            ("allow-outside-workspace p1 true", true),
            ("allow-outside-workspace p1 1", true),
            ("allow_outside_workspace p1 OFF", false),
            ("allow_outside_workspace p1 false", false),
            ("allow-outside-workspace p1 0", false),
        ] {
            assert_eq!(
                parse_project_args(raw),
                Ok((
                    "p1".to_string(),
                    PolicyChange::AllowOutsideWorkspace(expected)
                )),
                "{raw}"
            );
        }
        for bad in [
            "allow-outside-workspace",
            "allow-outside-workspace p1",
            "allow-outside-workspace p1 maybe",
            "allow-outside-workspace p1 on extra",
        ] {
            assert!(parse_project_args(bad).is_err(), "{bad}");
        }

        assert_eq!(
            parse_project_args("allow-all p1 on"),
            Ok((
                "p1".to_string(),
                PolicyChange::AllowAll {
                    enabled: true,
                    ttl_mins: None,
                }
            ))
        );
        assert_eq!(
            parse_project_args("allow_all p1 TRUE 60"),
            Ok((
                "p1".to_string(),
                PolicyChange::AllowAll {
                    enabled: true,
                    ttl_mins: Some(60),
                }
            ))
        );
        assert_eq!(
            parse_project_args("allow-all p1 1 60m"),
            Ok((
                "p1".to_string(),
                PolicyChange::AllowAll {
                    enabled: true,
                    ttl_mins: Some(60),
                }
            ))
        );
        assert_eq!(
            parse_project_args("allow-all p1 on 1440M"),
            Ok((
                "p1".to_string(),
                PolicyChange::AllowAll {
                    enabled: true,
                    ttl_mins: Some(1440),
                }
            ))
        );
        assert_eq!(
            parse_project_args("allow_all p1 off"),
            Ok((
                "p1".to_string(),
                PolicyChange::AllowAll {
                    enabled: false,
                    ttl_mins: None,
                }
            ))
        );

        let ttl_off_err = parse_project_args("allow-all p1 off 30").unwrap_err();
        assert_eq!(ttl_off_err, "TTL only applies when turning allow-all on.");

        for bad in [
            "allow-all",
            "allow-all p1",
            "allow-all p1 ask",
            "allow-all p1 on 0",
            "allow-all p1 on 0m",
            "allow-all p1 on 1441",
            "allow-all p1 on abc",
            "allow-all p1 on -5",
            "allow-all p1 on m",
            "allow-all p1 on 60 extra",
        ] {
            assert!(parse_project_args(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn policy_change_describe_formats_new_variants() {
        assert_eq!(
            PolicyChange::AllowOutsideWorkspace(true).describe(),
            ("allow-outside-workspace", "on".to_string())
        );
        assert_eq!(
            PolicyChange::AllowOutsideWorkspace(false).describe(),
            ("allow-outside-workspace", "off".to_string())
        );
        assert_eq!(
            PolicyChange::AllowAll {
                enabled: true,
                ttl_mins: None,
            }
            .describe(),
            ("allow-all", "on (auto-all)".to_string())
        );
        assert_eq!(
            PolicyChange::AllowAll {
                enabled: true,
                ttl_mins: Some(45),
            }
            .describe(),
            ("allow-all", "on (auto-all, TTL 45m)".to_string())
        );
        assert_eq!(
            PolicyChange::AllowAll {
                enabled: false,
                ttl_mins: None,
            }
            .describe(),
            ("allow-all", "off (ask)".to_string())
        );
    }

    #[test]
    fn usage_and_error_helpers_include_copy_pasteable_commands_and_escape_html() {
        let usage = format_usage_html("my-proj");
        for expected in [
            "/project list",
            "/project net",
            "/project podman",
            "/project git",
            "/project allow-outside-workspace",
            "/project allow-all",
            "/project timeout",
            "<code>/project allow-all my-proj on 60</code>",
            "<code>/project allow-outside-workspace my-proj on</code>",
        ] {
            assert!(
                usage.contains(expected),
                "missing `{expected}` in:\n{usage}"
            );
        }

        let escaped_usage = format_usage_html("<bad&id>");
        assert!(!escaped_usage.contains("<bad&id>"));
        assert!(escaped_usage.contains("&lt;bad&amp;id&gt;"));

        let reg = ProjectRegistry::open(None).unwrap();
        reg.create(
            ProjectSpec {
                id: "mini_harness".into(),
                name: "Mini Harness".into(),
                worker_id: "w-1".into(),
                subdir: "projeler/mini_harness".into(),
                ..ProjectSpec::default()
            },
            "admin",
        )
        .unwrap();
        let projects = reg.list();

        let targeted = format_parse_error_html(
            "allow-all",
            "Expected: /project allow-all <project_id> <on|off> [ttl_mins]",
            &projects,
            None,
        );
        assert!(targeted.contains("<code>/project allow-all mini_harness on 60m</code>"));
        assert!(!targeted.contains("/project podman"));

        let xss_err = format_parse_error_html(
            "net <img src=x> yes",
            "<script>xss</script>",
            &projects,
            None,
        );
        assert!(!xss_err.contains("<script>"));
        assert!(xss_err.contains("&lt;script&gt;"));
        assert!(xss_err.contains("<code>/project net mini_harness on</code>"));

        let unknown = format_unknown_project_html(
            "<bogus>",
            Some(PolicyChange::AllowAll {
                enabled: true,
                ttl_mins: Some(30),
            }),
            &projects,
            None,
        );
        assert!(unknown.contains("&lt;bogus&gt;"));
        assert!(unknown.contains("<b>Available projects:</b> <code>mini_harness</code>"));
        assert!(unknown.contains("<code>/project allow-all mini_harness on 30</code>"));

        let empty_unknown = format_unknown_project_html("missing", None, &[], None);
        assert!(empty_unknown.contains("/projects add &lt;worker_id&gt; &lt;subdir&gt;"));
    }

    #[test]
    fn project_list_html_renders_empty_and_populated_details_safely() {
        let empty = format_project_list_html(&[], |_| None, &ChatTarget::Main, 1000, None);
        assert!(empty.contains("/projects add &lt;worker_id&gt; &lt;subdir&gt;"));
        assert!(empty.contains("<b>Quick commands:</b>"));
        assert!(empty.contains("<code>/project allow-all mini-harness on 60</code>"));

        let reg = ProjectRegistry::open(None).unwrap();
        reg.create(
            ProjectSpec {
                id: "alpha".into(),
                name: "Alpha <Repo>".into(),
                worker_id: "w-1".into(),
                subdir: "apps/alpha".into(),
                ..ProjectSpec::default()
            },
            "admin",
        )
        .unwrap();
        reg.set_allow_outside_workspace("alpha", true).unwrap();
        reg.set_permission(
            "alpha",
            ProjectPermission {
                mode: PermissionMode::AutoAll,
                unattended_until: Some(1000 + 120),
            },
        )
        .unwrap();
        reg.set_manager_timeout("alpha", Some(900)).unwrap();

        reg.create(
            ProjectSpec {
                id: "beta".into(),
                name: "Beta".into(),
                worker_id: "w-2".into(),
                subdir: "apps/beta".into(),
                ..ProjectSpec::default()
            },
            "admin",
        )
        .unwrap();
        reg.set_permission(
            "beta",
            ProjectPermission {
                mode: PermissionMode::AutoAll,
                unattended_until: Some(900),
            },
        )
        .unwrap();

        let projects = reg.list();
        let html = format_project_list_html(
            &projects,
            |id| if id == "beta" { Some(1000 + 300) } else { None },
            &ChatTarget::Project {
                project_id: "alpha".to_string(),
            },
            1000,
            None,
        );
        assert!(html.contains("<code>alpha</code> — Alpha &lt;Repo&gt; [active] ◀ <b>aktif</b>"));
        assert!(html.contains("Worker: <code>w-1</code> · Subdir: <code>apps/alpha</code>"));
        assert!(html.contains("<b>auto-all</b> (TTL 2m left)"));
        assert!(html.contains("outside=<code>on</code>"));
        assert!(html.contains("timeout=<code>900s</code>"));
        assert!(html.contains("<b>auto-all</b> (expired -&gt; ask) + <b>YOLO</b> (5m left)"));
        assert!(html.contains("<b>Quick commands:</b>"));
        assert!(html.contains("<code>/project allow-all alpha on 60</code>"));
    }

    #[test]
    fn allowed_requires_admin_dm_with_matching_user_and_chat_id() {
        let admin_dm = TgPrincipal {
            user_id: 1111,
            user_name: "alice".into(),
            chat_id: 1111,
            thread_id: None,
            level: AdminLevel::Admin,
            toolset: harness_core::tools::Toolset::All,
            static_admin: true,
        };
        assert!(allowed(&admin_dm));

        let group_admin = TgPrincipal {
            chat_id: -10012345,
            ..admin_dm.clone()
        };
        assert!(!allowed(&group_admin));

        let mismatched_dm = TgPrincipal {
            chat_id: 2222,
            ..admin_dm.clone()
        };
        assert!(!allowed(&mismatched_dm));

        let dm_op = TgPrincipal {
            level: AdminLevel::Operator,
            ..admin_dm
        };
        assert!(!allowed(&dm_op));
    }

    #[test]
    fn registry_set_git_policy_updates_and_returns_previous() {
        let reg = ProjectRegistry::open(None).unwrap();
        reg.create(
            ProjectSpec {
                id: "myproj".into(),
                name: "MyProj".into(),
                worker_id: "w-1".into(),
                subdir: "myproj".into(),
                ..ProjectSpec::default()
            },
            "admin",
        )
        .unwrap();

        assert_eq!(reg.get("myproj").unwrap().escape.git_policy, GitPolicy::Off);
        let (updated, prev) = reg.set_git_policy("myproj", GitPolicy::On).unwrap();
        assert_eq!(prev, GitPolicy::Off);
        assert_eq!(updated.escape.git_policy, GitPolicy::On);
        assert_eq!(reg.get("myproj").unwrap().escape.git_policy, GitPolicy::On);
    }
}
