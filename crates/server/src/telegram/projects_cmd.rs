//! `/projects`: list, inspect, bind chats/threads to project Middle Managers, and add/archive
//! projects (Admin + private DM only).
//!
//! Security contract:
//! - Coarse command gate is `Viewer`; every subcommand enforces its own ACL.
//! - Denials are silent except for a `tg.denied` audit record.
//! - `list` / `info` hide worker and subdir paths in groups (and for non-Admins).
//! - `use` / `main` require Operator+ in DMs and Admin+ in groups, and forbid `Notify` chats.
//! - `add` / `remove` require Admin + private DM and execute directly without step-up confirmation.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::path::Path;
use std::sync::Arc;

use harness_core::fleet::proto::ProbeOutcome;
use harness_core::permission::PermissionMode;
use serde_json::json;

use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::project_naming::{RESERVED_IDS, display_name_from_path, project_id_from_path};
use crate::projects::{Project, ProjectSpec, ProjectStatus, valid_project_id, valid_relative_path};
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::project_cmd;
use crate::telegram::project_route::check_principal_can_route;
use crate::telegram::targets::ChatTarget;

const USAGE: &str = "<code>/projects list</code>\n\
    <code>/projects info &lt;id&gt;</code>\n\
    <code>/projects use &lt;id&gt;</code>\n\
    <code>/projects main</code>\n\
    <code>/projects add &lt;worker&gt; &lt;path&gt; [as &lt;id&gt;]</code>\n\
    <code>/projects remove &lt;id&gt;</code>\n\
    <code>/projects net|podman &lt;id&gt; &lt;off|ask|on&gt;</code>\n\
    <code>/projects git &lt;id&gt; &lt;off|on&gt;</code>\n\
    <code>/projects timeout &lt;id&gt; &lt;secs|0|default&gt;</code>\n\
    <code>/projects allow-outside-workspace &lt;id&gt; &lt;on|off&gt;</code>\n\
    <code>/projects allow-all &lt;id&gt; &lt;on [mins]|off&gt;</code>\n\
    \n\
    <b>Örnekler:</b>\n\
    • <code>/projects list</code>\n\
    • <code>/projects info mini-harness</code>\n\
    • <code>/projects use mini-harness</code>\n\
    • <code>/projects allow-outside-workspace mini-harness on</code>\n\
    • <code>/projects allow-all mini-harness on 60</code>";

fn is_admin_dm(principal: &TgPrincipal) -> bool {
    principal.level >= AdminLevel::Admin
        && principal.chat_id > 0
        && principal.chat_id == principal.user_id
}

fn deny(hub: &TelegramHub, principal: &TgPrincipal, subcommand: &str, reason: &str) {
    hub.core.audit.denied(
        "tg.denied",
        principal.audit_actor(),
        None,
        json!({
            "command": "projects",
            "subcommand": subcommand,
            "chat_id": principal.chat_id,
        }),
        reason,
    );
}

fn status_label(status: ProjectStatus) -> &'static str {
    match status {
        ProjectStatus::Active => "active",
        ProjectStatus::Paused => "paused",
        ProjectStatus::Archived => "archived",
    }
}

fn example_project_id(hub: &TelegramHub) -> String {
    hub.core
        .fleet
        .projects
        .list()
        .into_iter()
        .next()
        .map(|p| p.id)
        .unwrap_or_else(|| "mini-harness".to_string())
}

fn available_projects_hint(hub: &TelegramHub) -> String {
    let projects = hub.core.fleet.projects.list();
    if projects.is_empty() {
        "Kayıtlı proje yok.".to_string()
    } else {
        let ids: Vec<String> = projects
            .iter()
            .map(|p| format!("<code>{}</code>", hub.safe_html(&p.id)))
            .collect();
        format!("Mevcut projeler: {}", ids.join(", "))
    }
}

fn format_permission_annotation(hub: &TelegramHub, p: &Project, now: u64) -> String {
    let mut parts = Vec::new();
    if p.permission.mode == PermissionMode::AutoAll {
        if let Some(until) = p.permission.unattended_until {
            if until > now {
                let mins = (until - now).div_ceil(60);
                parts.push(format!("{mins}m left"));
            } else {
                parts.push("expired -&gt; ask".to_string());
            }
        }
    }
    if let Some(yolo_until) = hub.core.fleet.projects.yolo_expires_at(&p.id, now) {
        if yolo_until > now {
            let mins = (yolo_until - now).div_ceil(60);
            parts.push(format!("YOLO {mins}m"));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

/// Parses `add` arguments: `<worker> <path> [as <id>]`.
pub(crate) fn parse_add_args(rest: &str) -> Result<(String, String, Option<String>), String> {
    let parts: Vec<&str> = rest.split_whitespace().collect();
    match parts.as_slice() {
        [worker, path] => Ok(((*worker).to_string(), (*path).to_string(), None)),
        [worker, path, kw, id] if kw.eq_ignore_ascii_case("as") => Ok((
            (*worker).to_string(),
            (*path).to_string(),
            Some((*id).to_string()),
        )),
        _ => Err("Kullanım: /projects add <worker> <path> [as <id>]".to_string()),
    }
}

/// Resolves a user-supplied path against `worker_root` (if absolute) and validates it as a
/// plain relative subdir.
pub(crate) fn normalize_subdir(raw_path: &str, worker_root: &str) -> Result<String, String> {
    let trimmed = raw_path.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("proje dizini boş olamaz".to_string());
    }
    let rel = if trimmed.starts_with('/') {
        let root = worker_root.trim().trim_end_matches('/');
        if root.is_empty() {
            return Err("worker kök dizini bilinmiyor; göreli yol verin".to_string());
        }
        let stripped = Path::new(trimmed)
            .strip_prefix(Path::new(root))
            .map_err(|_| format!("yol worker kök dizini (`{root}`) altında değil"))?;
        stripped
            .to_str()
            .ok_or_else(|| "yol geçerli UTF-8 değil".to_string())?
            .to_string()
    } else {
        trimmed.to_string()
    };
    if !valid_relative_path(&rel) {
        return Err("dizin göreli ve `..` içermeyen bir yol olmalıdır".to_string());
    }
    Ok(rel)
}

/// Suggests a non-colliding id of the form `{id}-{worker}` sanitized to valid project id rules.
pub(crate) fn suggest_collision_id(id: &str, worker_id: &str) -> String {
    let worker_slug: String = worker_id
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let combined = format!(
        "{id}-{}",
        worker_slug.trim_matches(|c| c == '-' || c == '_')
    );
    let mut out: String = combined.chars().take(48).collect();
    while out.ends_with('-') || out.ends_with('_') {
        out.pop();
    }
    if valid_project_id(&out) {
        out
    } else {
        format!("{id}-2")
    }
}

pub(crate) async fn handle_projects(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        handle_list(hub, principal, reply_to).await;
        return;
    }
    let mut split = trimmed.splitn(2, char::is_whitespace);
    let sub = split.next().unwrap_or("").to_ascii_lowercase();
    let rest = split.next().unwrap_or("").trim();

    match sub.as_str() {
        "list" => handle_list(hub, principal, reply_to).await,
        "info" => handle_info(hub, principal, reply_to, rest).await,
        "use" => handle_use(hub, principal, reply_to, rest).await,
        "main" => handle_main(hub, principal, reply_to).await,
        "add" => handle_add(hub, principal, reply_to, rest).await,
        "remove" => handle_remove(hub, principal, reply_to, rest).await,
        "net"
        | "podman"
        | "git"
        | "timeout"
        | "allow-outside-workspace"
        | "allow_outside_workspace"
        | "allow-all"
        | "allow_all" => {
            Box::pin(project_cmd::handle_project(
                hub, principal, reply_to, trimmed,
            ))
            .await
        }
        _ => {
            let ex = hub.safe_html(&example_project_id(hub));
            let html = format!(
                "❓ Bilinmeyen alt komut: <code>{}</code>\n\n{USAGE}\n\n\
                <b>Hızlı dene:</b>\n\
                • <code>/projects info {ex}</code>\n\
                • <code>/projects use {ex}</code>",
                hub.safe_html(&sub),
            );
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
    }
}

async fn handle_list(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: i64) {
    let projects = hub.core.fleet.projects.list();
    let current = hub.targets.resolve(principal.chat_id, principal.thread_id);
    let show_paths = is_admin_dm(principal);

    let current_label = match &current {
        ChatTarget::Main => "MainAgent".to_string(),
        ChatTarget::Project { project_id } => format!("<code>{}</code>", hub.safe_html(project_id)),
    };

    if projects.is_empty() {
        let html = format!("📁 <b>Projeler</b>\nKayıtlı proje yok.\nAktif hedef: {current_label}");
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

    let mut lines = Vec::with_capacity(projects.len() + 2);
    lines.push(format!("📁 <b>Projeler ({})</b>", projects.len()));
    let now = now_unix();
    for p in &projects {
        let active_mark = match &current {
            ChatTarget::Project { project_id } if project_id == &p.id => " ◀ <b>aktif</b>",
            _ => "",
        };
        if show_paths {
            let perm_note = format_permission_annotation(hub, p, now);
            let outside = if p.escape.allow_outside_workspace {
                "on"
            } else {
                "off"
            };
            let escape_mode = project_cmd::escape_mode_label(p.escape.mode);
            let timeout_part = match p.manager.timeout_secs {
                Some(0) => ", timeout=0 (unlimited)".to_string(),
                Some(s) => format!(", timeout={s}s"),
                None => String::new(),
            };
            lines.push(format!(
                "• <code>{}</code> — {} [{}] — <code>{}:{}</code>{active_mark}\n  perm=<code>{}</code>{perm_note} | mode=<code>{escape_mode}</code>, outside=<code>{outside}</code>, net=<code>{}</code>, podman=<code>{}</code>, git=<code>{}</code>{timeout_part}",
                hub.safe_html(&p.id),
                hub.safe_html(&p.name),
                status_label(p.status),
                hub.safe_html(&p.worker_id),
                hub.safe_html(&p.subdir),
                p.permission.mode,
                p.escape.net_policy,
                p.escape.podman_policy,
                p.escape.git_policy,
            ));
        } else {
            lines.push(format!(
                "• <code>{}</code> — {} [{}]{active_mark}",
                hub.safe_html(&p.id),
                hub.safe_html(&p.name),
                status_label(p.status),
            ));
        }
    }
    lines.push(format!("\nAktif hedef: {current_label}"));

    let _ = hub
        .send_rendered(
            principal.chat_id,
            principal.thread_id,
            Some(reply_to),
            &lines.join("\n"),
            true,
            false,
            "projects.txt",
        )
        .await;
}

async fn handle_info(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: i64, id: &str) {
    if id.is_empty() {
        let ex = hub.safe_html(&example_project_id(hub));
        let hint = available_projects_hint(hub);
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                format!(
                    "Kullanım: <code>/projects info &lt;id&gt;</code>\nÖrnek: <code>/projects info {ex}</code>\n{hint}"
                ),
                None,
            )
            .await;
        return;
    }
    let Some(p) = hub.core.fleet.projects.get(id) else {
        let hint = available_projects_hint(hub);
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                format!(
                    "❌ Proje bulunamadı: <code>{}</code>\n{hint}",
                    hub.safe_html(id)
                ),
                None,
            )
            .await;
        return;
    };
    let current = hub.targets.resolve(principal.chat_id, principal.thread_id);
    let current_label = match &current {
        ChatTarget::Main => "MainAgent".to_string(),
        ChatTarget::Project { project_id } => format!("<code>{}</code>", hub.safe_html(project_id)),
    };
    let mut lines = vec![
        format!("📁 <b>Proje:</b> <code>{}</code>", hub.safe_html(&p.id)),
        format!("<b>Ad:</b> {}", hub.safe_html(&p.name)),
        format!("<b>Durum:</b> {}", status_label(p.status)),
    ];
    if is_admin_dm(principal) {
        let now = now_unix();
        let perm_note = format_permission_annotation(hub, &p, now);
        let outside = if p.escape.allow_outside_workspace {
            "on"
        } else {
            "off"
        };
        let escape_mode = project_cmd::escape_mode_label(p.escape.mode);
        lines.push(format!(
            "<b>Worker:</b> <code>{}</code>",
            hub.safe_html(&p.worker_id)
        ));
        lines.push(format!(
            "<b>Dizin:</b> <code>{}</code>",
            hub.safe_html(&p.subdir)
        ));
        lines.push(format!(
            "<b>İzin modu:</b> <b>{}</b>{perm_note}",
            p.permission.mode
        ));
        lines.push(format!(
            "<b>Kaçış politikaları:</b> mode=<code>{escape_mode}</code>, allow-outside-workspace=<code>{outside}</code>, net=<code>{}</code>, podman=<code>{}</code>, git=<code>{}</code>",
            p.escape.net_policy,
            p.escape.podman_policy,
            p.escape.git_policy
        ));
        match p.manager.timeout_secs {
            Some(0) => lines.push("<b>Timeout:</b> <code>0 (unlimited)</code>".to_string()),
            Some(s) => lines.push(format!("<b>Timeout:</b> <code>{s}s</code>")),
            None => {}
        }
    }
    lines.push(format!("<b>Bu sohbetin hedefi:</b> {current_label}"));

    let _ = hub
        .send_html(
            principal.chat_id,
            principal.thread_id,
            Some(reply_to),
            lines.join("\n"),
            None,
        )
        .await;
}

async fn handle_use(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: i64, id: &str) {
    if let Err(reason) = check_principal_can_route(hub, principal) {
        deny(hub, principal, "use", reason);
        return;
    }
    if id.is_empty() {
        let ex = hub.safe_html(&example_project_id(hub));
        let hint = available_projects_hint(hub);
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                format!(
                    "Kullanım: <code>/projects use &lt;id&gt;</code>\nÖrnek: <code>/projects use {ex}</code>\n{hint}"
                ),
                None,
            )
            .await;
        return;
    }
    let Some(project) = hub.core.fleet.projects.get(id) else {
        let hint = available_projects_hint(hub);
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                format!(
                    "❌ Proje bulunamadı: <code>{}</code>\n{hint}",
                    hub.safe_html(id)
                ),
                None,
            )
            .await;
        return;
    };
    if project.status != ProjectStatus::Active {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                format!(
                    "❌ Proje <code>{}</code> aktif değil ({}).",
                    hub.safe_html(&project.id),
                    status_label(project.status)
                ),
                None,
            )
            .await;
        return;
    }
    if let Err(err) = hub.targets.set(
        principal.chat_id,
        principal.thread_id,
        ChatTarget::Project {
            project_id: project.id.clone(),
        },
        principal.user_id,
    ) {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                format!("❌ Hedef kaydedilemedi: {}", hub.safe_html(&err)),
                None,
            )
            .await;
        return;
    }
    hub.core.audit.ok(
        "tg.target.set",
        principal.audit_actor(),
        Some(project.id.clone()),
        json!({
            "chat_id": principal.chat_id,
            "thread_id": principal.thread_id,
            "target": project.id,
        }),
    );
    let _ = hub
        .send_html(
            principal.chat_id,
            principal.thread_id,
            Some(reply_to),
            format!(
                "✅ Bu sohbet artık <code>{}</code> proje manager kanalına bağlı.\nMainAgent'a dönmek için <code>/projects main</code> yazabilirsin.",
                hub.safe_html(&project.id)
            ),
            None,
        )
        .await;
}

async fn handle_main(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: i64) {
    if let Err(reason) = check_principal_can_route(hub, principal) {
        deny(hub, principal, "main", reason);
        return;
    }
    let res = if principal.thread_id.is_some()
        && hub.targets.resolve(principal.chat_id, None) != ChatTarget::Main
    {
        hub.targets
            .set(
                principal.chat_id,
                principal.thread_id,
                ChatTarget::Main,
                principal.user_id,
            )
            .map(|()| ())
    } else {
        hub.targets
            .clear(principal.chat_id, principal.thread_id)
            .map(|_| ())
    };
    if let Err(err) = res {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                format!("❌ Hedef güncellenemedi: {}", hub.safe_html(&err)),
                None,
            )
            .await;
        return;
    }
    hub.core.audit.ok(
        "tg.target.set",
        principal.audit_actor(),
        Some("main".to_string()),
        json!({
            "chat_id": principal.chat_id,
            "thread_id": principal.thread_id,
            "target": "main",
        }),
    );
    let _ = hub
        .send_html(
            principal.chat_id,
            principal.thread_id,
            Some(reply_to),
            "✅ Bu sohbet tekrar <b>MainAgent</b>'a yönlendirildi.".to_string(),
            None,
        )
        .await;
}

async fn handle_add(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: i64, rest: &str) {
    if !is_admin_dm(principal) {
        deny(hub, principal, "add", "admin + private chat required");
        return;
    }
    let reply_to = Some(reply_to);
    let (worker_id, raw_path, explicit_id) = match parse_add_args(rest) {
        Ok(parsed) => parsed,
        Err(msg) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    format!("❌ {}", hub.safe_html(&msg)),
                    None,
                )
                .await;
            return;
        }
    };

    let Some(worker) = hub.core.fleet.worker(&worker_id) else {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                format!(
                    "❌ Worker <code>{}</code> çevrimiçi değil.",
                    hub.safe_html(&worker_id)
                ),
                None,
            )
            .await;
        return;
    };
    if !worker.caps().probe_subdir {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                format!(
                    "❌ Worker <code>{}</code> dizin doğrulamayı (probe_subdir) desteklemiyor.",
                    hub.safe_html(&worker_id)
                ),
                None,
            )
            .await;
        return;
    }

    let subdir = match normalize_subdir(&raw_path, &worker.info.cwd) {
        Ok(s) => s,
        Err(msg) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    format!("❌ {}", hub.safe_html(&msg)),
                    None,
                )
                .await;
            return;
        }
    };

    let id = match explicit_id {
        Some(id) => {
            if !valid_project_id(&id) {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        "❌ Proje id `[a-z0-9][a-z0-9_-]{0,47}` biçiminde olmalıdır.".to_string(),
                        None,
                    )
                    .await;
                return;
            }
            if RESERVED_IDS.contains(&id.as_str()) {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        format!(
                            "❌ <code>{}</code> ayrılmış bir komut adıdır; başka bir id seçin.",
                            hub.safe_html(&id)
                        ),
                        None,
                    )
                    .await;
                return;
            }
            id
        }
        None => match project_id_from_path(&subdir) {
            Ok(id) => id,
            Err((_, msg)) => {
                let _ = hub
                    .send_html(
                        principal.chat_id,
                        principal.thread_id,
                        reply_to,
                        format!("❌ {}", hub.safe_html(&msg)),
                        None,
                    )
                    .await;
                return;
            }
        },
    };

    let name = match display_name_from_path(&subdir) {
        Ok(n) => n,
        Err((_, msg)) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    format!("❌ {}", hub.safe_html(&msg)),
                    None,
                )
                .await;
            return;
        }
    };

    if hub.core.fleet.projects.get(&id).is_some() {
        let suggestion = suggest_collision_id(&id, &worker_id);
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                format!(
                    "❌ <code>{}</code> id'si zaten mevcut. Alternatif olarak <code>/projects add {} {} as {}</code> kullanabilirsin.",
                    hub.safe_html(&id),
                    hub.safe_html(&worker_id),
                    hub.safe_html(&subdir),
                    hub.safe_html(&suggestion),
                ),
                None,
            )
            .await;
        return;
    }

    match hub.core.fleet.ensure_subdir(&worker_id, &subdir).await {
        Ok(ProbeOutcome::Ok { is_dir: true }) => {}
        Ok(ProbeOutcome::Ok { is_dir: false }) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    format!(
                        "❌ <code>{}</code> yolunda zaten bir dosya mevcut (dizin değil).",
                        hub.safe_html(&subdir)
                    ),
                    None,
                )
                .await;
            return;
        }
        Ok(ProbeOutcome::NotFound) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    format!(
                        "❌ <code>{}</code> dizini <code>{}</code> üzerinde oluşturulamadı.",
                        hub.safe_html(&subdir),
                        hub.safe_html(&worker_id),
                    ),
                    None,
                )
                .await;
            return;
        }
        Ok(ProbeOutcome::OutsideRoot) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    "❌ Yol worker kök dizini dışında.".to_string(),
                    None,
                )
                .await;
            return;
        }
        Ok(ProbeOutcome::Error { msg }) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    format!("❌ Dizin oluşturma/kontrol hatası: {}", hub.safe_html(&msg)),
                    None,
                )
                .await;
            return;
        }
        Err(err) => {
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    reply_to,
                    format!(
                        "❌ Worker dizin kontrolü başarısız: {}",
                        hub.safe_html(&format!("{err:#}"))
                    ),
                    None,
                )
                .await;
            return;
        }
    }

    if let Some(html) = execute_project_add(hub, principal, id, name, worker_id, subdir) {
        let _ = hub
            .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
            .await;
    }
}

async fn handle_remove(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: i64, id: &str) {
    if !is_admin_dm(principal) {
        deny(hub, principal, "remove", "admin + private chat required");
        return;
    }
    let reply_to = Some(reply_to);
    if id.is_empty() {
        let ex = hub.safe_html(&example_project_id(hub));
        let hint = available_projects_hint(hub);
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                format!(
                    "Kullanım: <code>/projects remove &lt;id&gt;</code>\nÖrnek: <code>/projects remove {ex}</code>\n{hint}"
                ),
                None,
            )
            .await;
        return;
    }
    let Some(project) = hub.core.fleet.projects.get(id) else {
        let hint = available_projects_hint(hub);
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                format!(
                    "❌ Proje bulunamadı: <code>{}</code>\n{hint}",
                    hub.safe_html(id)
                ),
                None,
            )
            .await;
        return;
    };
    if project.status == ProjectStatus::Archived {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                format!(
                    "ℹ️ Proje <code>{}</code> zaten arşivlenmiş.",
                    hub.safe_html(&project.id)
                ),
                None,
            )
            .await;
        return;
    }

    if let Some(html) = execute_project_remove(hub, principal, &project.id).await {
        let _ = hub
            .send_html(principal.chat_id, principal.thread_id, reply_to, html, None)
            .await;
    }
}

/// Applies `/projects add` directly after Admin + private-DM check & collision guard.
/// Returns `None` on authorization denial (silent).
pub(crate) fn execute_project_add(
    hub: &TelegramHub,
    principal: &TgPrincipal,
    id: String,
    name: String,
    worker_id: String,
    subdir: String,
) -> Option<String> {
    if !is_admin_dm(principal) {
        deny(hub, principal, "add", "admin + private chat required");
        return None;
    }
    if hub.core.fleet.projects.get(&id).is_some() {
        let suggestion = suggest_collision_id(&id, &worker_id);
        return Some(format!(
            "❌ Proje <code>{}</code> zaten mevcut (öneri: <code>{}</code>).",
            hub.safe_html(&id),
            hub.safe_html(&suggestion),
        ));
    }
    let spec = ProjectSpec {
        id: id.clone(),
        name,
        worker_id: worker_id.clone(),
        subdir: subdir.clone(),
        ..ProjectSpec::default()
    };
    let created_by = format!("tg:{}", principal.user_id);
    Some(match hub.core.fleet.projects.create(spec, &created_by) {
        Ok(project) => {
            hub.core.audit.ok(
                "tg.project.add",
                principal.audit_actor(),
                Some(project.id.clone()),
                json!({
                    "worker_id": project.worker_id,
                    "subdir": project.subdir,
                }),
            );
            format!(
                "✅ Proje oluşturuldu: <code>{}</code>\n<b>Ad:</b> {}\n<b>Worker:</b> <code>{}</code>\n<b>Dizin:</b> <code>{}</code>",
                hub.safe_html(&project.id),
                hub.safe_html(&project.name),
                hub.safe_html(&project.worker_id),
                hub.safe_html(&project.subdir),
            )
        }
        Err((_, msg)) => format!("❌ {}", hub.safe_html(&msg)),
    })
}

/// Applies `/projects remove` (archives project, purges targets & origins, notifies bound chats).
/// Returns `None` on authorization denial (silent).
pub(crate) async fn execute_project_remove(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    project_id: &str,
) -> Option<String> {
    if !is_admin_dm(principal) {
        deny(hub, principal, "remove", "admin + private chat required");
        return None;
    }
    let archived = hub
        .core
        .fleet
        .projects
        .set_status(project_id, ProjectStatus::Archived);
    match archived {
        Ok(_) => {
            let affected = hub.targets.purge_project(project_id);
            hub.core.fleet.origins.revoke_project(project_id);
            hub.core.audit.ok(
                "tg.project.remove",
                principal.audit_actor(),
                Some(project_id.to_string()),
                json!({ "purged_chats": affected.len() }),
            );
            let notice = format!(
                "ℹ️ Proje <code>{}</code> arşivlendi. Bu sohbet tekrar <b>MainAgent</b>'a yönlendirildi.",
                hub.safe_html(project_id)
            );
            for (chat_id, thread_id) in affected {
                let _ = hub
                    .send_html(chat_id, thread_id, None, notice.clone(), None)
                    .await;
            }
            Some(format!(
                "✅ Proje arşivlendi: <code>{}</code>",
                hub.safe_html(project_id)
            ))
        }
        Err((_, msg)) => Some(format!("❌ {}", hub.safe_html(&msg))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_add_args_with_and_without_alias() {
        assert_eq!(
            parse_add_args("w-1 projeler/mini_harness"),
            Ok(("w-1".to_string(), "projeler/mini_harness".to_string(), None))
        );
        assert_eq!(
            parse_add_args("w-1 projeler/mini_harness AS mh-prod"),
            Ok((
                "w-1".to_string(),
                "projeler/mini_harness".to_string(),
                Some("mh-prod".to_string())
            ))
        );
        for bad in ["", "w-1", "w-1 a b", "w-1 a as", "w-1 a as b c"] {
            assert!(parse_add_args(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn normalizes_relative_and_absolute_paths_against_worker_root() {
        assert_eq!(
            normalize_subdir("projeler/mini_harness/", "/home/efe").unwrap(),
            "projeler/mini_harness"
        );
        assert_eq!(
            normalize_subdir("/home/efe/projeler/mini_harness", "/home/efe").unwrap(),
            "projeler/mini_harness"
        );
        assert!(normalize_subdir("/etc/passwd", "/home/efe").is_err());
        assert!(normalize_subdir("/home/efe/app", "").is_err());
        assert!(normalize_subdir("../escape", "/home/efe").is_err());
    }

    #[test]
    fn collision_suggestion_produces_valid_id() {
        let s = suggest_collision_id("mini_harness", "worker.01");
        assert_eq!(s, "mini_harness-worker-01");
        assert!(valid_project_id(&s));
    }
}
