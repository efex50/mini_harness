use std::fs;
use std::path::Path;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::mpsc;

use mini_harness::acp::AcpSession;
use mini_harness::acp::callbacks::HarnessEvent;
use mini_harness::config::{BackendPreset, HarnessConfig, PermissionMode};
use mini_harness::remote::{ServerConfig, run_server};
use mini_harness::tools::WorkspaceGuard;

const MOCK_ACP_SCRIPT: &str = r#"
import json
import os
import subprocess
import sys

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

def run_mcp_roundtrip(mcp_cfg):
    cmd = [mcp_cfg["command"]] + mcp_cfg.get("args", [])
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    def mcp_req(mid, method, params):
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": mid, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        return json.loads(proc.stdout.readline())

    try:
        init = mcp_req(1, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "mock", "version": "1"}})
        assert "result" in init, f"mcp init failed: {init}"
        tools = mcp_req(2, "tools/list", {})
        names = sorted([t["name"] for t in tools["result"]["tools"]])
        assert names == ["edit", "fleet", "ls", "read", "search", "shell", "subagent"], f"unexpected tools: {names}"

        ls_res = mcp_req(3, "tools/call", {"name": "ls", "arguments": {"path": "."}})
        read_res = mcp_req(4, "tools/call", {"name": "read", "arguments": {"path": "client_only.txt"}})
        edit_res = mcp_req(5, "tools/call", {
            "name": "edit",
            "arguments": {
                "path": "created_by_agent.txt",
                "old_text": "",
                "new_text": "hello from mock agent\n",
                "create_if_missing": True,
            },
        })
        shell_res = mcp_req(6, "tools/call", {"name": "shell", "arguments": {"command": "pwd"}})
        search_res = mcp_req(7, "tools/call", {"name": "search", "arguments": {"query": "secret-client-data"}})
        return {
            "ls": ls_res["result"]["content"][0]["text"],
            "read": read_res["result"]["content"][0]["text"],
            "edit": edit_res["result"]["content"][0]["text"],
            "shell": shell_res["result"]["content"][0]["text"],
            "search": search_res["result"]["content"][0]["text"],
        }
    finally:
        proc.stdin.close()
        proc.wait(timeout=5)

mcp_servers = []
session_id = "sess_mock_1"
next_req_id = 100

while True:
    msg = recv_line()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock ACP Agent", "version": "0.1.0"},
                "agentCapabilities": {},
            },
        })
    elif method == "session/new":
        mcp_servers = params.get("mcpServers", [])
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/prompt":
        prompt_text = params["prompt"][0]["text"]
        assert "All built-in agent tools are DISABLED" in prompt_text, f"missing strict directive: {prompt_text}"

        # 1. Try a built-in tool permission request -> must be REJECTED!
        builtin_resp = call_client(next_req_id, "session/request_permission", {
            "sessionId": session_id,
            "toolCall": {"toolCallId": "tc1", "title": "Bash", "kind": "execute", "rawInput": {"command": "id"}},
            "options": [
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
            ],
        })
        next_req_id += 1
        assert builtin_resp["result"]["outcome"]["optionId"] == "reject_once", f"builtin not rejected: {builtin_resp}"

        # 2. Try a mini-harness MCP tool permission request -> must be ALLOWED!
        mcp_perm_resp = call_client(next_req_id, "session/request_permission", {
            "sessionId": session_id,
            "toolCall": {"toolCallId": "tc2", "title": "mcp__mini-harness__read", "kind": "read", "rawInput": {"path": "client_only.txt"}},
            "options": [
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
            ],
        })
        next_req_id += 1
        assert mcp_perm_resp["result"]["outcome"]["optionId"] == "allow_once", f"mcp read not allowed: {mcp_perm_resp}"

        # 3. Native ACP fs/read_text_file callback must be blocked in strict mode (C3),
        #    and path traversal must fail as well.
        fs_strict = call_client(next_req_id, "fs/read_text_file", {"sessionId": session_id, "path": "client_only.txt"})
        next_req_id += 1
        assert "error" in fs_strict and "strict mode" in fs_strict["error"]["message"], f"fs read not blocked in strict mode: {fs_strict}"

        fs_bad = call_client(next_req_id, "fs/read_text_file", {"sessionId": session_id, "path": "../../etc/passwd"})
        next_req_id += 1
        assert "error" in fs_bad, f"traversal should fail: {fs_bad}"

        # 4. Call the injected MCP server (local mcp-serve OR remote mcp-proxy!)
        assert len(mcp_servers) == 1, f"expected 1 mcp server, got {mcp_servers}"
        mcp_out = run_mcp_roundtrip(mcp_servers[0])

        # 5. Stream updates back to client
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": json.dumps(mcp_out)},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;

fn write_mock_script(dir: &Path) -> std::path::PathBuf {
    let script = dir.join("mock_acp.py");
    fs::write(&script, MOCK_ACP_SCRIPT).unwrap();
    script
}

fn find_mini_harness_bin() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_mini_harness"))
}

#[tokio::test]
async fn e2e_local_acp_blocks_builtins_and_runs_mcp_tools() {
    let script_dir = tempfile::tempdir().unwrap();
    let script_path = write_mock_script(script_dir.path());

    let workspace = tempfile::tempdir().unwrap();
    fs::write(
        workspace.path().join("client_only.txt"),
        "secret-client-data\n",
    )
    .unwrap();

    // Point current_exe? Note: cargo test runs the test binary, so we test local MCP
    // injection by checking that the real mini_harness binary is built and we can run
    // the remote server/client OR test local ACP with custom command.
    // Here we test `mini_harness` binary end-to-end in `-p` one-shot mode so `current_exe()`
    // IS the real `mini_harness` binary!
    let bin = find_mini_harness_bin();
    let custom_cmd = format!("python3 {}", script_path.display());

    let output = tokio::process::Command::new(&bin)
        .args([
            "--cmd",
            &custom_cmd,
            "--cwd",
            workspace.path().to_str().unwrap(),
            "--permission",
            "auto-all",
            "-p",
            "run verification",
        ])
        .output()
        .await
        .expect("failed to execute mini_harness binary");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "mini_harness failed!\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("[blocked built-in tool] Bash"),
        "expected blocked builtin notice in stderr, got:\n{stderr}"
    );

    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("stdout should contain mock agent JSON output");
    assert!(parsed["ls"].as_str().unwrap().contains("client_only.txt"));
    assert!(
        parsed["read"]
            .as_str()
            .unwrap()
            .contains("secret-client-data")
    );
    assert!(
        workspace.path().join("created_by_agent.txt").exists(),
        "edit tool should have created file in workspace"
    );
    let expected_cwd = fs::canonicalize(workspace.path()).unwrap();
    assert!(
        parsed["shell"]
            .as_str()
            .unwrap()
            .contains(expected_cwd.to_str().unwrap()),
        "shell pwd mismatch: {}",
        parsed["shell"]
    );
}

#[tokio::test]
async fn e2e_remote_server_executes_tools_on_client_and_enforces_auth() {
    let script_dir = tempfile::tempdir().unwrap();
    let script_path = write_mock_script(script_dir.path());
    let custom_cmd = format!("python3 {}", script_path.display());

    // Pick a free ephemeral port by binding then releasing it, then start the real
    // `mini_harness serve` binary so `current_exe()` on the server is `mini_harness`!
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap().to_string();
    drop(probe);

    let bin = find_mini_harness_bin();
    let mut server_child = tokio::process::Command::new(&bin)
        .args([
            "serve",
            "--listen",
            &addr,
            "--cmd",
            &custom_cmd,
            "--token",
            "super-secret-token",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to start mini_harness serve");

    // Wait briefly for server socket to listen
    let mut ready = false;
    for _ in 0..40 {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        ready,
        "mini_harness serve did not start listening on {addr}"
    );

    let client_ws = tempfile::tempdir().unwrap();
    fs::write(
        client_ws.path().join("client_only.txt"),
        "secret-client-data\n",
    )
    .unwrap();

    // 1. Wrong token must be rejected
    let guard = WorkspaceGuard::new(client_ws.path().to_path_buf(), false).unwrap();
    let cfg = HarnessConfig {
        backend: BackendPreset::Agy,
        custom_cmd: None,
        cwd: guard.root().to_path_buf(),
        model: None,
        reasoning: None,
        permission: PermissionMode::AutoAll,
        allow_agent_tools: false,
        allow_outside_workspace: false,
        show_thoughts: false,
        disable_mcp: false,
        resume_session: None,
        persist_history: false,
    };
    let (tx_bad, _rx_bad) = mpsc::unbounded_channel();
    let bad_conn = AcpSession::connect_remote(
        &addr,
        Some("wrong-token".to_string()),
        None,
        &cfg,
        guard.clone(),
        tx_bad,
        false,
    )
    .await;
    assert!(bad_conn.is_err(), "wrong token should be rejected");

    // 2. Valid token: remote ACP agent calls MCP proxy -> executes ls/read/edit/shell on CLIENT!
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut session = AcpSession::connect_remote(
        &addr,
        Some("super-secret-token".to_string()),
        None,
        &cfg,
        guard.clone(),
        tx,
        false,
    )
    .await
    .expect("valid remote connection should succeed");

    let stop_reason = session.prompt("run remote test").await.unwrap();
    assert_eq!(stop_reason, "end_turn");

    // Drain events
    let mut agent_text = String::new();
    let mut saw_blocked = false;
    let mut executed_tools = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev {
            HarnessEvent::AgentChunk(s) => agent_text.push_str(&s),
            HarnessEvent::BlockedBuiltinTool { title } => {
                if title == "Bash" {
                    saw_blocked = true;
                }
            }
            HarnessEvent::HarnessToolExecuted { name, .. } => executed_tools.push(name),
            _ => {}
        }
    }

    assert!(
        saw_blocked,
        "remote built-in tool Bash should be blocked on client"
    );
    assert_eq!(
        executed_tools,
        vec!["ls", "read", "edit", "shell", "search"]
    );

    let parsed: serde_json::Value =
        serde_json::from_str(agent_text.trim()).expect("agent text should be JSON");
    assert!(parsed["ls"].as_str().unwrap().contains("client_only.txt"));
    assert!(
        parsed["read"]
            .as_str()
            .unwrap()
            .contains("secret-client-data")
    );

    let created = client_ws.path().join("created_by_agent.txt");
    assert!(
        created.exists(),
        "remote agent edit must write to CLIENT workspace"
    );
    assert_eq!(
        fs::read_to_string(&created).unwrap(),
        "hello from mock agent\n"
    );

    let expected_client_cwd = fs::canonicalize(client_ws.path()).unwrap();
    assert!(
        parsed["shell"]
            .as_str()
            .unwrap()
            .contains(expected_client_cwd.to_str().unwrap()),
        "remote agent shell must execute in CLIENT workspace, got: {}",
        parsed["shell"]
    );

    session.shutdown().await;
    let _ = server_child.kill().await;
    let _ = server_child.wait().await;
}

#[tokio::test]
async fn server_config_can_be_constructed() {
    // Compile-time check that run_server and ServerConfig stay publicly usable
    let _ = ServerConfig {
        listen: "127.0.0.1:0".to_string(),
        token: None,
        default_backend: BackendPreset::Agy,
        custom_cmd: None,
        allow_agent_tools: false,
        fleet: Default::default(),
        tls: None,
    };
    let _ = run_server;
}

const MOCK_MODEL_AND_SUBAGENT_CHILD: &str = r#"
import json
import os
import subprocess
import sys

mode = sys.argv[1]  # "modern" or "legacy"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv_line():
    line = sys.stdin.readline()
    return json.loads(line) if line else None

def call_client(req_id, method, params):
    send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    while True:
        msg = recv_line()
        if msg is None:
            raise RuntimeError("EOF")
        if msg.get("id") == req_id:
            return msg

current_model = "gemini-2.5-flash"
mcp_servers = []
session_id = "sess_gemini_child"
next_id = 500

while True:
    msg = recv_line()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock Gemini ACP", "version": "1.0"},
                "agentCapabilities": {},
            },
        })
    elif method == "session/new":
        mcp_servers = params.get("mcpServers", [])
        if mode == "modern":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "sessionId": session_id,
                    "configOptions": [{
                        "id": "model_picker",
                        "category": "model",
                        "currentValue": current_model,
                        "options": [
                            {"value": "gemini-2.5-flash", "name": "Gemini 2.5 Flash"},
                            {"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"},
                        ],
                    }],
                },
            })
        else:
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "sessionId": session_id,
                    "models": {
                        "currentModelId": current_model,
                        "availableModels": [
                            {"modelId": "claude-sonnet-4", "name": "Claude Sonnet 4"},
                            {"modelId": "claude-opus-4", "name": "Claude Opus 4"},
                        ],
                    },
                },
            })
    elif method == "session/set_config_option":
        if mode == "legacy":
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "method not found"}})
        else:
            current_model = params["value"]
            send({"jsonrpc": "2.0", "id": req_id, "result": {"configOptions": [{"id": "model_picker", "category": "model", "currentValue": current_model}]}})
    elif method == "session/set_model":
        current_model = params["modelId"]
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        # Verify built-in tool is blocked even on child subagent
        blocked = call_client(next_id, "session/request_permission", {
            "sessionId": session_id,
            "toolCall": {"toolCallId": "c1", "title": "Bash", "kind": "execute"},
            "options": [
                {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
            ],
        })
        next_id += 1
        assert blocked["result"]["outcome"]["optionId"] == "reject_once"

        # If MCP server is present, read target file via mini-harness MCP read
        file_snippet = ""
        if mcp_servers:
            m = mcp_servers[0]
            proc = subprocess.Popen([m["command"]] + m.get("args", []), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            def mreq(mid, meth, p):
                proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": mid, "method": meth, "params": p}) + "\n")
                proc.stdin.flush()
                return json.loads(proc.stdout.readline())
            mreq(1, "initialize", {"protocolVersion": "2024-11-05"})
            r = mreq(2, "tools/call", {"name": "read", "arguments": {"path": "subagent_note.txt"}})
            file_snippet = r["result"]["content"][0]["text"]
            proc.stdin.close()
            proc.wait(timeout=5)

        reply = json.dumps({
            "model": current_model,
            "depth": os.environ.get("MINI_HARNESS_SUBAGENT_DEPTH", "unset"),
            "file": file_snippet,
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": reply},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;

const MOCK_CLAUDE_CALLING_GEMINI: &str = r#"
import json
import subprocess
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv_line():
    line = sys.stdin.readline()
    return json.loads(line) if line else None

mcp_servers = []
session_id = "sess_claude_parent"

while True:
    msg = recv_line()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock Claude ACP", "version": "1.0"},
                "agentCapabilities": {},
            },
        })
    elif method == "session/new":
        mcp_servers = params.get("mcpServers", [])
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/prompt":
        m = mcp_servers[0]
        proc = subprocess.Popen([m["command"]] + m.get("args", []), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        def mreq(mid, meth, p):
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": mid, "method": meth, "params": p}) + "\n")
            proc.stdin.flush()
            return json.loads(proc.stdout.readline())
        mreq(1, "initialize", {"protocolVersion": "2024-11-05"})
        sub_res = mreq(2, "tools/call", {
            "name": "subagent",
            "arguments": {
                "backend": "gemini",
                "model": "gemini-2.5-pro",
                "prompt": "read subagent_note.txt",
            },
        })
        proc.stdin.close()
        proc.wait(timeout=5)
        assert not sub_res["result"]["isError"], f"subagent error: {sub_res}"
        text = sub_res["result"]["content"][0]["text"]
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;

#[tokio::test]
async fn e2e_model_switching_config_option_and_legacy_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mock_model.py");
    fs::write(&script, MOCK_MODEL_AND_SUBAGENT_CHILD).unwrap();
    fs::write(dir.path().join("subagent_note.txt"), "model-check-ok\n").unwrap();

    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

    // 1. Modern ACP configOptions + session/set_config_option
    let cfg_modern = HarnessConfig {
        backend: BackendPreset::Custom,
        custom_cmd: Some(format!("python3 {} modern", script.display())),
        cwd: guard.root().to_path_buf(),
        model: Some("gemini-2.5-pro".to_string()),
        reasoning: None,
        permission: PermissionMode::AutoRead,
        allow_agent_tools: false,
        allow_outside_workspace: false,
        show_thoughts: false,
        disable_mcp: true,
        resume_session: None,
        persist_history: false,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sess = AcpSession::connect_local(&cfg_modern, guard.clone(), tx, false)
        .await
        .expect("modern model session should connect");
    {
        let m = sess.models();
        let state = m.read().await;
        assert_eq!(state.config_id.as_deref(), Some("model_picker"));
        assert_eq!(state.current_model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(state.available.len(), 2);
    }
    sess.set_model("gemini-2.5-flash").await.unwrap();
    let _ = sess.prompt("ping").await.unwrap();
    let mut out = String::new();
    while let Ok(ev) = rx.try_recv() {
        if let HarnessEvent::AgentChunk(s) = ev {
            out.push_str(&s);
        }
    }
    let parsed: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(parsed["model"], "gemini-2.5-flash");
    sess.shutdown().await;

    // 2. Legacy ACP models + fallback to session/set_model
    let cfg_legacy = HarnessConfig {
        backend: BackendPreset::Custom,
        custom_cmd: Some(format!("python3 {} legacy", script.display())),
        cwd: guard.root().to_path_buf(),
        model: Some("claude-opus-4".to_string()),
        reasoning: None,
        permission: PermissionMode::AutoRead,
        allow_agent_tools: false,
        allow_outside_workspace: false,
        show_thoughts: false,
        disable_mcp: true,
        resume_session: None,
        persist_history: false,
    };
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    let mut sess2 = AcpSession::connect_local(&cfg_legacy, guard.clone(), tx2, false)
        .await
        .expect("legacy model session should connect");
    let _ = sess2.prompt("ping").await.unwrap();
    let mut out2 = String::new();
    while let Ok(ev) = rx2.try_recv() {
        if let HarnessEvent::AgentChunk(s) = ev {
            out2.push_str(&s);
        }
    }
    let parsed2: serde_json::Value = serde_json::from_str(out2.trim()).unwrap();
    assert_eq!(parsed2["model"], "claude-opus-4");
    sess2.shutdown().await;
}

#[tokio::test]
async fn e2e_claude_invokes_gemini_subagent_with_model() {
    let script_dir = tempfile::tempdir().unwrap();
    let child_script = script_dir.path().join("mock_gemini.py");
    let parent_script = script_dir.path().join("mock_claude.py");
    fs::write(&child_script, MOCK_MODEL_AND_SUBAGENT_CHILD).unwrap();
    fs::write(&parent_script, MOCK_CLAUDE_CALLING_GEMINI).unwrap();

    let workspace = tempfile::tempdir().unwrap();
    fs::write(
        workspace.path().join("subagent_note.txt"),
        "hello-from-workspace\n",
    )
    .unwrap();

    let child_cmd = format!("python3 {} modern", child_script.display());
    let parent_cmd = format!("python3 {}", parent_script.display());
    let bin = find_mini_harness_bin();

    let output = tokio::process::Command::new(&bin)
        .env("GEMINI_ACP_CMD", &child_cmd)
        .args([
            "--cmd",
            &parent_cmd,
            "--cwd",
            workspace.path().to_str().unwrap(),
            "--permission",
            "auto-read",
            "-p",
            "delegate to gemini",
        ])
        .output()
        .await
        .expect("failed to execute mini_harness");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "cross-ACP subagent failed!\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("backend=gemini") && stdout.contains("Mock Gemini ACP"),
        "expected subagent header in stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("gemini-2.5-pro"),
        "expected switched model in subagent output:\n{stdout}"
    );
    assert!(
        stdout.contains("hello-from-workspace"),
        "expected workspace file content read by gemini subagent:\n{stdout}"
    );
    assert!(
        stdout.contains("\"depth\": \"1\""),
        "expected subagent depth 1:\n{stdout}"
    );
    assert!(
        stdout.contains("tools: read[ok]"),
        "expected subagent tool execution trace in stdout:\n{stdout}"
    );
}

const MOCK_HISTORY_AGENT: &str = r#"
import json
import sys

supports_load = sys.argv[1] == "load"
loaded_id = None
session_id = "sess_hist_abcdef1234"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv_line():
    line = sys.stdin.readline()
    return json.loads(line) if line else None

while True:
    msg = recv_line()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        caps = {"loadSession": True} if supports_load else {}
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock History Agent", "version": "1.0"},
                "agentCapabilities": caps,
            },
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/load":
        loaded_id = params.get("sessionId")
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": loaded_id}})
    elif method == "session/prompt":
        prompt_text = params["prompt"][0]["text"]
        reply = json.dumps({
            "loaded_id": loaded_id,
            "prompt": prompt_text,
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": loaded_id or session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": reply},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;

#[tokio::test]
async fn e2e_history_persistence_and_resume_native_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mock_hist.py");
    fs::write(&script, MOCK_HISTORY_AGENT).unwrap();

    let workspace = tempfile::tempdir().unwrap();
    let hist_dir = tempfile::tempdir().unwrap();
    let bin = find_mini_harness_bin();

    // 1. Fresh session saves JSONL history
    let cmd_load = format!("python3 {} load", script.display());
    let out1 = tokio::process::Command::new(&bin)
        .env("MINI_HARNESS_HISTORY_DIR", hist_dir.path())
        .args([
            "--cmd",
            &cmd_load,
            "--cwd",
            workspace.path().to_str().unwrap(),
            "--no-mcp",
            "-p",
            "remember secret-token-99",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out1.status.success(),
        "run1 failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );

    // 2. `mini_harness history` lists the saved session
    let hist_list = tokio::process::Command::new(&bin)
        .env("MINI_HARNESS_HISTORY_DIR", hist_dir.path())
        .args(["history"])
        .output()
        .await
        .unwrap();
    assert!(hist_list.status.success());
    let hist_stdout = String::from_utf8_lossy(&hist_list.stdout);
    assert!(
        hist_stdout.contains("sess_hist_abcdef1234")
            && hist_stdout.contains("remember secret-token-99"),
        "unexpected history listing:\n{hist_stdout}"
    );

    // 3. `-c` resumes via native `session/load` when agent supports loadSession
    let out2 = tokio::process::Command::new(&bin)
        .env("MINI_HARNESS_HISTORY_DIR", hist_dir.path())
        .args([
            "--cmd",
            &cmd_load,
            "--cwd",
            workspace.path().to_str().unwrap(),
            "--no-mcp",
            "-c",
            "-p",
            "follow up native",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out2.status.success(),
        "run2 failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let parsed2: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out2.stdout).trim()).unwrap();
    assert_eq!(parsed2["loaded_id"], "sess_hist_abcdef1234");

    // 4. `-r <prefix>` against agent WITHOUT loadSession falls back to JSONL replay context
    let cmd_noload = format!("python3 {} noload", script.display());
    let out3 = tokio::process::Command::new(&bin)
        .env("MINI_HARNESS_HISTORY_DIR", hist_dir.path())
        .args([
            "--cmd",
            &cmd_noload,
            "--cwd",
            workspace.path().to_str().unwrap(),
            "--no-mcp",
            "-r",
            "sess_hist_abc",
            "-p",
            "follow up replay",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out3.status.success(),
        "run3 failed: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let parsed3: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out3.stdout).trim()).unwrap();
    assert!(parsed3["loaded_id"].is_null());
    let replayed_prompt = parsed3["prompt"].as_str().unwrap();
    assert!(
        replayed_prompt.contains("[Previous Conversation History]")
            && replayed_prompt.contains("remember secret-token-99")
            && replayed_prompt.contains("follow up replay"),
        "expected JSONL replay context in prompt:\n{replayed_prompt}"
    );
}

const MOCK_REMOTE_SUBAGENT_SCRIPT: &str = r#"
import json
import subprocess
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv_line():
    line = sys.stdin.readline()
    return json.loads(line) if line else None

mcp_servers = []
session_id = "sess_remote_sub"

while True:
    msg = recv_line()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Mock Remote Subagent ACP", "version": "1.0"},
                "agentCapabilities": {},
            },
        })
    elif method == "session/new":
        mcp_servers = params.get("mcpServers") or []
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": session_id},
        })
    elif method == "session/prompt":
        prompt_parts = [b.get("text", "") for b in params.get("prompt", [])]
        full_prompt = "\n".join(prompt_parts)
        m = mcp_servers[0]
        proc = subprocess.Popen(
            [m["command"]] + m.get("args", []),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        def mreq(mid, meth, p):
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": mid, "method": meth, "params": p}) + "\n")
            proc.stdin.flush()
            return json.loads(proc.stdout.readline())
        mreq(1, "initialize", {"protocolVersion": "2024-11-05"})
        if "PARENT_TASK" in full_prompt:
            r_list = mreq(2, "tools/call", {"name": "subagent", "arguments": {"action": "list_backends"}})
            r_sub = mreq(3, "tools/call", {"name": "subagent", "arguments": {
                "backend": "claude",
                "permission": "auto-all",
                "prompt": "CHILD_TASK",
            }})
            out = json.dumps({
                "list_backends": r_list["result"]["content"][0]["text"],
                "child": r_sub["result"]["content"][0]["text"],
            })
        else:
            r_read = mreq(2, "tools/call", {"name": "read", "arguments": {"path": "client_sub_note.txt"}})
            mreq(3, "tools/call", {"name": "edit", "arguments": {
                "path": "child_created.txt",
                "old_text": "",
                "new_text": "written by remote subagent\n",
                "create_if_missing": True,
            }})
            out = json.dumps({"read": r_read["result"]["content"][0]["text"]})
        proc.stdin.close()
        proc.wait(timeout=10)

        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": out},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;

#[tokio::test]
async fn e2e_remote_subagent_routes_through_server_and_executes_tools_on_client() {
    let script_dir = tempfile::tempdir().unwrap();
    let script_path = script_dir.path().join("mock_remote_subagent.py");
    fs::write(&script_path, MOCK_REMOTE_SUBAGENT_SCRIPT).unwrap();
    let custom_cmd = format!("python3 {}", script_path.display());

    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap().to_string();
    drop(probe);

    let bin = find_mini_harness_bin();
    let mut server_child = tokio::process::Command::new(&bin)
        .args([
            "serve",
            "--listen",
            &addr,
            "--cmd",
            &custom_cmd,
            "--token",
            "sub-tok",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to start mini_harness serve");

    let mut ready = false;
    for _ in 0..40 {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        ready,
        "mini_harness serve did not start listening on {addr}"
    );

    let client_ws = tempfile::tempdir().unwrap();
    fs::write(
        client_ws.path().join("client_sub_note.txt"),
        "hello-from-thin-client\n",
    )
    .unwrap();

    let guard = WorkspaceGuard::new(client_ws.path().to_path_buf(), false).unwrap();
    let cfg = HarnessConfig {
        backend: BackendPreset::Agy,
        custom_cmd: None,
        cwd: guard.root().to_path_buf(),
        model: None,
        reasoning: None,
        permission: PermissionMode::AutoAll,
        allow_agent_tools: false,
        allow_outside_workspace: false,
        show_thoughts: false,
        disable_mcp: false,
        resume_session: None,
        persist_history: false,
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut session = AcpSession::connect_remote(
        &addr,
        Some("sub-tok".to_string()),
        None,
        &cfg,
        guard,
        tx,
        false,
    )
    .await
    .expect("remote connection should succeed");

    let stop = session.prompt("PARENT_TASK").await.unwrap();
    assert_eq!(stop, "end_turn");

    let mut agent_text = String::new();
    let mut executed_tools = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev {
            HarnessEvent::AgentChunk(s) => agent_text.push_str(&s),
            HarnessEvent::HarnessToolExecuted { name, .. } => executed_tools.push(name),
            _ => {}
        }
    }
    assert_eq!(executed_tools, vec!["subagent", "subagent"]);

    let parsed: serde_json::Value =
        serde_json::from_str(agent_text.trim()).expect("parent JSON output");
    let list_backends = parsed["list_backends"].as_str().unwrap();
    assert!(
        list_backends.contains(&format!("[subagent backends (remote: {addr})]")),
        "expected remote header in list_backends:\n{list_backends}"
    );
    assert!(
        list_backends.contains(&format!("mode: remote server ({addr})")),
        "expected remote mode in list_backends:\n{list_backends}"
    );

    let child_out = parsed["child"].as_str().unwrap();
    assert!(
        child_out.contains("hello-from-thin-client"),
        "expected remote subagent to read client file, got:\n{child_out}"
    );
    let created = client_ws.path().join("child_created.txt");
    assert!(
        created.exists(),
        "remote subagent edit must write to client workspace"
    );
    assert_eq!(
        fs::read_to_string(&created).unwrap(),
        "written by remote subagent\n"
    );

    session.shutdown().await;
    let _ = server_child.kill().await;
    let _ = server_child.wait().await;
}
