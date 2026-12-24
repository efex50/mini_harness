//! `/agents`: live hierarchical tree of Main Agent, active handoffs, and running worker agents.
//!
//! Security contract (`AGENTS.md` §3):
//! - Mirrors `/tasks` access rules: never available to personal/non-admin users or in `Notify`
//!   chats; unauthorized callers receive no reply and are audited as `tg.denied`.
//! - Every dynamic field passes through `hub.safe_html(...)` (secret redaction BEFORE HTML
//!   escaping), and output is chunked within Telegram's message limits.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::sync::Arc;

use serde_json::json;

use crate::fleet::server::{
    AgentTrackingState, HandoffAgentsNode, LiveAgentNode, LiveAgentsTree, MainAgentNode,
    TaskAgentsNode,
};
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::workflow::HandoffState;
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::project_route::is_notify_chat;
use crate::telegram::render::{
    MAX_CHUNK_CHARS, MAX_CHUNKS_BEFORE_DOCUMENT, split_html_preserving_pre,
};
use crate::telegram::user_workspace;

const NO_ACTIVE_AGENTS_HTML: &str = "🤖 Şu an aktif ajan yok.";

/// Handles `/agents` with the same access rule as `/tasks` and renders a compact HTML tree.
pub(crate) async fn handle(hub: &Arc<TelegramHub>, principal: &TgPrincipal, reply_to: Option<i64>) {
    if user_workspace::is_personal(principal)
        || principal.level < AdminLevel::Viewer
        || is_notify_chat(hub, principal.chat_id)
    {
        let reason = if user_workspace::is_personal(principal) {
            "command not available in a personal workspace"
        } else if is_notify_chat(hub, principal.chat_id) {
            "notify chat forbidden"
        } else {
            "insufficient role for /agents"
        };
        hub.core.audit.denied(
            "tg.denied",
            principal.audit_actor(),
            None,
            json!({
                "command": "agents",
                "chat_id": principal.chat_id,
            }),
            reason,
        );
        return;
    }

    let tree = hub.core.live_agents_tree();
    if !tree.has_active_agents() {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                NO_ACTIVE_AGENTS_HTML.to_string(),
                None,
            )
            .await;
        return;
    }

    let html = format_agents_html(&tree, |s| hub.safe_html(s));
    let chunks = split_html_preserving_pre(&html, MAX_CHUNK_CHARS);
    let truncated = chunks.len() > MAX_CHUNKS_BEFORE_DOCUMENT;
    let total = chunks.len().min(MAX_CHUNKS_BEFORE_DOCUMENT);
    for (idx, mut chunk) in chunks
        .into_iter()
        .take(MAX_CHUNKS_BEFORE_DOCUMENT)
        .enumerate()
    {
        if truncated && idx + 1 == total {
            const TRUNC_NOTE: &str = "\n<i>… (kısaltıldı)</i>";
            if chunk.chars().count() + TRUNC_NOTE.chars().count() <= MAX_CHUNK_CHARS {
                chunk.push_str(TRUNC_NOTE);
            }
        }
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                reply_to,
                chunk,
                None,
            )
            .await;
    }
}

fn format_duration_compact(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn format_backend_model(backend: &str, model: Option<&str>) -> String {
    match (
        backend.trim(),
        model.map(str::trim).filter(|m| !m.is_empty()),
    ) {
        ("", Some(m)) => m.to_string(),
        (b, Some(m)) => format!("{b}/{m}"),
        (b, None) => b.to_string(),
    }
}

fn handoff_badge(state: HandoffState) -> (&'static str, &'static str) {
    match state {
        HandoffState::Running => ("🔄", "running"),
        HandoffState::AwaitingHuman => ("🟡", "awaiting_human"),
        HandoffState::Done => ("✅", "done"),
        HandoffState::Failed => ("❌", "failed"),
        HandoffState::Cancelled => ("⚪", "cancelled"),
    }
}

fn node_status_icon(node: &LiveAgentNode) -> &'static str {
    if node.finished {
        if node.step.as_deref() == Some("failed") {
            "❌"
        } else {
            "✅"
        }
    } else if node.step.as_deref() == Some("waiting") {
        "⏳"
    } else {
        "🟢"
    }
}

fn push_node_lines(
    lines: &mut Vec<String>,
    node: &LiveAgentNode,
    prefix: &str,
    child_indent: &str,
    escape: &impl Fn(&str) -> String,
) {
    let icon = node_status_icon(node);
    let mut line = format!("{prefix}{icon} <b>{}</b>", escape(&node.role));
    if node.id != "manager" && node.id != node.role {
        line.push_str(&format!(" [<code>{}</code>]", escape(&node.id)));
    }
    let bm = format_backend_model(&node.backend, node.model.as_deref());
    if !bm.is_empty() {
        line.push_str(&format!(" <code>{}</code>", escape(&bm)));
    }
    if let Some(account) = node.account.as_deref().filter(|a| !a.is_empty()) {
        line.push_str(&format!(" @<code>{}</code>", escape(account)));
    }
    if let Some(tool) = node.current_tool.as_deref().filter(|t| !t.is_empty()) {
        line.push_str(&format!(" · 🔧 <code>{}</code>", escape(tool)));
    } else if let Some(step) = node.step.as_deref().filter(|s| !s.is_empty()) {
        line.push_str(&format!(" · <i>{}</i>", escape(step)));
    }
    line.push_str(&format!(
        " · {} (idle {})",
        format_duration_compact(node.elapsed_ms),
        format_duration_compact(node.idle_ms)
    ));
    if node.stalled {
        line.push_str(" ⚠️");
    }
    lines.push(line);

    let len = node.children.len();
    for (idx, child) in node.children.iter().enumerate() {
        let is_last = idx + 1 == len;
        let branch = if is_last { "└─ " } else { "├─ " };
        let next_indent = if is_last { "   " } else { "│  " };
        push_node_lines(
            lines,
            child,
            &format!("{child_indent}{branch}"),
            &format!("{child_indent}{next_indent}"),
            escape,
        );
    }
}

fn push_task_children(
    lines: &mut Vec<String>,
    task: &TaskAgentsNode,
    indent: &str,
    escape: &impl Fn(&str) -> String,
) {
    match task.tracking {
        AgentTrackingState::Unavailable => {
            lines.push(format!(
                "{indent}└─ ⚪ <code>{}</code> @ <code>{}</code> · <i>takip yok (unavailable)</i>",
                escape(&task.task_id),
                escape(&task.worker_id)
            ));
        }
        AgentTrackingState::Live if task.nodes.is_empty() => {
            lines.push(format!(
                "{indent}└─ ⏳ <code>{}</code> @ <code>{}</code> · <i>başlatılıyor</i>",
                escape(&task.task_id),
                escape(&task.worker_id)
            ));
        }
        AgentTrackingState::Live => {
            let len = task.nodes.len();
            for (idx, node) in task.nodes.iter().enumerate() {
                let is_last = idx + 1 == len;
                let branch = if is_last { "└─ " } else { "├─ " };
                let next_indent = if is_last { "   " } else { "│  " };
                push_node_lines(
                    lines,
                    node,
                    &format!("{indent}{branch}"),
                    &format!("{indent}{next_indent}"),
                    escape,
                );
            }
        }
    }
}

fn push_handoff_lines(
    lines: &mut Vec<String>,
    handoff: &HandoffAgentsNode,
    is_last: bool,
    escape: &impl Fn(&str) -> String,
) {
    let branch = if is_last { "└─ " } else { "├─ " };
    let child_indent = if is_last { "   " } else { "│  " };
    let (icon, state_label) = handoff_badge(handoff.state);
    let mut line = format!(
        "{branch}{icon} <code>{}</code> [<code>{}</code>]",
        escape(&handoff.id),
        escape(state_label)
    );
    if let Some(pid) = handoff.project_id.as_deref().filter(|p| !p.is_empty()) {
        line.push_str(&format!(" (<code>{}</code>)", escape(pid)));
    }
    if !handoff.title.is_empty() {
        line.push(' ');
        line.push_str(&escape(&handoff.title));
    }
    lines.push(line);

    if let Some(ref task) = handoff.task {
        push_task_children(lines, task, child_indent, escape);
    }
}

fn push_main_lines(
    lines: &mut Vec<String>,
    main: &MainAgentNode,
    escape: &impl Fn(&str) -> String,
) {
    let icon = if main.busy { "🟢" } else { "💤" };
    let mut line = format!("{icon} <b>{}</b>", escape(main.role));
    let bm = format_backend_model(&main.backend, main.model.as_deref());
    if !bm.is_empty() {
        line.push_str(&format!(" <code>{}</code>", escape(&bm)));
    }
    if main.busy {
        if let Some(ms) = main.elapsed_ms {
            line.push_str(&format!(" · {}", format_duration_compact(ms)));
        } else {
            line.push_str(" · <i>çalışıyor</i>");
        }
    } else {
        line.push_str(" · <i>boşta</i>");
    }
    lines.push(line);

    let len = main.handoffs.len();
    for (idx, handoff) in main.handoffs.iter().enumerate() {
        push_handoff_lines(lines, handoff, idx + 1 == len, escape);
    }
}

fn push_standalone_task_lines(
    lines: &mut Vec<String>,
    task: &TaskAgentsNode,
    escape: &impl Fn(&str) -> String,
) {
    let header = match task.project_id.as_deref().filter(|p| !p.is_empty()) {
        Some(pid) => format!(
            "📁 <b>{}</b> <code>{}</code> @ <code>{}</code>",
            escape(pid),
            escape(&task.task_id),
            escape(&task.worker_id)
        ),
        None => format!(
            "⚙️ <code>{}</code> @ <code>{}</code> [<code>{}</code>]",
            escape(&task.task_id),
            escape(&task.worker_id),
            escape(task.owner_kind)
        ),
    };
    lines.push(header);
    push_task_children(lines, task, "  ", escape);
}

/// Formats a [`LiveAgentsTree`] as compact, HTML-escaped Telegram HTML.
pub(crate) fn format_agents_html(tree: &LiveAgentsTree, escape: impl Fn(&str) -> String) -> String {
    if !tree.has_active_agents() {
        return NO_ACTIVE_AGENTS_HTML.to_string();
    }
    let mut lines = vec!["🤖 <b>Aktif Ajanlar</b>".to_string()];
    if let Some(ref main) = tree.main
        && (main.busy || !main.handoffs.is_empty())
    {
        push_main_lines(&mut lines, main, &escape);
    }
    for task in &tree.tasks {
        push_standalone_task_lines(&mut lines, task, &escape);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::admin::agent::AdminAgentConfig;
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;
    use crate::telegram::config::{
        ChatRole, TelegramChatRule, TelegramConfig, TelegramMode, TelegramUserRule,
    };
    use crate::telegram::render::safe_html;

    type RecordedCalls = Arc<Mutex<Vec<(String, Value)>>>;

    async fn read_bot_req(stream: &mut TcpStream) -> Option<(String, Value)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            let end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let len = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() < end + 4 + len {
                continue;
            }
            let target = head.split_whitespace().nth(1)?;
            let method = target.split('?').next()?.rsplit('/').next()?.to_string();
            let body = serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap_or(Value::Null);
            return Some((method, body));
        }
    }

    async fn start_mock_bot() -> (String, RecordedCalls) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls: RecordedCalls = Arc::default();
        let rec = Arc::clone(&calls);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some((method, body)) = read_bot_req(&mut stream).await else {
                    continue;
                };
                let result = if method == "sendMessage" {
                    let chat_id = body.get("chat_id").and_then(Value::as_i64).unwrap_or(1);
                    json!({
                        "message_id": 1,
                        "chat": { "id": chat_id, "type": "private" }
                    })
                } else {
                    json!(true)
                };
                rec.lock().unwrap().push((method, body));
                let payload = json!({ "ok": true, "result": result }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (base, calls)
    }

    fn sample_tree() -> LiveAgentsTree {
        LiveAgentsTree {
            main: Some(MainAgentNode {
                role: "main",
                backend: "claude".into(),
                model: Some("sonnet-4".into()),
                busy: true,
                elapsed_ms: Some(90_000),
                handoffs: vec![HandoffAgentsNode {
                    id: "h-1".into(),
                    title: "Fix <script>mht_secret0000111122223333</script>".into(),
                    state: HandoffState::Running,
                    project_id: Some("proj-a".into()),
                    workflow: "direct".into(),
                    task: Some(TaskAgentsNode {
                        task_id: "t-1".into(),
                        worker_id: "w-1".into(),
                        project_id: Some("proj-a".into()),
                        owner_kind: "admin",
                        tracking: AgentTrackingState::Live,
                        nodes: vec![LiveAgentNode {
                            id: "manager".into(),
                            parent_id: None,
                            role: "manager".into(),
                            backend: "claude".into(),
                            model: Some("opus-4".into()),
                            account: Some("acct-main".into()),
                            current_tool: Some("subagent".into()),
                            step: Some("tool".into()),
                            finished: false,
                            elapsed_ms: 125_000,
                            idle_ms: 15_000,
                            stalled: false,
                            children: vec![LiveAgentNode {
                                id: "sub-1".into(),
                                parent_id: Some("manager".into()),
                                role: "coder".into(),
                                backend: "codex".into(),
                                model: Some("gpt-5".into()),
                                account: Some("acct-cx".into()),
                                current_tool: Some("shell".into()),
                                step: Some("tool".into()),
                                finished: false,
                                elapsed_ms: 1_900_000,
                                idle_ms: 1_850_000,
                                stalled: true,
                                children: Vec::new(),
                            }],
                        }],
                    }),
                }],
            }),
            tasks: vec![
                TaskAgentsNode {
                    task_id: "t-old".into(),
                    worker_id: "w-old".into(),
                    project_id: Some("proj-tg".into()),
                    owner_kind: "admin",
                    tracking: AgentTrackingState::Unavailable,
                    nodes: Vec::new(),
                },
                TaskAgentsNode {
                    task_id: "t-adm".into(),
                    worker_id: "w-2".into(),
                    project_id: None,
                    owner_kind: "admin",
                    tracking: AgentTrackingState::Live,
                    nodes: vec![LiveAgentNode {
                        id: "manager".into(),
                        parent_id: None,
                        role: "manager".into(),
                        backend: "agy".into(),
                        model: None,
                        account: None,
                        current_tool: None,
                        step: Some("done".into()),
                        finished: true,
                        elapsed_ms: 12_000,
                        idle_ms: 5_000,
                        stalled: false,
                        children: Vec::new(),
                    }],
                },
            ],
        }
    }

    #[test]
    fn renders_compact_tree_with_redaction_escaping_stalls_and_empty_turkish() {
        let bot_tok = "123456789:AAFakeTestTokenForUnitTests0123456789";
        let empty = LiveAgentsTree {
            main: Some(MainAgentNode {
                role: "main",
                backend: "claude".into(),
                model: None,
                busy: false,
                elapsed_ms: None,
                handoffs: Vec::new(),
            }),
            tasks: Vec::new(),
        };
        let empty_html = format_agents_html(&empty, |s| safe_html(s, Some(bot_tok)));
        assert!(empty_html.contains("aktif ajan yok"), "{empty_html}");

        let tree = sample_tree();
        let html = format_agents_html(&tree, |s| safe_html(s, Some(bot_tok)));
        assert!(!html.contains("<script>"), "{html}");
        assert!(!html.contains("mht_secret"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(html.contains("<b>main</b>"), "{html}");
        assert!(html.contains("claude/sonnet-4"), "{html}");
        assert!(html.contains("claude/opus-4"), "{html}");
        assert!(html.contains("@<code>acct-main</code>"), "{html}");
        assert!(html.contains("<code>subagent</code>"), "{html}");
        assert!(html.contains("codex/gpt-5"), "{html}");
        assert!(html.contains("@<code>acct-cx</code>"), "{html}");
        assert!(html.contains("<code>shell</code>"), "{html}");
        assert!(html.contains("2m5s (idle 15s)"), "{html}");
        assert!(html.contains("30m50s) ⚠️"), "{html}");
        assert!(html.contains("proj-tg"), "{html}");
        assert!(html.contains("unavailable"), "{html}");
        assert!(html.contains("✅ <b>manager</b>"), "{html}");
    }

    #[test]
    fn large_tree_splits_within_telegram_chunk_limits() {
        let mut nodes = Vec::new();
        for i in 0..64 {
            nodes.push(LiveAgentNode {
                id: format!("sub-{i}"),
                parent_id: None,
                role: format!("coder-{}", "r".repeat(40)),
                backend: "codex".into(),
                model: Some("m".repeat(100)),
                account: Some("a".repeat(80)),
                current_tool: Some("shell".into()),
                step: Some("tool".into()),
                finished: false,
                elapsed_ms: 40_000,
                idle_ms: 10_000,
                stalled: i % 5 == 0,
                children: Vec::new(),
            });
        }
        let tree = LiveAgentsTree {
            main: None,
            tasks: vec![TaskAgentsNode {
                task_id: "t-big".into(),
                worker_id: "w-big".into(),
                project_id: Some("proj-big".into()),
                owner_kind: "admin",
                tracking: AgentTrackingState::Live,
                nodes,
            }],
        };
        let html = format_agents_html(&tree, |s| safe_html(s, None));
        let chunks = split_html_preserving_pre(&html, MAX_CHUNK_CHARS);
        assert!(chunks.len() > 1, "expected multi-chunk output");
        for chunk in &chunks {
            assert!(
                chunk.chars().count() <= MAX_CHUNK_CHARS,
                "chunk too long: {}",
                chunk.chars().count()
            );
        }
    }

    #[tokio::test]
    async fn handle_enforces_tasks_access_rules_and_sends_messages() {
        let (base, calls) = start_mock_bot().await;
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let cfg = TelegramConfig {
            enabled: true,
            mode: TelegramMode::Webhook,
            bot_token: Some("123456789:AAFakeTestTokenForUnitTests0123456789".into()),
            webhook_secret: Some("test-webhook-secret-0123456789".into()),
            webhook_path_id: Some("test-webhook-path-0123456789".into()),
            api_base: base,
            users: vec![TelegramUserRule {
                id: 1111,
                name: "alice".into(),
            }],
            chats: vec![
                TelegramChatRule {
                    id: 1111,
                    thread_id: None,
                    role: ChatRole::Admin,
                    users: vec![],
                    events: vec![],
                    approvals: true,
                },
                TelegramChatRule {
                    id: -10099,
                    thread_id: None,
                    role: ChatRole::Notify,
                    users: vec![],
                    events: vec![],
                    approvals: false,
                },
            ],
            ..TelegramConfig::default()
        };
        let hub =
            TelegramHub::spawn(cfg, state.admin_core(), AdminAgentConfig::default(), None).unwrap();

        let personal = TgPrincipal {
            user_id: 7001,
            user_name: "viewer".into(),
            chat_id: 7001,
            thread_id: None,
            level: AdminLevel::Viewer,
            toolset: harness_core::tools::Toolset::ReadOnly,
            static_admin: false,
        };
        handle(&hub, &personal, Some(10)).await;
        assert!(calls.lock().unwrap().is_empty());

        let notify_chat = TgPrincipal {
            user_id: 1111,
            user_name: "alice".into(),
            chat_id: -10099,
            thread_id: None,
            level: AdminLevel::Admin,
            toolset: harness_core::tools::Toolset::Admin,
            static_admin: true,
        };
        handle(&hub, &notify_chat, Some(11)).await;
        assert!(calls.lock().unwrap().is_empty());

        let denied = state.audit.recent(&AuditQuery {
            action_prefix: Some("tg.denied".into()),
            limit: 10,
            ..Default::default()
        });
        assert_eq!(denied.len(), 2);

        let admin_dm = TgPrincipal {
            user_id: 1111,
            user_name: "alice".into(),
            chat_id: 1111,
            thread_id: None,
            level: AdminLevel::Admin,
            toolset: harness_core::tools::Toolset::Admin,
            static_admin: true,
        };
        handle(&hub, &admin_dm, Some(12)).await;
        {
            let recorded = calls.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].0, "sendMessage");
            assert!(
                recorded[0].1["text"]
                    .as_str()
                    .unwrap()
                    .contains("aktif ajan yok")
            );
        }

        hub.shutdown().await;
    }
}
