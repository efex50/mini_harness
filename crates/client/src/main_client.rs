//! Path 1 client: a view onto the server-hosted Main Agent over the fleet ctl channel
//! (orchestrator plan §3).
//!
//! `ctl_hello` (token with the `main` scope), then `main/attach`, `main/prompt`, `main/cancel`,
//! `main/approve` and `main/history`; the server pushes `main/event`. Nothing here runs tools or
//! keeps history: the server owns the conversation.

use std::io::Write as _;
use std::path::Path;

use anyhow::{Context, bail};
use harness_wire::main_events::MainEventBody;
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

/// Strips control characters (multi-line text keeps `\n` and `\t`).
fn clean(text: &str) -> String {
    strip_controls(text)
}

/// Strips control characters and flattens `\n`/`\t` (single-line fields).
fn clean_line(text: &str) -> String {
    clean(text).replace(['\n', '\t'], " ")
}

fn parse_approval(value: &Value) -> Option<MainApproval> {
    let line_of = |key: &str| text_of(value, key).replace(['\n', '\t'], " ");
    let req_id = line_of("req_id");
    (!req_id.is_empty()).then(|| MainApproval {
        req_id,
        tool: line_of("tool"),
        summary: text_of(value, "summary"),
        required_level: line_of("required_level"),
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
/// `{id, ts_ms, kind, payload}` frame (optionally wrapped in `event`), or the payload itself.
/// The frame `kind` wins; a bare payload falls back to its own `kind`. Unknown kinds (and known
/// kinds whose payload does not decode) are ignored.
pub fn parse_main_event(params: &Value) -> Vec<MainEvent> {
    let params = params.get("event").unwrap_or(params);
    let p = params.get("payload").unwrap_or(params);
    let kind = [params, p]
        .into_iter()
        .filter_map(|v| v.get("kind").and_then(Value::as_str))
        .find(|k| !k.is_empty())
        .unwrap_or_default();
    let one = |event| vec![event];
    match MainEventBody::from_parts(kind, p.clone()) {
        MainEventBody::User(t) => one(MainEvent::User(clean(&t.text))),
        MainEventBody::TurnStart(_) => one(MainEvent::TurnStart),
        MainEventBody::Agent(t) => one(MainEvent::Text(clean(&t.text))),
        MainEventBody::Thought(t) => one(MainEvent::Thought(clean(&t.text))),
        MainEventBody::ToolCall(c) => {
            let call_id = clean_line(&c.id);
            if call_id.is_empty() {
                return Vec::new();
            }
            let mut events = vec![MainEvent::ToolStart {
                call_id: call_id.clone(),
                title: clean_line(&c.title),
            }];
            if let Some(ok) = tool_finished(&clean_line(&c.status)) {
                events.push(MainEvent::ToolEnd {
                    call_id,
                    ok,
                    output: None,
                });
            }
            events
        }
        MainEventBody::ToolUpdate(u) => {
            let call_id = clean_line(&u.id);
            if call_id.is_empty() {
                return Vec::new();
            }
            let Some(ok) = tool_finished(&clean_line(u.status.as_deref().unwrap_or_default()))
            else {
                return Vec::new();
            };
            let output = clean(u.output.as_deref().unwrap_or_default());
            one(MainEvent::ToolEnd {
                call_id,
                ok,
                output: (!output.is_empty()).then_some(output),
            })
        }
        MainEventBody::TurnDone(d) => {
            let error = clean(d.error.as_deref().unwrap_or_default());
            one(MainEvent::TurnDone {
                ok: d.ok.unwrap_or(error.is_empty()),
                stop_reason: clean_line(d.stop_reason.as_deref().unwrap_or_default()),
                error: (!error.is_empty()).then_some(error),
            })
        }
        MainEventBody::ApprovalRequest(a) => {
            let req_id = clean_line(&a.req_id);
            if req_id.is_empty() {
                return Vec::new();
            }
            one(MainEvent::ApprovalRequest(MainApproval {
                req_id,
                tool: clean_line(&a.tool),
                summary: clean(&a.summary),
                required_level: clean_line(&a.required_level),
            }))
        }
        MainEventBody::ApprovalResolved(a) => one(MainEvent::ApprovalResolved {
            req_id: clean_line(&a.req_id),
            allowed: a.allowed,
            by: clean_line(&a.by),
        }),
        MainEventBody::ProvisionCard(card) => one(MainEvent::Provision(ProvisionCard {
            id: clean_line(&card.id),
            name: clean_line(&card.name),
            profile: clean_line(card.profile().unwrap_or_default()),
            tags: card.tags().iter().map(|t| clean(t)).collect(),
            origin: clean_line(&card.origin),
            status: "pending".to_owned(),
        })),
        MainEventBody::Status(t) => {
            let text = clean(&t.text);
            if text.is_empty() {
                Vec::new()
            } else {
                one(MainEvent::Notice(text))
            }
        }
        MainEventBody::Blocked(b) => one(MainEvent::Notice(format!(
            "blocked: {}",
            clean_line(&b.title)
        ))),
        MainEventBody::Error(t) => one(MainEvent::Error(clean(&t.text))),
        MainEventBody::Reset(_) => one(MainEvent::Reset),
        // `Tool` and every other typed kind (hub-native, fleet) have no client view yet;
        // `Unknown` covers new kinds and payloads that did not decode.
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

    // ---- S10 freeze tests: pin today's decoder behaviour on real `main/event` frames. ----

    /// The wire frame `{id, ts_ms, kind, payload}` exactly as the server sends it.
    fn frame(kind: &str, payload: Value) -> Value {
        json!({"id": 7, "ts_ms": 1000, "kind": kind, "payload": payload})
    }

    /// An AdminAgent-forwarded frame: the payload repeats the frame kind as `"kind"`.
    fn fwd(kind: &str, mut payload: Value) -> Value {
        payload["kind"] = json!(kind);
        frame(kind, payload)
    }

    #[test]
    fn frame_agent_kinds_decode() {
        let one = |kind: &str, payload: Value| parse_main_event(&fwd(kind, payload));
        assert_eq!(
            one("user", json!({"text": "hi"})),
            [MainEvent::User("hi".into())]
        );
        assert_eq!(
            one("turn_start", json!({"backend": "claude"})),
            [MainEvent::TurnStart]
        );
        assert_eq!(
            one("agent", json!({"text": "hello"})),
            [MainEvent::Text("hello".into())]
        );
        assert_eq!(
            one("thought", json!({"text": "hmm"})),
            [MainEvent::Thought("hmm".into())]
        );
        // tool_call: in_progress -> start only; completed -> start + end.
        assert_eq!(
            one(
                "tool_call",
                json!({"id": "c1", "title": "ls", "status": "in_progress"})
            ),
            [MainEvent::ToolStart {
                call_id: "c1".into(),
                title: "ls".into()
            }]
        );
        assert_eq!(
            one(
                "tool_call",
                json!({"id": "c1", "title": "ls", "status": "completed"})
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
        // tool_update never emits a start.
        assert_eq!(
            one(
                "tool_update",
                json!({"id": "c1", "status": "completed", "output": "done"})
            ),
            [MainEvent::ToolEnd {
                call_id: "c1".into(),
                ok: true,
                output: Some("done".into())
            }]
        );
        assert_eq!(
            one(
                "tool_update",
                json!({"id": "c1", "status": "completed", "output": null})
            ),
            [MainEvent::ToolEnd {
                call_id: "c1".into(),
                ok: true,
                output: None
            }]
        );
        assert_eq!(
            one("tool_update", json!({"id": "c1", "status": "failed"})),
            [MainEvent::ToolEnd {
                call_id: "c1".into(),
                ok: false,
                output: None
            }]
        );
        assert!(one("tool_update", json!({"id": "c1", "status": "in_progress"})).is_empty());
        assert_eq!(
            one(
                "turn_done",
                json!({"ok": true, "stop_reason": "end_turn", "error": null})
            ),
            [MainEvent::TurnDone {
                ok: true,
                stop_reason: "end_turn".into(),
                error: None
            }]
        );
        assert_eq!(
            one("turn_done", json!({"ok": false, "error": "boom"})),
            [MainEvent::TurnDone {
                ok: false,
                stop_reason: String::new(),
                error: Some("boom".into())
            }]
        );
        // The raw approval `args` are not carried into `MainApproval`.
        assert_eq!(
            one(
                "approval_request",
                json!({"req_id": "apr_1", "tool": "fleet", "summary": "run x",
                       "args": {"cmd": "rm -rf /tmp/x"}, "required_level": "operator"})
            ),
            [MainEvent::ApprovalRequest(MainApproval {
                req_id: "apr_1".into(),
                tool: "fleet".into(),
                summary: "run x".into(),
                required_level: "operator".into()
            })]
        );
        assert_eq!(
            one(
                "approval_resolved",
                json!({"req_id": "apr_1", "allowed": true, "by": "alice", "source": "web"})
            ),
            [MainEvent::ApprovalResolved {
                req_id: "apr_1".into(),
                allowed: true,
                by: "alice".into()
            }]
        );
        assert_eq!(
            one("status", json!({"text": "compacting"})),
            [MainEvent::Notice("compacting".into())]
        );
        // `tool` carries name/summary/is_error, no `text` -> nothing today.
        assert!(
            one(
                "tool",
                json!({"name": "ls", "summary": "s", "is_error": false})
            )
            .is_empty()
        );
        // `blocked.reason` is dropped; only the title is shown.
        assert_eq!(
            one("blocked", json!({"title": "rm", "reason": "policy"})),
            [MainEvent::Notice("blocked: rm".into())]
        );
        assert_eq!(
            one("error", json!({"text": "bad"})),
            [MainEvent::Error("bad".into())]
        );
        assert_eq!(one("reset", json!({})), [MainEvent::Reset]);
        assert!(one("config_updated", json!({"status": {"model": "m"}})).is_empty());
    }

    #[test]
    fn frame_hub_native_and_fleet_kinds_are_ignored_today() {
        // Hub-native payloads carry no `kind`; fleet-forwarded ones carry `type`. They decode
        // (typed) but have no client view yet. `provision_card` has its own test.
        let cases = [
            ("mode_changed", json!({"approval_mode": "auto"})),
            (
                "compacted",
                json!({"turns": 3, "chars": 100, "reason": "stale", "idle_secs": 9}),
            ),
            (
                "queue_updated",
                json!({"queued": 1, "items": [{"text": "x"}]}),
            ),
            (
                "ask_human",
                json!({"ask": {"ask_id": "a1", "question": "q?", "options": ["y", "n"],
                               "expires_at": 1}}),
            ),
            (
                "ask_human",
                json!({"handoff_id": "h1", "ask": {"ask_id": "a1", "question": "q?",
                                                   "options": [], "expires_at": 1}}),
            ),
            ("ask_resolved", json!({"ask_id": "a1"})),
            ("handoff_note", json!({"id": "h1", "text": "t"})),
            (
                "handoff_progress",
                json!({"id": "h1", "phase": "plan", "summary": "s"}),
            ),
            (
                "handoff_progress",
                json!({"id": "h1", "event": "tool_call", "title": "t"}),
            ),
            (
                "handoff_done",
                json!({"id": "h1", "state": "done", "outcome": {"ok": true}}),
            ),
            ("handoff_error", json!({"id": "h1", "error": "e"})),
            (
                "provision_resolved",
                json!({"type": "provision_resolved", "id": "pr_1", "approved": true,
                       "by": "alice", "source": "web"}),
            ),
            (
                "worker_approval",
                json!({"type": "worker_approval_requested", "approval_id": "ap-1",
                       "worker_id": "w1", "task_id": null, "owner": "alice", "title": "t",
                       "created_ms": 1}),
            ),
            (
                "worker_approval_resolved",
                json!({"type": "worker_approval_resolved", "approval_id": "ap-1",
                       "worker_id": "w1", "allowed": true, "by": "alice", "source": "web"}),
            ),
        ];
        for (kind, payload) in cases {
            assert!(
                parse_main_event(&frame(kind, payload)).is_empty(),
                "{kind} must decode to nothing today"
            );
        }
    }

    #[test]
    fn fleet_forwarded_provision_card_decodes_from_request() {
        // S10 §7: dispatched on the frame kind; profile/tags live in `request`.
        let card = json!({"type": "provision_requested", "id": "pr_1", "name": "w\u{1b}1\n",
            "request": {"kind": "worker", "profile": "restri\u{1b}cted", "tags": ["a", "b\n", 3]},
            "origin": "main", "note": "n", "params_hash": "h", "expires_at": 1});
        assert_eq!(
            parse_main_event(&frame("provision_card", card)),
            [MainEvent::Provision(ProvisionCard {
                id: "pr_1".into(),
                name: "w1 ".into(),
                profile: "restricted".into(),
                tags: vec!["a".into(), "b\n".into()],
                origin: "main".into(),
                status: "pending".into(),
            })]
        );
        // No request: empty profile/tags, still pending.
        assert_eq!(
            parse_main_event(&frame("provision_card", json!({"id": "pr_2"}))),
            [MainEvent::Provision(ProvisionCard {
                id: "pr_2".into(),
                name: String::new(),
                profile: String::new(),
                tags: Vec::new(),
                origin: String::new(),
                status: "pending".into(),
            })]
        );
        // The old `provision` kind / nested `card` alias is gone.
        assert!(parse_main_event(&json!({"kind": "provision", "card": {"id": "x"}})).is_empty());
    }

    #[test]
    fn frame_kind_takes_precedence_over_payload_kind() {
        // Frame kind wins over a conflicting payload kind.
        assert_eq!(
            parse_main_event(&json!({"kind": "agent", "payload": {"kind": "error", "text": "x"}})),
            [MainEvent::Text("x".into())]
        );
        // Unknown frame kind is ignored even if the payload kind is known.
        assert!(
            parse_main_event(
                &json!({"kind": "brand_new", "payload": {"kind": "agent", "text": "x"}})
            )
            .is_empty()
        );
        // No frame kind (or an empty one): fall back to the payload kind.
        assert_eq!(
            parse_main_event(&json!({"payload": {"kind": "error", "text": "e"}})),
            [MainEvent::Error("e".into())]
        );
        assert_eq!(
            parse_main_event(&json!({"kind": "", "payload": {"kind": "reset"}})),
            [MainEvent::Reset]
        );
    }

    #[test]
    fn unknown_kinds_and_undecodable_payloads_are_ignored() {
        assert!(parse_main_event(&frame("brand_new_kind", json!({"x": 1}))).is_empty());
        assert!(parse_main_event(&frame("brand_new_kind", json!(null))).is_empty());
        assert!(parse_main_event(&frame("", json!({}))).is_empty());
        // Known kind, payload not an object -> `Unknown` -> ignored, no panic.
        assert!(parse_main_event(&frame("agent", json!([1, 2]))).is_empty());
        assert!(parse_main_event(&frame("provision_card", json!("nope"))).is_empty());
        assert!(parse_main_event(&json!({})).is_empty());
    }

    #[test]
    fn history_entries_decode_to_nothing() {
        let result = json!({"entries": [
            {"kind": "turn", "role": "user", "text": "hi", "model": null, "ts_secs": 1},
            {"kind": "tool", "name": "x", "summary": "s", "is_error": false, "ts_secs": 1},
            {"kind": "meta", "session_id": "s", "backend": "b", "agent_name": "a", "cwd": "/",
             "model": null, "created_at_secs": 1}
        ]});
        assert!(history_events(&result).is_empty());
    }

    #[test]
    fn unknown_fields_and_kinds_are_tolerated() {
        assert_eq!(
            parse_main_event(&fwd(
                "agent",
                json!({"text": "x", "extra": [1, 2], "n": null})
            )),
            [MainEvent::Text("x".into())]
        );
        assert!(parse_main_event(&fwd("brand_new_kind", json!({"text": "x"}))).is_empty());
        // The frame kind alone is enough now (payload `kind` is only a fallback).
        assert_eq!(
            parse_main_event(&frame("agent", json!({"text": "x"}))),
            [MainEvent::Text("x".into())]
        );
        // `text_of` stringifies non-string values; a missing text becomes "".
        assert_eq!(
            parse_main_event(&fwd("agent", json!({"text": 5}))),
            [MainEvent::Text("5".into())]
        );
        assert_eq!(
            parse_main_event(&fwd("agent", json!({"text": true}))),
            [MainEvent::Text("true".into())]
        );
        assert_eq!(
            parse_main_event(&fwd("agent", json!({"text": {"a": 1}}))),
            [MainEvent::Text("{\"a\":1}".into())]
        );
        assert_eq!(
            parse_main_event(&fwd("agent", json!({}))),
            [MainEvent::Text(String::new())]
        );
        // Wrong-typed bools fall back: `ok` -> "no error", `allowed` -> false.
        assert_eq!(
            parse_main_event(&fwd("turn_done", json!({"ok": "yes"}))),
            [MainEvent::TurnDone {
                ok: true,
                stop_reason: String::new(),
                error: None
            }]
        );
        assert_eq!(
            parse_main_event(&fwd("turn_done", json!({"error": "e"}))),
            [MainEvent::TurnDone {
                ok: false,
                stop_reason: String::new(),
                error: Some("e".into())
            }]
        );
        assert_eq!(
            parse_main_event(&fwd(
                "approval_resolved",
                json!({"req_id": "a", "allowed": "yes"})
            )),
            [MainEvent::ApprovalResolved {
                req_id: "a".into(),
                allowed: false,
                by: String::new()
            }]
        );
        // Missing ids drop the event.
        assert!(parse_main_event(&fwd("tool_call", json!({"title": "ls"}))).is_empty());
        assert!(parse_main_event(&fwd("approval_request", json!({"tool": "t"}))).is_empty());
    }

    #[test]
    fn control_characters_stripped_in_all_text_fields() {
        // Single-line fields: controls dropped, `\n`/`\t` flattened to spaces.
        assert_eq!(
            parse_main_event(&fwd(
                "tool_call",
                json!({"id": "c\n1", "title": "a\u{1b}[2Jb\nc\td\u{7f}", "status": "x"})
            )),
            [MainEvent::ToolStart {
                call_id: "c 1".into(),
                title: "a[2Jb c d".into()
            }]
        );
        // Multi-line fields (approval summary, tool output, agent text) keep `\n` and `\t`.
        assert_eq!(
            parse_main_event(&fwd(
                "approval_request",
                json!({"req_id": "r\u{0}1", "tool": "fl\u{1b}eet",
                       "summary": "x\u{7}y\nz\u{85}w\t", "required_level": "op\u{8}"})
            )),
            [MainEvent::ApprovalRequest(MainApproval {
                req_id: "r1".into(),
                tool: "fleet".into(),
                summary: "xy\nzw\t".into(),
                required_level: "op".into()
            })]
        );
        assert_eq!(
            parse_main_event(&fwd(
                "tool_update",
                json!({"id": "c1", "status": "ok", "output": "o\u{1b}k\nline"})
            )),
            [MainEvent::ToolEnd {
                call_id: "c1".into(),
                ok: true,
                output: Some("ok\nline".into())
            }]
        );
        assert_eq!(
            parse_main_event(&fwd("error", json!({"text": "e\u{1b}[0m\r\nx"}))),
            [MainEvent::Error("e[0m\nx".into())]
        );
        assert_eq!(
            parse_main_event(&fwd("blocked", json!({"title": "t\u{1b}\nu"}))),
            [MainEvent::Notice("blocked: t u".into())]
        );
    }
}
