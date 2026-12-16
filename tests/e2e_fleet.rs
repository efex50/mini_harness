use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harness_core::fleet::proto::{
    METHOD_TOOL_CALL_V1, METHOD_TOOL_PREFLIGHT_V1, ScopedToolCallParams,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;

const MOCK_FLEET_ACP_SCRIPT: &str = r#"
import json
import os
import subprocess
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

def build_config_options(current_model, current_reasoning):
    return [
        {
            "id": "model",
            "category": "model",
            "currentValue": current_model,
            "options": [
                {"value": "mock-fast", "name": "Mock Fast"},
                {"value": "mock-pro", "name": "Mock Pro"},
            ],
        },
        {
            "id": "thought_level",
            "category": "thought_level",
            "currentValue": current_reasoning,
            "options": [
                {"value": "low", "name": "Low"},
                {"value": "medium", "name": "Medium"},
                {"value": "high", "name": "High"},
                {"value": "xhigh", "name": "Extra High"},
            ],
        },
    ]

current_model = "mock-fast"
current_reasoning = "medium"
mcp_servers = []
session_id = "sess_fleet_mock_1"
next_req_id = 200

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
                "agentInfo": {"name": "Mock Fleet ACP", "version": "1.0.0"},
                "agentCapabilities": {},
            },
        })
    elif method == "session/new":
        mcp_servers = params.get("mcpServers", [])
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": session_id,
                "configOptions": build_config_options(current_model, current_reasoning),
            },
        })
    elif method == "session/set_config_option":
        cid = params.get("configId")
        val = params.get("value")
        if cid == "model" and val:
            current_model = val
        elif cid in ("thought_level", "effort", "reasoning") and val:
            current_reasoning = val
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "configOptions": build_config_options(current_model, current_reasoning),
            },
        })
    elif method == "session/prompt":
        sleep_ms = int(os.environ.get("MOCK_SLEEP_MS", "0") or "0")
        if sleep_ms > 0:
            time.sleep(sleep_ms / 1000.0)

        # 1. Built-in tool permission request -> must be REJECTED (G1 + blocked stream)
        builtin_resp = call_client(next_req_id, "session/request_permission", {
            "sessionId": session_id,
            "toolCall": {
                "toolCallId": "tc-builtin-bash",
                "title": "Bash",
                "kind": "execute",
                "rawInput": {"command": "id"},
            },
            "options": [
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
            ],
        })
        next_req_id += 1
        assert builtin_resp["result"]["outcome"]["optionId"] == "reject_once", (
            f"expected builtin Bash to be rejected, got: {builtin_resp}"
        )

        # 2. Invoke injected mini-harness MCP tools (edit + shell pwd)
        assert len(mcp_servers) == 1, f"expected 1 mcp server, got {mcp_servers}"
        m = mcp_servers[0]
        proc = subprocess.Popen(
            [m["command"]] + m.get("args", []),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        def mcp_req(mid, meth, p):
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": mid, "method": meth, "params": p}) + "\n")
            proc.stdin.flush()
            return json.loads(proc.stdout.readline())

        try:
            init_r = mcp_req(1, "initialize", {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "mock-fleet", "version": "1"},
            })
            assert "result" in init_r, f"mcp init failed: {init_r}"
            edit_r = mcp_req(2, "tools/call", {
                "name": "edit",
                "arguments": {
                    "path": "fleet_created.txt",
                    "old_text": "",
                    "new_text": f"created with reasoning={current_reasoning}\n",
                    "create_if_missing": True,
                },
            })
            assert not edit_r["result"].get("isError", False), f"mcp edit failed: {edit_r}"
            shell_r = mcp_req(3, "tools/call", {
                "name": "shell",
                "arguments": {"command": "pwd"},
            })
            assert not shell_r["result"].get("isError", False), f"mcp shell failed: {shell_r}"
            pwd_out = shell_r["result"]["content"][0]["text"]
        finally:
            proc.stdin.close()
            proc.wait(timeout=5)

        reply = f"model={current_model} reasoning={current_reasoning} pwd={pwd_out.strip()}"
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

struct DaemonGuard {
    label: String,
    child: Option<Child>,
    logs: Arc<Mutex<String>>,
    log_rx: watch::Receiver<usize>,
    _log_tx: Arc<watch::Sender<usize>>,
}

impl DaemonGuard {
    fn spawn(label: impl Into<String>, mut cmd: Command) -> Self {
        let label = label.into();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {label}: {e}"));

        let logs = Arc::new(Mutex::new(String::new()));
        let (log_tx, log_rx) = watch::channel(0usize);
        let log_tx = Arc::new(log_tx);
        if let Some(stdout) = child.stdout.take() {
            let logs_clone = Arc::clone(&logs);
            let tx_clone = Arc::clone(&log_tx);
            std::thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    {
                        let mut guard = logs_clone.lock().unwrap();
                        guard.push_str("[stdout] ");
                        guard.push_str(&line);
                        guard.push('\n');
                    }
                    tx_clone.send_modify(|seq| *seq = seq.wrapping_add(1));
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let logs_clone = Arc::clone(&logs);
            let tx_clone = Arc::clone(&log_tx);
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    {
                        let mut guard = logs_clone.lock().unwrap();
                        guard.push_str("[stderr] ");
                        guard.push_str(&line);
                        guard.push('\n');
                    }
                    tx_clone.send_modify(|seq| *seq = seq.wrapping_add(1));
                }
            });
        }

        Self {
            label,
            child: Some(child),
            logs,
            log_rx,
            _log_tx: log_tx,
        }
    }

    #[cfg(unix)]
    fn id(&self) -> u32 {
        self.child.as_ref().expect("daemon already waited").id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(c) => c.try_wait(),
            None => Ok(None),
        }
    }

    #[cfg(unix)]
    fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.take().expect("daemon already waited").wait()
    }

    fn logs(&self) -> String {
        self.logs.lock().unwrap().clone()
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Ok(None) = child.try_wait() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

fn find_mini_harness_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mini_harness"))
}

fn write_mock_fleet_script(dir: &Path) -> PathBuf {
    let script = dir.join("mock_fleet_acp.py");
    fs::write(&script, MOCK_FLEET_ACP_SCRIPT).unwrap();
    script
}

fn parse_server_listen_addr(logs: &str) -> Option<String> {
    const PREFIX: &str = "mini_harness server listening on ";
    for line in logs.lines() {
        let stripped = line.strip_prefix("[stderr] ").unwrap_or(line);
        if let Some(rest) = stripped.strip_prefix(PREFIX) {
            let candidate = rest.split(" (").next().map(str::trim).unwrap_or("");
            if candidate.parse::<SocketAddr>().is_ok() {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

async fn wait_for_server_listen_addr(server: &mut DaemonGuard) -> String {
    let mut log_rx = server.log_rx.clone();
    let timeout = Duration::from_secs(20);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(addr) = parse_server_listen_addr(&server.logs()) {
            return addr;
        }
        if let Ok(Some(status)) = server.try_wait() {
            panic!(
                "{} exited early with {status}\nlogs:\n{}",
                server.label,
                server.logs()
            );
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "{} did not start listening within {timeout:?}\nlogs:\n{}",
                server.label,
                server.logs()
            );
        }
        let wait_for = remaining.min(Duration::from_millis(200));
        let _ = tokio::time::timeout(wait_for, log_rx.changed()).await;
    }
}

async fn spawn_serve_ephemeral_in_dir(
    current_dir: Option<&Path>,
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> (DaemonGuard, String) {
    let bin = find_mini_harness_bin();
    let mut cmd = Command::new(&bin);
    if let Some(dir) = current_dir {
        cmd.current_dir(dir);
    }
    cmd.arg("serve")
        .args(["--listen", "127.0.0.1:0"])
        .args(extra_args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut server = DaemonGuard::spawn("mini_harness serve", cmd);
    let addr = wait_for_server_listen_addr(&mut server).await;
    (server, addr)
}

async fn spawn_serve_ephemeral(
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> (DaemonGuard, String) {
    spawn_serve_ephemeral_in_dir(None, extra_args, envs).await
}

fn spawn_worker(addr: &str, args: &[&str]) -> DaemonGuard {
    let bin = find_mini_harness_bin();
    let mut cmd = Command::new(&bin);
    cmd.arg("worker").arg(addr).arg("--no-history").args(args);
    let label = format!("worker({})", args.join(" "));
    DaemonGuard::spawn(label, cmd)
}

async fn run_fleet_cmd(addr: &str, token: Option<&str>, args: &[&str]) -> std::process::Output {
    let bin = find_mini_harness_bin();
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("fleet").args(["-s", addr]);
    if let Some(tok) = token {
        cmd.args(["--token", tok]);
    }
    cmd.args(args);
    cmd.kill_on_drop(true);

    tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("fleet command timed out")
        .expect("failed to execute fleet command")
}

async fn fleet_list_json(addr: &str, token: Option<&str>) -> Value {
    let out = run_fleet_cmd(addr, token, &["list", "--json"]).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "fleet list --json failed (code {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("invalid JSON from fleet list --json: {e}\nstdout:\n{stdout}");
    })
}

async fn poll_workers_present(addr: &str, token: Option<&str>, expected_ids: &[&str]) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let val = fleet_list_json(addr, token).await;
        let workers = val["workers"].as_array().cloned().unwrap_or_default();
        let all_present = expected_ids
            .iter()
            .all(|id| workers.iter().any(|w| w["id"] == *id));
        if all_present {
            return val;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for workers {expected_ids:?}; last list:\n{}",
                serde_json::to_string_pretty(&val).unwrap()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn parse_ndjson(raw: &str) -> Vec<Value> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad NDJSON line `{l}`: {e}")))
        .collect()
}

#[tokio::test]
async fn e2e_fleet_list_and_token_role_separation() {
    let (_server, addr) = spawn_serve_ephemeral(
        &["--worker-token", "w-secret", "--ctl-token", "c-secret"],
        &[],
    )
    .await;

    let ws_a = tempfile::tempdir().unwrap();
    let ws_b = tempfile::tempdir().unwrap();

    let _w_a = spawn_worker(
        &addr,
        &[
            "--token",
            "w-secret",
            "--id",
            "pi-a",
            "--tag",
            "arm",
            "--tag",
            "edge",
            "--cwd",
            ws_a.path().to_str().unwrap(),
        ],
    );
    let _w_b = spawn_worker(
        &addr,
        &[
            "--token",
            "w-secret",
            "--id",
            "pi-b",
            "--tag",
            "x86",
            "--cwd",
            ws_b.path().to_str().unwrap(),
        ],
    );

    let list = poll_workers_present(&addr, Some("c-secret"), &["pi-a", "pi-b"]).await;
    assert_eq!(list["acp"]["active"], 0);
    let workers = list["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 2);

    let pi_a = workers.iter().find(|w| w["id"] == "pi-a").unwrap();
    let pi_b = workers.iter().find(|w| w["id"] == "pi-b").unwrap();

    let canon_a = fs::canonicalize(ws_a.path()).unwrap();
    let canon_b = fs::canonicalize(ws_b.path()).unwrap();

    assert_eq!(pi_a["tags"], json!(["arm", "edge"]));
    assert_eq!(pi_a["cwd"], canon_a.to_string_lossy().as_ref());
    assert_eq!(pi_a["permission"], "auto-read");
    assert_eq!(pi_a["status"], "online");
    assert_eq!(pi_a["active_tasks"], 0);
    assert_eq!(pi_a["os"], std::env::consts::OS);
    assert_eq!(pi_a["arch"], std::env::consts::ARCH);

    assert_eq!(pi_b["tags"], json!(["x86"]));
    assert_eq!(pi_b["cwd"], canon_b.to_string_lossy().as_ref());
    assert_eq!(pi_b["permission"], "auto-read");
    assert_eq!(pi_b["status"], "online");
    assert_eq!(pi_b["active_tasks"], 0);

    // Worker with wrong token must exit immediately with code 2.
    let bin = find_mini_harness_bin();
    let bad_worker = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(&bin)
            .args([
                "worker",
                &addr,
                "--token",
                "wrong",
                "--id",
                "bad-worker",
                "--cwd",
                ws_a.path().to_str().unwrap(),
                "--no-history",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("wrong-token worker should exit immediately")
    .expect("failed to spawn wrong-token worker");
    assert_eq!(
        bad_worker.status.code(),
        Some(2),
        "expected exit code 2 for wrong worker token, stderr:\n{}",
        String::from_utf8_lossy(&bad_worker.stderr)
    );

    // Controller using worker token must be rejected with exit code 2 (strict token role separation).
    let bad_ctl = run_fleet_cmd(&addr, Some("w-secret"), &["list", "--json"]).await;
    assert_eq!(
        bad_ctl.status.code(),
        Some(2),
        "expected exit code 2 when controller uses worker token, stderr:\n{}",
        String::from_utf8_lossy(&bad_ctl.stderr)
    );
}

#[tokio::test]
async fn e2e_fleet_exec_tool_selectors_and_permissions() {
    let (_server, addr) = spawn_serve_ephemeral(&["--token", "tok"], &[]).await;

    let ws_all = tempfile::tempdir().unwrap();
    let ws_ro = tempfile::tempdir().unwrap();
    fs::write(ws_ro.path().join("hello.txt"), "hello from w-ro\n").unwrap();

    let _w_all = spawn_worker(
        &addr,
        &[
            "--token",
            "tok",
            "--id",
            "w-all",
            "--permission",
            "auto-all",
            "--tag",
            "prod",
            "--cwd",
            ws_all.path().to_str().unwrap(),
        ],
    );
    let _w_ro = spawn_worker(
        &addr,
        &[
            "--token",
            "tok",
            "--id",
            "w-ro",
            "--permission",
            "auto-read",
            "--tag",
            "edge",
            "--cwd",
            ws_ro.path().to_str().unwrap(),
        ],
    );

    poll_workers_present(&addr, Some("tok"), &["w-all", "w-ro"]).await;

    // 1. `fleet exec all -- echo hi`: w-all succeeds, w-ro is denied, controller exits 1.
    let exec_all = run_fleet_cmd(
        &addr,
        Some("tok"),
        &["exec", "all", "--format", "json", "--", "echo", "hi"],
    )
    .await;
    assert_eq!(
        exec_all.status.code(),
        Some(1),
        "expected exit code 1 when one worker is denied, stderr:\n{}",
        String::from_utf8_lossy(&exec_all.stderr)
    );
    let results = parse_ndjson(&String::from_utf8_lossy(&exec_all.stdout));
    assert_eq!(results.len(), 2);
    let r_all = results.iter().find(|r| r["worker"] == "w-all").unwrap();
    let r_ro = results.iter().find(|r| r["worker"] == "w-ro").unwrap();
    assert_eq!(r_all["status"], "ok");
    assert_eq!(r_all["exitCode"], 0);
    assert!(
        r_all["output"].as_str().unwrap().contains("hi"),
        "expected `hi` in w-all output: {}",
        r_all["output"]
    );
    assert_eq!(
        r_ro["status"], "denied",
        "expected w-ro to report a permission denial: {r_ro}"
    );
    assert_eq!(r_ro["isError"], true);

    // 2. `fleet exec tag:prod -- sh -c "echo ok; exit 3"`: hits ONLY w-all, exitCode 3, ctl exits 1.
    let exec_prod = run_fleet_cmd(
        &addr,
        Some("tok"),
        &[
            "exec",
            "tag:prod",
            "--format",
            "json",
            "--",
            "sh",
            "-c",
            "'echo ok; exit 3'",
        ],
    )
    .await;
    assert_eq!(exec_prod.status.code(), Some(1));
    let prod_results = parse_ndjson(&String::from_utf8_lossy(&exec_prod.stdout));
    assert_eq!(prod_results.len(), 1);
    assert_eq!(prod_results[0]["worker"], "w-all");
    assert_eq!(prod_results[0]["exitCode"], 3);
    assert!(prod_results[0]["output"].as_str().unwrap().contains("ok"));

    // 3. `fleet tool w-ro read --args '{"path":"hello.txt"}'`: succeeds and prints file contents.
    let tool_read = run_fleet_cmd(
        &addr,
        Some("tok"),
        &["tool", "w-ro", "read", "--args", r#"{"path":"hello.txt"}"#],
    )
    .await;
    assert_eq!(
        tool_read.status.code(),
        Some(0),
        "tool read failed: {}",
        String::from_utf8_lossy(&tool_read.stderr)
    );
    assert!(
        String::from_utf8_lossy(&tool_read.stdout).contains("hello from w-ro"),
        "expected file contents in stdout: {}",
        String::from_utf8_lossy(&tool_read.stdout)
    );

    // 4. `fleet exec w-ro -- echo nope`: denied -> exit 1.
    let exec_ro = run_fleet_cmd(&addr, Some("tok"), &["exec", "w-ro", "--", "echo", "nope"]).await;
    assert_eq!(exec_ro.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&exec_ro.stderr).contains("1 denied"),
        "expected denied summary in stderr: {}",
        String::from_utf8_lossy(&exec_ro.stderr)
    );
}

#[tokio::test]
async fn e2e_fleet_hung_worker_isolation_and_heartbeat_eviction() {
    let (_server, addr) =
        spawn_serve_ephemeral(&["--heartbeat-secs", "1", "--token", "sec"], &[]).await;

    let ws_good = tempfile::tempdir().unwrap();
    let _w_good = spawn_worker(
        &addr,
        &[
            "--token",
            "sec",
            "--id",
            "w-good",
            "--permission",
            "auto-all",
            "--cwd",
            ws_good.path().to_str().unwrap(),
        ],
    );

    // Raw-TCP fake worker `w-hung`: accepts scoped preflight but ignores tool calls and pings.
    let hung_stream = TcpStream::connect(&addr).await.unwrap();
    let (hung_read, mut hung_write) = hung_stream.into_split();
    let hello = json!({
        "type": "worker_hello",
        "proto": 1,
        "token": "sec",
        "id": "w-hung",
        "nonce": "hung-nonce-1",
        "version": "0.1.0",
        "os": "linux",
        "arch": "x86_64",
        "hostname": "hung-host",
        "cwd": "/tmp",
        "tags": ["hung"],
        "permission": "auto-all",
        "allow_outside_workspace": false,
        "caps": {
            "tools": ["ls", "read", "edit", "shell", "search", "subagent"],
            "prompt": true,
            "max_tasks": 1,
            "max_inflight": 4,
            "scoped_tool_call": true,
        }
    });
    let mut hello_line = serde_json::to_string(&hello).unwrap();
    hello_line.push('\n');
    hung_write.write_all(hello_line.as_bytes()).await.unwrap();
    hung_write.flush().await.unwrap();

    let mut hung_reader = TokioBufReader::new(hung_read);
    let mut welcome_line = String::new();
    hung_reader.read_line(&mut welcome_line).await.unwrap();
    let welcome: Value = serde_json::from_str(welcome_line.trim()).unwrap();
    assert_eq!(welcome["ok"], true, "w-hung welcome failed: {welcome}");

    poll_workers_present(&addr, Some("sec"), &["w-good", "w-hung"]).await;

    // Note: server adds a 5s RPC grace window (`timeout_ms + 5000ms`), so `--timeout 2s`
    // resolves in ~7s (well below the 30s default) and exits 124.
    let started = Instant::now();
    let exec = run_fleet_cmd(
        &addr,
        Some("sec"),
        &[
            "exec",
            "all",
            "--timeout",
            "2s",
            "--format",
            "json",
            "--",
            "echo",
            "fast",
        ],
    );
    let mut hung_lines = hung_reader.lines();
    let mut saw_scoped_shell = false;
    let exec_out = tokio::select! {
        output = exec => output,
        () = async {
            while let Some(line) = hung_lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                match request["method"].as_str() {
                    Some(METHOD_TOOL_PREFLIGHT_V1) => {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": { "output": "", "isError": false },
                        });
                        hung_write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    Some(METHOD_TOOL_CALL_V1) => {
                        let params: ScopedToolCallParams =
                            serde_json::from_value(request["params"].clone()).unwrap();
                        assert_eq!(params.name, "shell");
                        saw_scoped_shell = true;
                    }
                    _ => {}
                }
            }
        } => panic!("w-hung connection closed before fleet exec completed"),
    };
    let elapsed = started.elapsed();
    assert!(
        saw_scoped_shell,
        "w-hung never received the scoped shell call"
    );

    assert_eq!(
        exec_out.status.code(),
        Some(124),
        "expected exit code 124 (timeout), stderr:\n{}",
        String::from_utf8_lossy(&exec_out.stderr)
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "fleet exec took too long ({elapsed:?})"
    );

    let results = parse_ndjson(&String::from_utf8_lossy(&exec_out.stdout));
    assert_eq!(results.len(), 2);
    let r_good = results.iter().find(|r| r["worker"] == "w-good").unwrap();
    let r_hung = results.iter().find(|r| r["worker"] == "w-hung").unwrap();
    assert_eq!(r_good["status"], "ok");
    assert!(r_good["output"].as_str().unwrap().contains("fast"));
    assert_eq!(r_hung["status"], "timeout");

    // Verify `w-hung` is evicted by heartbeat while `w-good` remains online.
    let evict_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let list = fleet_list_json(&addr, Some("sec")).await;
        let workers = list["workers"].as_array().unwrap();
        let has_hung = workers.iter().any(|w| w["id"] == "w-hung");
        let has_good = workers
            .iter()
            .any(|w| w["id"] == "w-good" && w["status"] == "online");
        if !has_hung && has_good {
            break;
        }
        if Instant::now() >= evict_deadline {
            panic!(
                "w-hung was not evicted in time; list:\n{}",
                serde_json::to_string_pretty(&list).unwrap()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    drop(hung_lines);
    drop(hung_write);
}

#[tokio::test]
async fn e2e_fleet_prompt_reverse_dial_zero_idle_acp_and_reasoning() {
    let script_dir = tempfile::tempdir().unwrap();
    let script_path = write_mock_fleet_script(script_dir.path());
    let custom_cmd = format!("python3 {}", script_path.display());

    let server_dir = tempfile::tempdir().unwrap();
    let (_server, addr) = spawn_serve_ephemeral_in_dir(
        Some(server_dir.path()),
        &["--cmd", &custom_cmd, "--max-acp", "1", "--token", "sec"],
        &[],
    )
    .await;

    let worker_ws = tempfile::tempdir().unwrap();
    let _w_dev = spawn_worker(
        &addr,
        &[
            "--token",
            "sec",
            "--id",
            "w-dev",
            "--permission",
            "auto-all",
            "--cwd",
            worker_ws.path().to_str().unwrap(),
        ],
    );

    let before = poll_workers_present(&addr, Some("sec"), &["w-dev"]).await;
    assert_eq!(before["acp"]["active"], 0);

    let prompt_out = run_fleet_cmd(
        &addr,
        Some("sec"),
        &[
            "prompt",
            "w-dev",
            "--reasoning",
            "xhigh",
            "-p",
            "create file",
        ],
    )
    .await;
    let stdout = String::from_utf8_lossy(&prompt_out.stdout);
    let stderr = String::from_utf8_lossy(&prompt_out.stderr);
    assert_eq!(
        prompt_out.status.code(),
        Some(0),
        "fleet prompt failed!\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("reasoning=xhigh"),
        "expected reasoning=xhigh in stdout, got:\n{stdout}"
    );

    let canon_ws = fs::canonicalize(worker_ws.path()).unwrap();
    assert!(
        stdout.contains(canon_ws.to_str().unwrap()),
        "expected worker workspace pwd `{}` in stdout, got:\n{stdout}",
        canon_ws.display()
    );

    let created = worker_ws.path().join("fleet_created.txt");
    assert!(
        created.exists(),
        "fleet_created.txt must exist in w-dev's workspace"
    );
    assert!(
        fs::read_to_string(&created)
            .unwrap()
            .contains("reasoning=xhigh")
    );
    assert!(
        !server_dir.path().join("fleet_created.txt").exists(),
        "fleet_created.txt must NOT be created in server dir"
    );

    assert!(
        stderr.contains("blocked built-in tool: Bash"),
        "expected blocked built-in Bash event in stderr, got:\n{stderr}"
    );

    // Zero idle ACP processes after prompt completes (poll briefly for async permit drop).
    let zero_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let after = fleet_list_json(&addr, Some("sec")).await;
        if after["acp"]["active"] == 0 {
            break;
        }
        if Instant::now() >= zero_deadline {
            panic!("expected acp.active == 0 after prompt, got: {after}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn e2e_fleet_max_acp_capacity_and_sigterm_goodbye() {
    let script_dir = tempfile::tempdir().unwrap();
    let script_path = write_mock_fleet_script(script_dir.path());
    let custom_cmd = format!("python3 {}", script_path.display());

    let (_server, addr) = spawn_serve_ephemeral(
        &["--cmd", &custom_cmd, "--max-acp", "1", "--token", "sec"],
        &[("MOCK_SLEEP_MS", "2500")],
    )
    .await;

    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    let mut w1 = spawn_worker(
        &addr,
        &[
            "--token",
            "sec",
            "--id",
            "w1",
            "--permission",
            "auto-all",
            "--cwd",
            ws1.path().to_str().unwrap(),
        ],
    );
    let _w2 = spawn_worker(
        &addr,
        &[
            "--token",
            "sec",
            "--id",
            "w2",
            "--permission",
            "auto-all",
            "--cwd",
            ws2.path().to_str().unwrap(),
        ],
    );

    poll_workers_present(&addr, Some("sec"), &["w1", "w2"]).await;

    // Launch slow prompt on w1 in background to hold the single ACP slot.
    let bin = find_mini_harness_bin();
    let slow_child = tokio::process::Command::new(&bin)
        .args([
            "fleet", "-s", &addr, "--token", "sec", "prompt", "w1", "-p", "slow",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn slow fleet prompt");

    // Wait briefly until the single ACP slot is held.
    let slot_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let list = fleet_list_json(&addr, Some("sec")).await;
        if list["acp"]["active"] == 1 {
            break;
        }
        if Instant::now() >= slot_deadline {
            panic!("timed out waiting for acp.active == 1; list: {list}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Second prompt on w2 with `--queue 1s` must fail with ACP capacity error (-32004).
    let second_out = run_fleet_cmd(
        &addr,
        Some("sec"),
        &["prompt", "w2", "--queue", "1s", "-p", "second"],
    )
    .await;
    let second_stderr = String::from_utf8_lossy(&second_out.stderr);
    assert!(
        !second_out.status.success(),
        "expected second prompt to fail due to ACP capacity"
    );
    assert!(
        second_stderr.contains("-32004") || second_stderr.to_ascii_lowercase().contains("capacity"),
        "expected capacity/-32004 error in stderr, got:\n{second_stderr}"
    );

    // First prompt must finish with exit 0.
    let slow_out = tokio::time::timeout(Duration::from_secs(10), slow_child.wait_with_output())
        .await
        .expect("first slow prompt timed out")
        .expect("failed waiting for slow prompt");
    assert_eq!(
        slow_out.status.code(),
        Some(0),
        "slow prompt failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&slow_out.stdout),
        String::from_utf8_lossy(&slow_out.stderr)
    );

    // Send SIGTERM to w1 and verify instant removal via `worker/goodbye` (< 1.5s).
    #[cfg(unix)]
    {
        let pid = w1.id().to_string();
        let kill_status = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("failed to send SIGTERM to w1");
        assert!(kill_status.success(), "kill -TERM {pid} failed");

        let bye_deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let list = fleet_list_json(&addr, Some("sec")).await;
            let workers = list["workers"].as_array().unwrap();
            let has_w1 = workers.iter().any(|w| w["id"] == "w1");
            let has_w2 = workers.iter().any(|w| w["id"] == "w2");
            if !has_w1 && has_w2 {
                break;
            }
            if Instant::now() >= bye_deadline {
                panic!(
                    "w1 was not removed within 1.5s after SIGTERM; list:\n{}",
                    serde_json::to_string_pretty(&list).unwrap()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let w1_exit = w1.wait().unwrap();
        assert_eq!(w1_exit.code(), Some(0));
    }
}
