//! Path 1 client: a view onto the server-hosted Main Agent over the fleet ctl channel
//! (orchestrator plan §3).
//!
//! `ctl_hello` (token with the `main` scope), then `main/attach`, `main/prompt`, `main/cancel`,
//! `main/approve` and `main/history`; the server pushes `main/event`. Nothing here runs tools or
//! keeps history: the server owns the conversation.

use std::io::Write as _;
use std::path::Path;

use anyhow::{Context, bail};
use repl_core::reducer::strip_controls;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use crate::admin_http::{AdminHttpClient, AdminSecret, consume_auth_file};
use crate::fleet::ctl::{connect_ctl, normalize_fleet_server_addr, tls_options_from_env};
use crate::rpc::RpcClient;
use crate::tls::TlsClientOptions;

pub const MAIN_TOKEN_ENV: &str = "MINI_HARNESS_MAIN_TOKEN";
/// Ephemeral `0o600` file holding the token, consumed (read and unlinked) by `nvim-bridge`.
pub const MAIN_AUTH_FILE_ENV: &str = "MINI_HARNESS_MAIN_AUTH_FILE";
const CTL_TOKEN_ENV: &str = "MINI_HARNESS_CTL_TOKEN";
const DEFAULT_HISTORY_LIMIT: usize = 200;

fn env_token(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The token a `ui --main` launcher hands over: `MINI_HARNESS_MAIN_TOKEN`, else the ctl token.
pub fn main_token_from_env() -> Option<String> {
    env_token(MAIN_TOKEN_ENV).or_else(|| env_token(CTL_TOKEN_ENV))
}

/// Resolves the token from the handoff file (consumed), then the environment.
pub fn resolve_main_secret() -> anyhow::Result<AdminSecret> {
    if let Some(path) = std::env::var_os(MAIN_AUTH_FILE_ENV).filter(|p| !p.is_empty()) {
        return consume_auth_file(Path::new(&path));
    }
    match main_token_from_env() {
        Some(token) => AdminSecret::new(token),
        None => bail!(
            "main token missing; set {MAIN_TOKEN_ENV} or {CTL_TOKEN_ENV} (never pass tokens on the command line)"
        ),
    }
}

/// Where the Main Agent lives. The token stays redacted in `Debug`.
#[derive(Debug, Clone)]
pub struct MainTarget {
    pub server: String,
    pub token: AdminSecret,
    pub tls: Option<TlsClientOptions>,
}

impl MainTarget {
    pub fn new(server: &str, token: AdminSecret, tls: Option<TlsClientOptions>) -> Self {
        Self {
            server: normalize_fleet_server_addr(server),
            token,
            tls: tls.or_else(tls_options_from_env),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainApproval {
    pub req_id: String,
    pub tool: String,
    pub summary: String,
    pub required_level: String,
}

/// A redacted provisioning card. It never carries the install command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionCard {
    pub id: String,
    pub name: String,
    pub profile: String,
    pub tags: Vec<String>,
    pub origin: String,
    pub status: String,
}

impl ProvisionCard {
    pub fn line(&self) -> String {
        format!(
            "provision {}  [{}]  {}  profile={}  tags={}  origin={}",
            self.id,
            self.status,
            self.name,
            self.profile,
            self.tags.join(","),
            self.origin
        )
    }
}

/// One decoded `main/event`. All strings are stripped of control characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MainEvent {
    User(String),
    TurnStart,
    Text(String),
    Thought(String),
    ToolStart {
        call_id: String,
        title: String,
    },
    ToolEnd {
        call_id: String,
        ok: bool,
        output: Option<String>,
    },
    TurnDone {
        ok: bool,
        stop_reason: String,
        error: Option<String>,
    },
    ApprovalRequest(MainApproval),
    ApprovalResolved {
        req_id: String,
        allowed: bool,
        by: String,
    },
    Provision(ProvisionCard),
    Notice(String),
    Error(String),
    Reset,
}

fn text_of(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => strip_controls(s),
        Some(Value::Null) | None => String::new(),
        Some(other) => strip_controls(&other.to_string()),
    }
}

fn line_of(value: &Value, key: &str) -> String {
    text_of(value, key).replace(['\n', '\t'], " ")
}

fn parse_approval(value: &Value) -> Option<MainApproval> {
    let req_id = line_of(value, "req_id");
    (!req_id.is_empty()).then(|| MainApproval {
        req_id,
        tool: line_of(value, "tool"),
        summary: text_of(value, "summary"),
        required_level: line_of(value, "required_level"),
    })
}

fn tool_finished(status: &str) -> Option<bool> {
    match status {
        "completed" | "ok" => Some(true),
        "failed" | "error" | "cancelled" => Some(false),
        _ => None,
    }
}

/// Decodes the params of a `main/event` notification (or one replayed history entry): the
/// `{id, ts_ms, turn, payload}` envelope, or the payload itself. Unknown kinds are ignored.
pub fn parse_main_event(params: &Value) -> Vec<MainEvent> {
    let params = params.get("event").unwrap_or(params);
    let p = params.get("payload").unwrap_or(params);
    let one = |event| vec![event];
    match p.get("kind").and_then(Value::as_str).unwrap_or_default() {
        "user" => one(MainEvent::User(text_of(p, "text"))),
        "turn_start" => one(MainEvent::TurnStart),
        "agent" => one(MainEvent::Text(text_of(p, "text"))),
        "thought" => one(MainEvent::Thought(text_of(p, "text"))),
        "tool_call" | "tool_update" => {
            let call_id = line_of(p, "id");
            if call_id.is_empty() {
                return Vec::new();
            }
            let mut events = Vec::new();
            if p["kind"] == "tool_call" {
                events.push(MainEvent::ToolStart {
                    call_id: call_id.clone(),
                    title: line_of(p, "title"),
                });
            }
            if let Some(ok) = tool_finished(&line_of(p, "status")) {
                let output = text_of(p, "output");
                events.push(MainEvent::ToolEnd {
                    call_id,
                    ok,
                    output: (!output.is_empty()).then_some(output),
                });
            }
            events
        }
        "turn_done" => {
            let error = text_of(p, "error");
            one(MainEvent::TurnDone {
                ok: p
                    .get("ok")
                    .and_then(Value::as_bool)
                    .unwrap_or(error.is_empty()),
                stop_reason: line_of(p, "stop_reason"),
                error: (!error.is_empty()).then_some(error),
            })
        }
        "approval_request" => parse_approval(p)
            .map(MainEvent::ApprovalRequest)
            .into_iter()
            .collect(),
        "approval_resolved" => one(MainEvent::ApprovalResolved {
            req_id: line_of(p, "req_id"),
            allowed: p.get("allowed").and_then(Value::as_bool).unwrap_or(false),
            by: line_of(p, "by"),
        }),
        "provision_card" | "provision" => {
            let card = p.get("card").unwrap_or(p);
            let tags = card
                .get("tags")
                .and_then(Value::as_array)
                .map(|tags| {
                    tags.iter()
                        .filter_map(Value::as_str)
                        .map(strip_controls)
                        .collect()
                })
                .unwrap_or_default();
            one(MainEvent::Provision(ProvisionCard {
                id: line_of(card, "id"),
                name: line_of(card, "name"),
                profile: line_of(card, "profile"),
                tags,
                origin: line_of(card, "origin"),
                status: line_of(card, "status"),
            }))
        }
        "status" | "tool" => {
            let text = text_of(p, "text");
            if text.is_empty() {
                Vec::new()
            } else {
                one(MainEvent::Notice(text))
            }
        }
        "blocked" => one(MainEvent::Notice(format!(
            "blocked: {}",
            line_of(p, "title")
        ))),
        "error" => one(MainEvent::Error(text_of(p, "text"))),
        "reset" => one(MainEvent::Reset),
        _ => Vec::new(),
    }
}

fn entries<'a>(result: &'a Value, keys: &[&str]) -> &'a [Value] {
    if let Some(list) = result.as_array() {
        return list;
    }
    keys.iter()
        .find_map(|k| result.get(*k).and_then(Value::as_array))
        .map_or(&[], Vec::as_slice)
}

/// Events replayed by `main/history` (or inlined in the `main/attach` result).
pub fn history_events(result: &Value) -> Vec<MainEvent> {
    entries(result, &["events", "entries", "history"])
        .iter()
        .flat_map(parse_main_event)
        .collect()
}

/// Approvals already pending when attaching.
pub fn pending_approvals(attach: &Value) -> Vec<MainApproval> {
    let status = attach.get("status").unwrap_or(attach);
    entries(status.get("pending_approvals").unwrap_or(&Value::Null), &[])
        .iter()
        .filter_map(parse_approval)
        .collect()
}

#[derive(Clone)]
pub struct MainClient {
    rpc: RpcClient,
}

impl MainClient {
    /// Connects and attaches. The receiver closes when the connection does; the returned value
    /// is the `main/attach` result.
    pub async fn connect(
        target: &MainTarget,
    ) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<MainEvent>, Value)> {
        let (rpc, mut notifications, _server) = connect_ctl(
            &target.server,
            Some(target.token.as_str().to_string()),
            target.tls.as_ref(),
        )
        .await?;
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(notification) = notifications.recv().await {
                if notification.method != "main/event" {
                    continue;
                }
                for event in parse_main_event(&notification.params) {
                    if tx.send(event).is_err() {
                        return;
                    }
                }
            }
        });
        let client = Self { rpc };
        let attach = client
            .rpc
            .request("main/attach", json!({}))
            .await
            .context("main/attach failed (does the server host a Main Agent?)")?;
        Ok((client, rx, attach))
    }

    pub async fn prompt(&self, text: &str) -> anyhow::Result<()> {
        self.rpc
            .request("main/prompt", json!({ "text": text }))
            .await?;
        Ok(())
    }

    pub async fn cancel(&self) -> anyhow::Result<()> {
        self.rpc.request("main/cancel", json!({})).await?;
        Ok(())
    }

    pub async fn approve(&self, req_id: &str, allow: bool) -> anyhow::Result<()> {
        self.rpc
            .request("main/approve", json!({ "req_id": req_id, "allow": allow }))
            .await?;
        Ok(())
    }

    pub async fn history(&self, limit: usize) -> anyhow::Result<Vec<MainEvent>> {
        let result = self
            .rpc
            .request("main/history", json!({ "limit": limit }))
            .await?;
        Ok(history_events(&result))
    }
}

fn print_approval(approval: &MainApproval) {
    println!(
        "\n┌─ Approval {} [{}] requires {}",
        approval.req_id, approval.tool, approval.required_level
    );
    for line in approval.summary.lines() {
        println!("│  {line}");
    }
    println!("└─ /approve {0}  or  /deny {0}", approval.req_id);
}

fn print_event(event: &MainEvent, mid_line: &mut bool) {
    if let MainEvent::Text(text) = event {
        print!("{text}");
        let _ = std::io::stdout().flush();
        if !text.is_empty() {
            *mid_line = !text.ends_with('\n');
        }
        return;
    }
    if matches!(event, MainEvent::Thought(_) | MainEvent::TurnStart) {
        return;
    }
    if std::mem::take(mid_line) {
        println!();
    }
    match event {
        MainEvent::User(text) => println!("● you: {text}"),
        MainEvent::ToolStart { title, .. } => println!("● [tool] {title}"),
        MainEvent::ToolEnd { ok: false, .. } => println!("✗ [tool] failed"),
        MainEvent::TurnDone { ok, error, .. } => match error {
            Some(error) => println!("✗ {error}"),
            None if !*ok => println!("✗ turn failed"),
            None => println!(),
        },
        MainEvent::ApprovalRequest(approval) => print_approval(approval),
        MainEvent::ApprovalResolved {
            req_id,
            allowed,
            by,
        } => {
            let verdict = if *allowed { "approved" } else { "denied" };
            println!("ℹ approval {req_id} {verdict} by {by}");
        }
        MainEvent::Provision(card) => {
            println!("ℹ {}", card.line());
            println!(
                "  /provision approve {0} · /provision deny {0} · /provision claim {0}",
                card.id
            );
        }
        MainEvent::Notice(text) => println!("ℹ {text}"),
        MainEvent::Error(text) => println!("✗ {text}"),
        MainEvent::Reset => println!("ℹ the Main Agent conversation was reset"),
        MainEvent::Text(_)
        | MainEvent::Thought(_)
        | MainEvent::TurnStart
        | MainEvent::ToolEnd { .. } => {}
    }
}

const MAIN_HELP: &str = "Commands: /approve <id>, /deny <id>, /cancel, /history, \
/provision list|approve|deny|claim <id>, /exit. Anything else is sent to the Main Agent.";

/// `mini_harness main HOST`. The token comes from `token`, else the environment.
pub async fn run_main_repl(
    server: &str,
    token: Option<String>,
    tls: Option<TlsClientOptions>,
) -> anyhow::Result<()> {
    let secret = match token {
        Some(token) => AdminSecret::new(token)?,
        None => resolve_main_secret()?,
    };
    let target = MainTarget::new(server, secret, tls);
    let (client, mut events, attach) = MainClient::connect(&target).await?;
    // Optional: `/provision` talks to the Admin HTTP API with its own credential.
    let admin: Option<AdminHttpClient> = crate::repl::admin_client_from_env().ok();

    println!(
        "Attached to the Main Agent on {}. {MAIN_HELP}",
        target.server
    );
    let mut mid_line = false;
    let mut replay = history_events(&attach);
    if replay.is_empty() {
        replay = match client.history(DEFAULT_HISTORY_LIMIT).await {
            Ok(events) => events,
            Err(err) => {
                let msg = harness_core::fleet::redact::redact_secrets(&format!("{err:#}"));
                tracing::warn!(target: "mh::main", "failed to load main history: {msg}");
                eprintln!("⚠ failed to load history: {msg}");
                Vec::new()
            }
        };
    }
    for event in replay
        .iter()
        .filter(|e| !matches!(e, MainEvent::ApprovalRequest(_)))
    {
        print_event(event, &mut mid_line);
    }
    for approval in pending_approvals(&attach) {
        print_approval(&approval);
    }

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => print_event(&event, &mut mid_line),
                None => bail!("the server closed the connection"),
            },
            signal = tokio::signal::ctrl_c() => {
                signal?;
                if let Err(err) = client.cancel().await {
                    eprintln!("✗ {err:#}");
                }
            }
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let line = line.trim();
                let (command, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                let rest = rest.trim();
                let result = match command {
                    "" => Ok(()),
                    "/exit" | "/quit" => break,
                    "/help" => {
                        println!("{MAIN_HELP}");
                        Ok(())
                    }
                    "/cancel" => client.cancel().await,
                    "/approve" | "/deny" if !rest.is_empty() => {
                        client.approve(rest, command == "/approve").await
                    }
                    "/approve" | "/deny" => Err(anyhow::anyhow!("usage: {command} <id>")),
                    "/history" => client.history(DEFAULT_HISTORY_LIMIT).await.map(|events| {
                        for event in &events {
                            print_event(event, &mut mid_line);
                        }
                    }),
                    "/provision" => crate::repl::run_provision_command(rest, admin.as_ref()).await,
                    other if other.starts_with('/') => {
                        Err(anyhow::anyhow!("unknown command {other}; /help lists them"))
                    }
                    _ => client.prompt(line).await,
                };
                if let Err(err) = result {
                    eprintln!("✗ {err:#}");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_envelopes_and_strips_control_characters() {
        let envelope =
            json!({"id": 4, "turn": 1, "payload": {"kind": "agent", "text": "a\u{1b}[2Jb"}});
        assert_eq!(
            parse_main_event(&envelope),
            [MainEvent::Text("a[2Jb".into())]
        );
        assert_eq!(
            parse_main_event(
                &json!({"kind": "tool_call", "id": "c1", "title": "ls", "status": "completed"})
            ),
            [
                MainEvent::ToolStart {
                    call_id: "c1".into(),
                    title: "ls".into()
                },
                MainEvent::ToolEnd {
                    call_id: "c1".into(),
                    ok: true,
                    output: None
                }
            ]
        );
        assert!(parse_main_event(&json!({"kind": "something_new"})).is_empty());
        assert!(parse_main_event(&json!(null)).is_empty());
    }

    #[test]
    fn attach_result_replays_history_and_pending_approvals() {
        let attach = json!({
            "events": [{"payload": {"kind": "user", "text": "hi"}}],
            "status": {"pending_approvals": [
                {"req_id": "apr_1", "tool": "fleet", "summary": "run", "required_level": "operator"},
                {"tool": "no id"}
            ]}
        });
        assert_eq!(history_events(&attach), [MainEvent::User("hi".into())]);
        let pending = pending_approvals(&attach);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].req_id, "apr_1");
    }
}
