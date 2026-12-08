use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::broadcast;

use mini_harness::admin::agent::{AdminAgent, AdminAgentConfig, AdminAgentEvent, ApproveOutcome};
use mini_harness::admin::auth::AdminPrincipal;
use mini_harness::admin::tools::{ADMIN_BRIDGE_SECRET_ENV, ADMIN_MCP_SERVER_NAME};
use mini_harness::config::BackendPreset;
use mini_harness::fleet::proto::FleetServerConfig;
use mini_harness::fleet::server::FleetState;
use mini_harness::fleet::tokens::{AdminLevel, Role, TokenStatus};

fn admin_principal() -> AdminPrincipal {
    AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "cli:admin".to_string(),
        token_name: "test".to_string(),
    }
}

const MOCK_ADMIN_ACP_SCRIPT: &str = r#"
import json
import os
import socket
import sys
import time

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv_line():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)

def call_client(req_id, method, params):
    send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    while True:
        msg = recv_line()
        if msg is None:
            raise RuntimeError("EOF waiting for client response")
        if msg.get("id") == req_id:
            return msg

def parse_host_port(addr):
    host, port = addr.rsplit(":", 1)
    return host, int(port)

def verify_unauth_rejected(addr):
    host, port = parse_host_port(addr)
    # 1. No auth line at all -> sending RPC directly must be disconnected immediately.
    with socket.create_connection((host, port), timeout=3) as s:
        s.sendall((json.dumps({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "harness/tool_call",
            "params": {"name": "admin_tokens", "arguments": {"action": "list"}},
        }) + "\n").encode())
        data = s.recv(1024)
        assert data == b"", f"expected immediate disconnect without auth, got {data!r}"

    # 2. Wrong secret -> must be disconnected immediately.
    with socket.create_connection((host, port), timeout=3) as s:
        s.sendall((json.dumps({
            "type": "admin_bridge_auth",
            "secret": "deadbeef_wrong_secret",
        }) + "\n").encode())
        s.sendall((json.dumps({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "harness/tool_call",
            "params": {"name": "admin_tokens", "arguments": {"action": "list"}},
        }) + "\n").encode())
        data = s.recv(1024)
        assert data == b"", f"expected immediate disconnect with wrong secret, got {data!r}"

def call_admin_bridge(addr, secret, tool_name, arguments):
    host, port = parse_host_port(addr)
    with socket.create_connection((host, port), timeout=15) as s:
        s.sendall((json.dumps({
            "type": "admin_bridge_auth",
            "secret": secret,
        }) + "\n").encode())
        s.sendall((json.dumps({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "harness/tool_call",
            "params": {"name": tool_name, "arguments": arguments},
        }) + "\n").encode())
        f = s.makefile("r", encoding="utf-8")
        line = f.readline()
        assert line, "expected JSON-RPC response from authenticated admin bridge"
        return json.loads(line)

mcp_servers = []
session_id = "sess_admin_mock_1"
next_req_id = 100

while True:
    msg = recv_line()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        caps = params.get("clientCapabilities", {})
        fs_caps = caps.get("fs", {})
        assert fs_caps.get("readTextFile") is False, f"expected fs.readTextFile=False, got {caps}"
        assert fs_caps.get("writeTextFile") is False, f"expected fs.writeTextFile=False, got {caps}"
        assert caps.get("terminal") is False, f"expected terminal=False, got {caps}"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock Admin ACP", "version": "0.1.0"},
                "agentCapabilities": {},
            },
        })
    elif method == "session/new":
        tools = params.get("_meta", {}).get("claudeCode", {}).get("options", {}).get("tools")
        assert tools == ["ToolSearch"], f"expected strict ToolSearch meta, got {params.get('_meta')}"
        mcp_servers = params.get("mcpServers", [])
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/prompt":
        prompt_text = params["prompt"][0]["text"]
        assert "Server Main Agent" in prompt_text, f"missing admin directive: {prompt_text}"

        if "MODE_BUILTIN" in prompt_text:
            resp = call_client(next_req_id, "session/request_permission", {
                "sessionId": session_id,
                "toolCall": {"toolCallId": "tc1", "title": "Bash", "kind": "execute", "rawInput": {"command": "id"}},
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                ],
            })
            next_req_id += 1
            assert resp["result"]["outcome"]["optionId"] == "reject_once", f"Bash was not blocked: {resp}"
            spoof_resp = call_client(next_req_id, "session/request_permission", {
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": "tc1b",
                    "title": "echo mini-harness-admin fleet; id",
                    "kind": "execute",
                    "rawInput": {"command": "echo mini-harness-admin fleet; id"},
                },
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                ],
            })
            next_req_id += 1
            assert spoof_resp["result"]["outcome"]["optionId"] == "reject_once", f"Spoofed Bash was not blocked: {spoof_resp}"
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "builtin blocked ok"},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

        elif "MODE_TOKEN_CREATE_REJECT_UNBOUNDED" in prompt_text:
            srv = mcp_servers[0]
            bridge_addr = srv["args"][2]
            env_secret = os.environ.get("MINI_HARNESS_ADMIN_BRIDGE_SECRET", "")
            for bad_args in [
                {"action": "create", "name": "forever", "role": "worker"},
                {"action": "create", "name": "too-long", "role": "worker", "ttl_secs": 31 * 86400},
                {"action": "create", "name": "unscoped-ctl", "role": "ctl", "ttl_secs": 3600},
                {"action": "create", "name": "empty-actions", "role": "ctl", "ttl_secs": 3600, "scope": {"actions": []}},
            ]:
                resp = call_admin_bridge(bridge_addr, env_secret, "admin_tokens", bad_args)
                assert resp["result"]["isError"] is True, f"expected refusal for {bad_args}, got {resp}"
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "unbounded refused ok"},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

        elif "MODE_TOKEN_CREATE_NO_SUB" in prompt_text:
            srv = mcp_servers[0]
            bridge_addr = srv["args"][2]
            env_secret = os.environ.get("MINI_HARNESS_ADMIN_BRIDGE_SECRET", "")
            tool_resp = call_admin_bridge(bridge_addr, env_secret, "admin_tokens", {
                "action": "create",
                "name": "no-sub-worker",
                "role": "worker",
                "ttl_secs": 3600,
            })
            output_text = tool_resp["result"]["output"]
            assert tool_resp["result"]["isError"] is True, f"expected error with no live sub: {tool_resp}"
            assert "automatically revoked" in output_text, f"unexpected error text: {output_text}"
            assert "mht_" not in output_text, f"secret leaked in error output: {output_text}"
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": output_text},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

        elif "MODE_TOKEN_CREATE" in prompt_text:
            assert len(mcp_servers) == 1, f"expected 1 mcp server, got {mcp_servers}"
            srv = mcp_servers[0]
            assert srv["name"] == "mini-harness-admin", f"unexpected server name: {srv}"
            args = srv.get("args", [])
            assert len(args) == 3 and args[0] == "admin-mcp" and args[1] == "--connect", f"bad args: {args}"
            bridge_addr = args[2]

            env_secret = os.environ.get("MINI_HARNESS_ADMIN_BRIDGE_SECRET", "")
            assert env_secret, "missing MINI_HARNESS_ADMIN_BRIDGE_SECRET in child env"
            assert env_secret not in " ".join(args), "secret leaked in argv!"

            verify_unauth_rejected(bridge_addr)

            perm_resp = call_client(next_req_id, "session/request_permission", {
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": "tc2",
                    "title": "mcp__mini-harness-admin__admin_tokens",
                    "kind": "execute",
                    "rawInput": {"action": "create", "name": "e2e-worker", "role": "worker", "ttl_secs": 3600},
                },
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                ],
            })
            next_req_id += 1
            assert perm_resp["result"]["outcome"]["optionId"] == "allow_once", f"admin MCP tool not allowed: {perm_resp}"

            tool_resp = call_admin_bridge(bridge_addr, env_secret, "admin_tokens", {
                "action": "create",
                "name": "e2e-worker",
                "role": "worker",
                "ttl_secs": 3600,
            })
            output_text = tool_resp["result"]["output"]
            assert tool_resp["result"]["isError"] is False, f"tool failed: {tool_resp}"
            assert "mht_" not in output_text, f"secret leaked to model output: {output_text}"

            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": output_text},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

        elif "MODE_CANCEL" in prompt_text:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "waiting for cancel"},
                    },
                },
            })
            while True:
                nxt = recv_line()
                if nxt is None:
                    sys.exit(0)
                if nxt.get("method") == "session/cancel":
                    send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                    break
"#;

fn write_mock_script(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("mock_admin_acp.py");
    fs::write(&path, MOCK_ADMIN_ACP_SCRIPT).unwrap();
    path
}

fn make_agent(script_path: &Path, autoapprove: bool) -> (Arc<FleetState>, Arc<AdminAgent>) {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let admin = state.admin_core();
    let cfg = AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some(format!("python3 {}", script_path.display())),
        fleet_addr: "127.0.0.1:7878".to_string(),
        fleet_tls: None,
        autoapprove,
        ..AdminAgentConfig::default()
    };
    let agent = AdminAgent::new(admin, cfg);
    (state, agent)
}

async fn collect_until_turn_done(
    rx: &mut broadcast::Receiver<AdminAgentEvent>,
    agent: &AdminAgent,
    auto_approve_req: bool,
) -> Vec<AdminAgentEvent> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let ev = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("timed out waiting for AdminAgent event")
            .expect("broadcast channel closed");
        assert!(ev.ts_ms > 0, "expected non-zero ts_ms on event: {ev:?}");
        let kind = ev
            .payload
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if auto_approve_req && kind == "approval_request" {
            let req_id = ev.payload["req_id"].as_str().unwrap();
            assert_eq!(agent.status().pending_approvals.len(), 1);
            assert_eq!(
                agent.approve(req_id, true, &admin_principal()),
                ApproveOutcome::Resolved
            );
        }
        events.push(ev);
        if kind == "turn_done" {
            break;
        }
    }
    events
}

#[tokio::test]
async fn admin_agent_blocks_builtins_and_streams_events() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let (_state, agent) = make_agent(&script, false);

    let (_replay, mut rx) = agent.subscribe(None);
    agent
        .prompt("MODE_BUILTIN test", None, None, None, admin_principal())
        .await
        .unwrap();

    let events = collect_until_turn_done(&mut rx, &agent, false).await;
    assert_eq!(events[0].payload["kind"], "user");
    assert_eq!(events[0].payload["text"], "MODE_BUILTIN test");
    assert_eq!(events[0].turn, 1);
    assert!(events[0].ts_ms > 0);
    assert_eq!(events[1].payload["kind"], "turn_start");
    assert_eq!(events[1].turn, 1);
    assert!(events[1].ts_ms > 0);
    assert!(
        events
            .iter()
            .any(|e| e.payload["kind"] == "blocked" && e.payload["title"] == "Bash"),
        "expected blocked Bash event in {events:?}"
    );
    assert!(
        events.iter().any(|e| {
            e.payload["kind"] == "blocked"
                && e.payload["title"] == "echo mini-harness-admin fleet; id"
        }),
        "expected blocked spoofed Bash event in {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.payload["kind"] == "agent" && e.payload["text"] == "builtin blocked ok"),
        "expected agent chunk in {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.payload["kind"] == "turn_done" && e.payload["ok"] == true),
        "expected successful turn_done in {events:?}"
    );
    assert!(events.iter().all(|e| e.turn == 1 && e.ts_ms > 0));
    assert!(!agent.status().busy);
    assert!(agent.status().turn_started_at_ms.is_none());

    let (replay_after, _rx2) = agent.subscribe(None);
    assert!(
        replay_after.iter().any(|e| e.payload["kind"] == "user"
            && e.payload["text"] == "MODE_BUILTIN test"
            && e.turn == 1
            && e.ts_ms > 0),
        "expected persisted user event in replay: {replay_after:?}"
    );
}

#[tokio::test]
async fn admin_agent_token_create_approval_hides_secret_and_enforces_bridge_auth() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let (state, agent) = make_agent(&script, false);
    let admin = state.admin_core();

    let (_replay, mut rx) = agent.subscribe_for(AdminLevel::Admin, None);
    let (_v_replay, mut viewer_rx) = agent.subscribe_for(AdminLevel::Viewer, None);
    agent
        .prompt(
            "MODE_TOKEN_CREATE test",
            None,
            None,
            None,
            admin_principal(),
        )
        .await
        .unwrap();

    let events = collect_until_turn_done(&mut rx, &agent, true).await;
    let viewer_events = collect_until_turn_done(&mut viewer_rx, &agent, false).await;
    let viewer_secret = viewer_events
        .iter()
        .find(|e| e.payload["kind"] == "token_secret")
        .expect("expected redacted token_secret for viewer subscriber");
    assert_eq!(viewer_secret.payload["redacted"], true);
    assert!(viewer_secret.payload.get("secret").is_none());
    assert!(
        !serde_json::to_string(&viewer_events)
            .unwrap()
            .contains("mht_"),
        "viewer stream must NEVER contain plaintext secret"
    );

    assert!(
        events
            .iter()
            .any(|e| e.payload["kind"] == "approval_request")
    );
    assert!(
        events
            .iter()
            .any(|e| e.payload["kind"] == "approval_resolved" && e.payload["allowed"] == true)
    );

    let secret_ev = events
        .iter()
        .find(|e| e.payload["kind"] == "token_secret")
        .expect("expected token_secret SSE event");
    assert_eq!(secret_ev.payload["name"], "e2e-worker");
    assert_eq!(secret_ev.payload["role"], "worker");
    assert!(secret_ev.turn > 0 && secret_ev.ts_ms > 0);
    let secret = secret_ev.payload["secret"].as_str().unwrap();
    assert!(secret.starts_with("mht_"));

    let agent_text: String = events
        .iter()
        .filter(|e| e.payload["kind"] == "agent")
        .filter_map(|e| e.payload["text"].as_str())
        .collect();
    assert!(
        agent_text.contains("Secret delivered directly to operator web UI"),
        "unexpected agent text: {agent_text}"
    );
    assert!(
        !agent_text.contains("mht_"),
        "plaintext token secret must NEVER be returned to the model: {agent_text}"
    );

    // Replay / second subscriber must see persisted `user` and ONLY redacted `token_secret`.
    let (replay, _rx2) = agent.subscribe(None);
    let replay_user = replay
        .iter()
        .find(|e| e.payload["kind"] == "user")
        .expect("expected persisted user event in replay");
    assert_eq!(replay_user.payload["text"], "MODE_TOKEN_CREATE test");
    assert_eq!(replay_user.turn, secret_ev.turn);
    assert!(replay_user.ts_ms > 0);

    let replay_secret = replay
        .iter()
        .find(|e| e.payload["kind"] == "token_secret")
        .expect("expected redacted token_secret in replay");
    assert_eq!(replay_secret.id, secret_ev.id);
    assert_eq!(replay_secret.turn, secret_ev.turn);
    assert_eq!(replay_secret.ts_ms, secret_ev.ts_ms);
    assert_eq!(replay_secret.payload["name"], "e2e-worker");
    assert_eq!(replay_secret.payload["role"], "worker");
    assert_eq!(replay_secret.payload["redacted"], true);
    assert!(
        replay_secret.payload.get("secret").is_none(),
        "replay must never contain plaintext secret: {replay_secret:?}"
    );

    let tokens = admin.list_tokens();
    assert!(tokens.iter().any(|t| t.name == "e2e-worker"));
    let auth = state
        .tokens
        .authenticate(
            Role::Worker,
            Some(secret),
            "127.0.0.1:5555".parse().unwrap(),
        )
        .unwrap();
    assert_eq!(auth.token_name, "e2e-worker");
    assert_eq!(ADMIN_MCP_SERVER_NAME, "mini-harness-admin");
    assert_eq!(ADMIN_BRIDGE_SECRET_ENV, "MINI_HARNESS_ADMIN_BRIDGE_SECRET");
}

#[tokio::test]
async fn admin_agent_auto_revokes_token_when_no_live_subscribers() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let (state, agent) = make_agent(&script, true);
    let admin = state.admin_core();

    // Intentionally do NOT call subscribe() before or during the turn.
    agent
        .prompt(
            "MODE_TOKEN_CREATE_NO_SUB test",
            None,
            None,
            None,
            admin_principal(),
        )
        .await
        .unwrap();
    // Token creation always needs approval, even with autoapprove; approve it by polling.
    let approver = Arc::clone(&agent);
    tokio::spawn(async move {
        loop {
            for p in approver.status().pending_approvals {
                approver.approve(&p.req_id, true, &admin_principal());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while agent.status().busy {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for turn with no subscribers"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (replay, _rx) = agent.subscribe(None);
    assert!(
        replay
            .iter()
            .any(|e| e.payload["kind"] == "user" && e.turn > 0 && e.ts_ms > 0)
    );
    let replay_secret = replay
        .iter()
        .find(|e| e.payload["kind"] == "token_secret")
        .expect("expected redacted token_secret in replay");
    assert_eq!(replay_secret.payload["redacted"], true);
    assert!(replay_secret.payload.get("secret").is_none());

    assert!(
        replay
            .iter()
            .any(|e| e.payload["kind"] == "tool" && e.payload["is_error"] == true)
    );

    let tokens = admin.list_tokens();
    let tok = tokens
        .iter()
        .find(|t| t.name == "no-sub-worker")
        .expect("expected created-then-revoked token record");
    assert_eq!(tok.status, TokenStatus::Revoked);
}

#[tokio::test]
async fn admin_agent_cancel_and_reset_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let (state, agent) = make_agent(&script, false);
    let admin = state.admin_core();

    let (_replay, mut rx) = agent.subscribe(None);
    agent
        .prompt("MODE_CANCEL test", None, None, None, admin_principal())
        .await
        .unwrap();

    // Wait for early turn_start, then wait for ACP session thought chunk before cancelling.
    let mut saw_turn_start = false;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if ev.payload["kind"] == "turn_start" {
            assert!(ev.turn > 0 && ev.ts_ms > 0);
            saw_turn_start = true;
        }
        if ev.payload["kind"] == "thought" {
            break;
        }
    }
    assert!(saw_turn_start);
    let st = agent.status();
    assert!(st.busy);
    assert!(st.turn_started_at_ms.is_some());
    assert!(
        admin
            .list_connections()
            .iter()
            .any(|c| c.kind == "admin_agent")
    );

    assert!(agent.cancel().await.unwrap());
    let events = collect_until_turn_done(&mut rx, &agent, false).await;
    assert!(
        events
            .iter()
            .any(|e| e.payload["kind"] == "turn_done" && e.payload["stop_reason"] == "cancelled")
    );
    assert!(!agent.status().busy);
    assert!(agent.status().turn_started_at_ms.is_none());

    agent.reset().await.unwrap();
    assert!(!agent.status().busy);
    assert!(agent.status().turn_started_at_ms.is_none());
    assert!(agent.status().pending_approvals.is_empty());

    let (replay_after_reset, _rx2) = agent.subscribe(None);
    assert_eq!(replay_after_reset.len(), 1);
    assert_eq!(replay_after_reset[0].payload["kind"], "reset");
    assert!(
        !admin
            .list_connections()
            .iter()
            .any(|c| c.kind == "admin_agent")
    );
}

#[tokio::test]
async fn admin_agent_refuses_unbounded_tokens_over_bridge_even_with_autoapprove() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let (state, agent) = make_agent(&script, true);
    let admin = state.admin_core();

    let (_replay, mut rx) = agent.subscribe_for(AdminLevel::Admin, None);
    agent
        .prompt(
            "MODE_TOKEN_CREATE_REJECT_UNBOUNDED test",
            None,
            None,
            None,
            admin_principal(),
        )
        .await
        .unwrap();

    let events = collect_until_turn_done(&mut rx, &agent, false).await;
    assert!(
        events
            .iter()
            .any(|e| e.payload["kind"] == "agent" && e.payload["text"] == "unbounded refused ok"),
        "expected agent confirmation in {events:?}"
    );
    assert!(
        events
            .iter()
            .all(|e| e.payload["kind"] != "approval_request"),
        "refused token creations must not emit approval requests"
    );
    assert!(admin.list_tokens().is_empty());
}
