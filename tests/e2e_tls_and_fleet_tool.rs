use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::net::{TcpListener, TcpStream};

use mini_harness::fleet::ctl::{fetch_fleet_list, resolve_fleet_client_target};
use mini_harness::tools::WorkspaceGuard;
use mini_harness::tools::fleet::{FleetToolArgs, run_fleet_tool_mcp};
use mini_harness::tools::subagent::{
    RemoteSubagentTarget, SubagentArgs, run_subagent_with_context,
};

const MOCK_SUBAGENT_ACP_SCRIPT: &str = r#"
import json
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv_line():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)

session_id = "sess_mock_fleet_subagent_1"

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
                "agentInfo": {"name": "Mock Fleet Subagent ACP", "version": "1.0.0"},
                "agentCapabilities": {},
            },
        })
    elif method == "session/new":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": session_id,
                "configOptions": [],
            },
        })
    elif method == "session/set_config_option":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"configOptions": []},
        })
    elif method == "session/prompt":
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "MOCK_FLEET_SUBAGENT_OK"},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;

struct DaemonGuard {
    label: String,
    child: Option<Child>,
    logs: Arc<Mutex<String>>,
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
        if let Some(stdout) = child.stdout.take() {
            let logs_clone = Arc::clone(&logs);
            std::thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    let mut guard = logs_clone.lock().unwrap();
                    guard.push_str("[stdout] ");
                    guard.push_str(&line);
                    guard.push('\n');
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let logs_clone = Arc::clone(&logs);
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let mut guard = logs_clone.lock().unwrap();
                    guard.push_str("[stderr] ");
                    guard.push_str(&line);
                    guard.push('\n');
                }
            });
        }

        Self {
            label,
            child: Some(child),
            logs,
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(c) => c.try_wait(),
            None => Ok(None),
        }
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

fn write_mock_subagent_script(dir: &Path) -> PathBuf {
    let script = dir.join("mock_subagent_acp.py");
    fs::write(&script, MOCK_SUBAGENT_ACP_SCRIPT).unwrap();
    script
}

async fn free_ephemeral_addr() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    addr
}

async fn wait_for_tcp_ready(addr: &str, server: &mut DaemonGuard) {
    for _ in 0..60 {
        if let Ok(Some(status)) = server.try_wait() {
            panic!(
                "{} exited early with {status}\nlogs:\n{}",
                server.label,
                server.logs()
            );
        }
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "{} did not start listening on {addr}\nlogs:\n{}",
        server.label,
        server.logs()
    );
}

fn spawn_serve(args: &[&str]) -> DaemonGuard {
    let bin = find_mini_harness_bin();
    let mut cmd = Command::new(&bin);
    cmd.arg("serve").args(args);
    DaemonGuard::spawn("mini_harness serve", cmd)
}

fn spawn_worker(addr: &str, args: &[&str]) -> DaemonGuard {
    let bin = find_mini_harness_bin();
    let mut cmd = Command::new(&bin);
    cmd.arg("worker").arg(addr).arg("--no-history").args(args);
    let label = format!("worker({})", args.join(" "));
    DaemonGuard::spawn(label, cmd)
}

async fn run_fleet_cmd(
    addr: &str,
    token: Option<&str>,
    tls_ca: Option<&Path>,
    args: &[&str],
) -> std::process::Output {
    let bin = find_mini_harness_bin();
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.env_remove("MINI_HARNESS_TLS")
        .env_remove("MINI_HARNESS_TLS_CA")
        .env_remove("MINI_HARNESS_TLS_SERVER_NAME")
        .env_remove("MINI_HARNESS_TLS_INSECURE");
    cmd.arg("fleet").args(["-s", addr]);
    if let Some(tok) = token {
        cmd.args(["--token", tok]);
    }
    if let Some(ca) = tls_ca {
        cmd.arg("--tls-ca").arg(ca);
    }
    cmd.args(args);
    cmd.kill_on_drop(true);

    tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .expect("fleet command timed out")
        .expect("failed to execute fleet command")
}

async fn run_settings_cmd(config_dir: &Path, args: &[&str]) -> std::process::Output {
    let bin = find_mini_harness_bin();
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.env("MINI_HARNESS_CONFIG_DIR", config_dir);
    cmd.arg("settings").args(args);
    cmd.kill_on_drop(true);

    tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .expect("settings command timed out")
        .expect("failed to execute settings command")
}

#[tokio::test]
async fn e2e_tls_serve_worker_and_fleet_end_to_end() {
    let cert_dir = tempfile::tempdir().unwrap();
    let bin = find_mini_harness_bin();

    let keygen_out = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(&bin)
            .args([
                "tls-keygen",
                "--out-dir",
                cert_dir.path().to_str().unwrap(),
                "--san",
                "localhost",
                "--san",
                "127.0.0.1",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("tls-keygen timed out")
    .expect("failed to execute tls-keygen");
    assert_eq!(
        keygen_out.status.code(),
        Some(0),
        "tls-keygen failed: {}",
        String::from_utf8_lossy(&keygen_out.stderr)
    );

    let crt_path = cert_dir.path().join("server.crt");
    let key_path = cert_dir.path().join("server.key");
    assert!(crt_path.exists(), "server.crt should exist");
    assert!(key_path.exists(), "server.key should exist");

    let addr = free_ephemeral_addr().await;
    let mut server = spawn_serve(&[
        "--listen",
        &addr,
        "--tls-cert",
        crt_path.to_str().unwrap(),
        "--tls-key",
        key_path.to_str().unwrap(),
        "--worker-token",
        "wsec",
        "--ctl-token",
        "csec",
    ]);
    wait_for_tcp_ready(&addr, &mut server).await;

    let worker_ws = tempfile::tempdir().unwrap();
    let _worker = spawn_worker(
        &addr,
        &[
            "--id",
            "tls-node",
            "--tag",
            "secure",
            "--permission",
            "auto-all",
            "--token",
            "wsec",
            "--tls-ca",
            crt_path.to_str().unwrap(),
            "--cwd",
            worker_ws.path().to_str().unwrap(),
        ],
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let list_json: Value = loop {
        let out = run_fleet_cmd(&addr, Some("csec"), Some(&crt_path), &["list", "--json"]).await;
        if out.status.success() {
            let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
                panic!(
                    "invalid JSON from TLS fleet list: {e}\nstdout:\n{}",
                    String::from_utf8_lossy(&out.stdout)
                )
            });
            let workers = val["workers"].as_array().cloned().unwrap_or_default();
            if workers.iter().any(|w| w["id"] == "tls-node") {
                break val;
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for tls-node to connect\nserver logs:\n{}",
                server.logs()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let tls_node = list_json["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "tls-node")
        .unwrap();
    let tags = tls_node["tags"].as_array().unwrap();
    assert!(
        tags.iter().any(|t| t == "secure"),
        "expected tags to contain `secure`, got: {tags:?}"
    );
    assert_eq!(list_json["acp"]["active"], 0);

    let exec_out = run_fleet_cmd(
        &addr,
        Some("csec"),
        Some(&crt_path),
        &["exec", "tls-node", "--", "echo", "TLS_OK"],
    )
    .await;
    assert_eq!(
        exec_out.status.code(),
        Some(0),
        "TLS fleet exec failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&exec_out.stdout),
        String::from_utf8_lossy(&exec_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&exec_out.stdout).contains("TLS_OK"),
        "expected TLS_OK in stdout, got:\n{}",
        String::from_utf8_lossy(&exec_out.stdout)
    );

    // Plain non-TLS client against the TLS server must fail with exit code 2.
    let plain_out = run_fleet_cmd(&addr, Some("csec"), None, &["list"]).await;
    assert_eq!(
        plain_out.status.code(),
        Some(2),
        "expected exit code 2 for plain client against TLS server, stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&plain_out.stdout),
        String::from_utf8_lossy(&plain_out.stderr)
    );
}

#[tokio::test]
async fn e2e_fleet_mcp_tool_and_subagent_worker_dispatch() {
    let script_dir = tempfile::tempdir().unwrap();
    let script_path = write_mock_subagent_script(script_dir.path());
    let custom_cmd = format!("python3 {}", script_path.display());

    let addr = free_ephemeral_addr().await;
    let mut server = spawn_serve(&[
        "--listen",
        &addr,
        "--cmd",
        &custom_cmd,
        "--worker-token",
        "wsec",
        "--ctl-token",
        "csec",
    ]);
    wait_for_tcp_ready(&addr, &mut server).await;

    let worker_ws = tempfile::tempdir().unwrap();
    let _worker = spawn_worker(
        &addr,
        &[
            "--id",
            "w-edge",
            "--tag",
            "edge",
            "--permission",
            "auto-all",
            "--token",
            "wsec",
            "--cwd",
            worker_ws.path().to_str().unwrap(),
        ],
    );

    let target = resolve_fleet_client_target(Some(&addr), Some("csec"), None);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(snap) = fetch_fleet_list(&target, None).await
            && snap.workers.iter().any(|w| w.id == "w-edge")
        {
            break;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for w-edge via fetch_fleet_list\nserver logs:\n{}",
                server.logs()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let remote = Some(RemoteSubagentTarget {
        server_addr: addr.clone(),
        token: Some("csec".to_string()),
        fleet: None,
        tls: None,
        advisor: None,
        ..Default::default()
    });

    let list_out = run_fleet_tool_mcp(
        FleetToolArgs {
            action: "list".to_string(),
            ..Default::default()
        },
        remote.as_ref(),
    )
    .await
    .expect("fleet MCP tool list failed");
    assert!(
        list_out.contains("w-edge"),
        "expected w-edge in fleet MCP list output, got:\n{list_out}"
    );

    let exec_out = run_fleet_tool_mcp(
        FleetToolArgs {
            action: "exec".to_string(),
            selector: Some("w-edge".to_string()),
            command: Some("echo MCP_EXEC_OK".to_string()),
            ..Default::default()
        },
        remote.as_ref(),
    )
    .await
    .expect("fleet MCP tool exec failed");
    assert!(
        exec_out.contains("MCP_EXEC_OK"),
        "expected MCP_EXEC_OK in fleet MCP exec output, got:\n{exec_out}"
    );

    let caller_ws = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(caller_ws.path().to_path_buf(), false).unwrap();
    let subagent_out = run_subagent_with_context(
        &guard,
        SubagentArgs {
            worker: Some("w-edge".to_string()),
            prompt: "hello".to_string(),
            ..Default::default()
        },
        0,
        remote,
    )
    .await
    .expect("subagent worker dispatch failed");
    assert!(
        subagent_out.contains("MOCK_FLEET_SUBAGENT_OK"),
        "expected MOCK_FLEET_SUBAGENT_OK in subagent output, got:\n{subagent_out}"
    );

    let zero_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let snap = fetch_fleet_list(&target, None)
            .await
            .expect("fetch_fleet_list after subagent failed");
        if snap.acp_active == 0 {
            break;
        }
        if Instant::now() >= zero_deadline {
            panic!(
                "expected acp_active == 0 after subagent, got {}",
                snap.acp_active
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn e2e_settings_cli_and_compact_model_persistence() {
    let cfg_dir = tempfile::tempdir().unwrap();

    let set_model = run_settings_cmd(cfg_dir.path(), &["compact-model", "claude/haiku"]).await;
    assert_eq!(
        set_model.status.code(),
        Some(0),
        "settings compact-model failed: {}",
        String::from_utf8_lossy(&set_model.stderr)
    );

    let set_reasoning = run_settings_cmd(cfg_dir.path(), &["compact-reasoning", "low"]).await;
    assert_eq!(
        set_reasoning.status.code(),
        Some(0),
        "settings compact-reasoning failed: {}",
        String::from_utf8_lossy(&set_reasoning.stderr)
    );

    let show_out = run_settings_cmd(cfg_dir.path(), &["show"]).await;
    assert_eq!(
        show_out.status.code(),
        Some(0),
        "settings show failed: {}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    let show_stdout = String::from_utf8_lossy(&show_out.stdout);
    assert!(
        show_stdout.contains("claude/haiku"),
        "expected claude/haiku in settings show output, got:\n{show_stdout}"
    );
    assert!(
        show_stdout.contains("low"),
        "expected low in settings show output, got:\n{show_stdout}"
    );

    let reset_out = run_settings_cmd(cfg_dir.path(), &["reset"]).await;
    assert_eq!(
        reset_out.status.code(),
        Some(0),
        "settings reset failed: {}",
        String::from_utf8_lossy(&reset_out.stderr)
    );

    let show_after = run_settings_cmd(cfg_dir.path(), &["show"]).await;
    assert_eq!(show_after.status.code(), Some(0));
    let after_stdout = String::from_utf8_lossy(&show_after.stdout);
    assert!(
        !after_stdout.contains("claude/haiku"),
        "expected claude/haiku to be cleared after reset, got:\n{after_stdout}"
    );
    assert!(
        after_stdout.contains("<active model> (default)"),
        "expected default compact_model after reset, got:\n{after_stdout}"
    );
    assert!(
        after_stdout.contains("compact_reasoning: <default>"),
        "expected default compact_reasoning after reset, got:\n{after_stdout}"
    );
}
