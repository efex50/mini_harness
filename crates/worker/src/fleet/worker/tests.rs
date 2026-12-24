use super::*;

fn test_worker_config(cwd: PathBuf, permission: PermissionMode) -> WorkerConfig {
    WorkerConfig {
        server: "127.0.0.1:0".to_string(),
        token: None,
        activation_token: None,
        activation_token_file: None,
        identity_file: None,
        worker_name: None,
        rotate_key: false,
        reactivate: false,
        pair: false,
        tls: None,
        id: "test-worker".to_string(),
        tags: vec![],
        cwd,
        permission,
        managed: false,
        max_permission: permission,
        managed_config_file: None,
        allow_outside_workspace: false,
        max_project_escape: MaxProjectEscape::None,
        allow_task_subagents: false,
        allow_project_auto_all: false,
        allow_tools: None,
        allow_prompt: true,
        max_tasks: 2,
        max_inflight: 4,
        max_task_secs: 60,
        approval_timeout_secs: crate::fleet::proto::APPROVAL_DEFAULT_TIMEOUT_SECS,
        resume_stale_ttl_secs: 172_800,
        persist_history: false,
        allow_remote_control: false,
        allow_remote_shell: false,
        allow_remote_upload: false,
        max_shells: 2,
        shell_idle_secs: 900,
        shell_max_secs: 0,
        policy_file: None,
        policy_keys_dir: None,
        audit_log_file: None,
        allow_port_forward: PortAllowlist::default(),
        allow_unattended_desktop: false,
        desktop_consent_cmd: None,
        kvkk_policy_file: None,
        access_log_file: None,
        running_tasks_file: None,
        update_pubkeys: Vec::new(),
        allow_self_update: true,
    }
}

#[test]
fn running_task_journal_persists_clears_and_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(RUNNING_TASKS_FILE);
    let store = RunningTaskStore::new(&path);
    store
        .add(RunningTaskRecord {
            id: "t-1".into(),
            cmd: "build the project".into(),
            pid: Some(42),
            started_at: 1_700_000_000,
            tail: "compiling".into(),
        })
        .unwrap();
    store
        .add(RunningTaskRecord {
            id: "t-2".into(),
            cmd: "run tests".into(),
            pid: None,
            started_at: 1_700_000_001,
            tail: String::new(),
        })
        .unwrap();
    assert_eq!(store.load().len(), 2);

    // A fresh store (simulating a restart) sees the same journal.
    let reloaded = RunningTaskStore::new(&path);
    let tasks = reloaded.load();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].id, "t-1");
    assert_eq!(tasks[0].pid, Some(42));
    assert!(path.exists());

    // Normal completion removes only that entry; clear empties the journal.
    reloaded.remove("t-1").unwrap();
    assert_eq!(reloaded.load().len(), 1);
    reloaded.clear().unwrap();
    assert!(RunningTaskStore::new(&path).load().is_empty());
    assert_eq!(
        serde_json::from_str::<Vec<RunningTaskRecord>>(&std::fs::read_to_string(&path).unwrap())
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn default_paths_are_derived_from_the_identity_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.identity_file = Some(dir.path().join("state").join("worker-identity.json"));
    assert_eq!(
        default_running_tasks_path(&cfg),
        dir.path().join("state").join(RUNNING_TASKS_FILE)
    );
    assert_eq!(
        default_update_pending_path(&cfg),
        dir.path()
            .join("state")
            .join(crate::update::PENDING_UPDATE_FILE)
    );
    cfg.running_tasks_file = Some(dir.path().join("custom.json"));
    assert_eq!(
        default_running_tasks_path(&cfg),
        dir.path().join("custom.json")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tunnel_allowlist_and_desktop_consent_are_enforced_by_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("access.jsonl");
    let open = |port: u16, id: &str, record: bool| json!({ "tunnel_id": id, "port": port, "requester": "it-admin", "record": record });
    let make_cfg = |consent: Option<&str>, unattended: bool| {
        let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
        cfg.allow_port_forward = PortAllowlist::parse("5900,3389").unwrap();
        cfg.access_log_file = Some(log_path.clone());
        cfg.desktop_consent_cmd = consent.map(String::from);
        cfg.allow_unattended_desktop = unattended;
        cfg
    };

    // Headless without a hook: deny. Ports outside the allowlist: deny.
    let (peer, task) = spawn_test_runtime(make_cfg(None, false)).await;
    let err = peer.request("tunnel/open", open(5900, "t1", false)).await;
    assert!(err.unwrap_err().to_string().contains("not approved"));
    let err = peer.request("tunnel/open", open(22, "t2", false)).await;
    assert!(
        err.unwrap_err()
            .to_string()
            .contains("--allow-port-forward 22")
    );
    // Recording is off by default, before the user is even asked.
    let err = peer.request("tunnel/open", open(5900, "t3", true)).await;
    assert!(
        err.unwrap_err()
            .to_string()
            .contains("recording is disabled")
    );
    task.abort();

    // With consent (or unattended opt-in) the gate passes; whether anything listens on the
    // port is irrelevant to the decision.
    for (consent, unattended, want) in [
        (Some("true"), false, "approved"),
        (Some("false"), true, "unattended"),
    ] {
        let (peer, task) = spawn_test_runtime(make_cfg(consent, unattended)).await;
        if let Err(err) = peer.request("tunnel/open", open(3389, want, false)).await {
            assert!(
                err.to_string().contains("connect to 127.0.0.1:3389"),
                "{err}"
            );
        }
        task.abort();
        let log = harness_core::kvkk::LocalAccessLog::new(&log_path);
        let entries = log.read().unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.tunnel_id == want && e.consent == want),
            "{entries:?}"
        );
    }
    let log = harness_core::kvkk::LocalAccessLog::new(&log_path);
    assert!(log.verify_chain().unwrap());
    let entries = log.read().unwrap();
    assert!(entries.iter().any(|e| e.tunnel_id == "t1"
        && e.event == "rejected"
        && e.kind == "desktop"
        && e.requester == "it-admin"));
}

async fn spawn_test_runtime(cfg: WorkerConfig) -> (RpcClient, tokio::task::JoinHandle<()>) {
    let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;
    (peer, task)
}

async fn spawn_test_runtime_rt(
    cfg: WorkerConfig,
) -> (RpcClient, tokio::task::JoinHandle<()>, Arc<WorkerRuntime>) {
    let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
    let (worker_stream, peer_stream) = tokio::io::duplex(64 * 1024);
    let (w_read, w_write) = tokio::io::split(worker_stream);
    let (p_read, p_write) = tokio::io::split(peer_stream);

    let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
        RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
    let (peer_rpc, _peer_req_rx, _peer_notif_rx) =
        RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);

    let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
    let rt_out = Arc::clone(&rt);
    let loop_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                maybe_req = worker_req_rx.recv() => {
                    let Some(req) = maybe_req else { break; };
                    let r = Arc::clone(&rt);
                    tokio::spawn(async move {
                        r.handle_request(req).await;
                    });
                }
                maybe_notif = worker_notif_rx.recv() => {
                    let Some(notif) = maybe_notif else { break; };
                    rt.handle_notification(notif).await;
                }
            }
        }
    });
    (peer_rpc, loop_task, rt_out)
}

#[tokio::test]
async fn exec_stream_streams_output_and_enforces_permission_and_allowlist() {
    use crate::fleet::proto::b64_decode;
    let dir = tempfile::tempdir().unwrap();

    let spawn = |cfg: WorkerConfig| {
        let guard = WorkspaceGuard::new(cfg.cwd.clone(), false).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(256 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);
        let (worker_rpc, mut worker_req_rx, _wn) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer_rpc, _pr, peer_notif_rx) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        tokio::spawn(async move {
            while let Some(req) = worker_req_rx.recv().await {
                let r = Arc::clone(&rt);
                tokio::spawn(async move { r.handle_request(req).await });
            }
        });
        (peer_rpc, peer_notif_rx, _pr, _wn)
    };

    // auto-read worker refuses exec_stream like it refuses the shell tool.
    let (peer, _n, _a, _b) = spawn(test_worker_config(
        dir.path().to_path_buf(),
        PermissionMode::AutoRead,
    ));
    let err = peer
        .request(
            "fleet/exec_stream",
            json!({ "exec_id": "e1", "command": "echo hi" }),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("permission denied"), "{err:#}");

    // allow_tools without shell refuses too.
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
    cfg.allow_tools = Some(vec!["read".to_string()]);
    let (peer, _n, _a, _b) = spawn(cfg);
    let err = peer
        .request(
            "fleet/exec_stream",
            json!({ "exec_id": "e1", "command": "echo hi" }),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("disabled"), "{err:#}");

    // auto-all streams chunks before the reply.
    let (peer, mut notifs, _a, _b) = spawn(test_worker_config(
        dir.path().to_path_buf(),
        PermissionMode::AutoAll,
    ));
    let res = peer
        .request(
            "fleet/exec_stream",
            json!({ "exec_id": "e2", "command": "echo out; echo err >&2; exit 4" }),
        )
        .await
        .unwrap();
    assert_eq!(res["status"], "failed");
    assert_eq!(res["exitCode"], 4);
    let mut out = String::new();
    let mut err = String::new();
    while let Ok(n) = notifs.try_recv() {
        assert_eq!(n.method, "fleet/exec_out");
        assert_eq!(n.params["exec_id"], "e2");
        let data = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
        match n.params["stream"].as_str().unwrap() {
            "stdout" => out.push_str(&String::from_utf8_lossy(&data)),
            _ => err.push_str(&String::from_utf8_lossy(&data)),
        }
    }
    assert_eq!(out, "out\n");
    assert_eq!(err, "err\n");

    // exec_cancel stops a long command.
    let p2 = peer.clone();
    let run = tokio::spawn(async move {
        p2.request(
            "fleet/exec_stream",
            json!({ "exec_id": "e3", "command": "sleep 20", "timeout_ms": 30000 }),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let c = peer
        .request("fleet/exec_cancel", json!({ "exec_id": "e3" }))
        .await
        .unwrap();
    assert_eq!(c["cancelled"], true);
    let res = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(res["status"], "cancelled");
}

#[tokio::test]
async fn control_is_denied_without_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    assert!(!cfg.allow_remote_control);
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
    for action in ["drain", "shutdown", "restart"] {
        let err = peer
            .request("worker/control", json!({ "action": action }))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("remote control is disabled"),
            "{err:#}"
        );
    }
    assert!(!rt.draining.load(Ordering::SeqCst));
    assert!(rt.exit_tx.subscribe().borrow().is_none());
    task.abort();
}

#[tokio::test]
async fn control_drain_undrain_and_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.allow_remote_control = true;
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
    let tool = json!({ "name": "ls", "arguments": {} });

    let pong = peer.request("ping", json!({ "ts": 1 })).await.unwrap();
    assert_eq!(pong["draining"], false);
    assert!(pong["health"]["cpus"].as_u64().is_some());
    assert!(pong["health"]["worker_uptime_secs"].as_u64().is_some());
    assert_eq!(pong["health"]["acp_tasks"], 0);
    assert_eq!(pong["health"]["execs"], 0);

    let r = peer
        .request("worker/control", json!({ "action": "drain" }))
        .await
        .unwrap();
    assert_eq!(r["draining"], true);
    let pong = peer.request("ping", json!({ "ts": 2 })).await.unwrap();
    assert_eq!(pong["draining"], true);
    let err = peer
        .request("harness/tool_call", tool.clone())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("draining"));

    let r = peer
        .request("worker/control", json!({ "action": "undrain" }))
        .await
        .unwrap();
    assert_eq!(r["draining"], false);
    let ok = peer.request("harness/tool_call", tool).await.unwrap();
    assert_eq!(ok["isError"], false);

    assert!(
        peer.request("worker/control", json!({ "action": "bogus" }))
            .await
            .is_err()
    );
    assert!(rt.exit_tx.subscribe().borrow().is_none());

    let mut exit_rx = rt.exit_tx.subscribe();
    peer.request("worker/control", json!({ "action": "restart" }))
        .await
        .unwrap();
    exit_rx.changed().await.unwrap();
    assert_eq!(*exit_rx.borrow(), Some(WORKER_RESTART_EXIT_CODE));
    assert!(rt.draining.load(Ordering::SeqCst));
    task.abort();
}

/// The ACP worker and the ACP-less worker word the AutoRead refusal differently.
fn auto_read_refusal(tool: &str) -> String {
    if cfg!(feature = "acp") {
        format!("permission denied for {tool} in non-interactive mode")
    } else {
        format!("tool '{tool}' requires approval; denied in permission mode 'auto-read'")
    }
}

#[tokio::test]
async fn auto_read_worker_refuses_shell_and_edit_even_with_permission_override() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    let (peer, task) = spawn_test_runtime(cfg).await;

    let shell_res = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "shell",
                "arguments": {
                    "command": "echo pwned > marker.txt",
                    "permission": "auto-all"
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(shell_res["isError"], true);
    let out = shell_res["output"].as_str().unwrap();
    assert!(out.contains(&auto_read_refusal("shell")), "{out}");
    assert!(!dir.path().join("marker.txt").exists());

    let edit_res = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "edit",
                "arguments": {
                    "path": "evil.txt",
                    "new_text": "bad",
                    "create_if_missing": true,
                    "permission": "auto-all"
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(edit_res["isError"], true);
    let out = edit_res["output"].as_str().unwrap();
    assert!(out.contains(&auto_read_refusal("edit")), "{out}");
    assert!(!dir.path().join("evil.txt").exists());

    task.abort();
}

#[tokio::test]
async fn worker_guard_blocks_parent_traversal_read() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    let (peer, task) = spawn_test_runtime(cfg).await;

    let res = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "read",
                "arguments": {
                    "path": "../etc/passwd"
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(res["isError"], true);
    let out = res["output"].as_str().unwrap();
    assert!(out.contains("escapes workspace root"));

    task.abort();
}

#[tokio::test]
async fn allow_tools_filter_rejects_disallowed_tool() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ok.txt"), "hello\n").unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.allow_tools = Some(vec!["read".to_string()]);
    let (peer, task) = spawn_test_runtime(cfg).await;

    let denied = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "ls",
                "arguments": {}
            }),
        )
        .await
        .unwrap();
    assert_eq!(denied["isError"], true);
    assert_eq!(denied["output"], "tool 'ls' is disabled on this worker");

    let allowed = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "read",
                "arguments": { "path": "ok.txt" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(allowed["isError"], false);
    assert!(allowed["output"].as_str().unwrap().contains("hello"));

    task.abort();
}

#[tokio::test]
async fn unknown_json_rpc_method_returns_method_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    let (peer, task) = spawn_test_runtime(cfg).await;

    let err = peer
        .request("evil/exec", json!({ "cmd": "id" }))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("RPC error -32601:"), "got: {err}");

    task.abort();
}

#[tokio::test]
async fn injected_cwd_and_allow_outside_are_ignored() {
    let base = tempfile::tempdir().unwrap();
    let ws = base.path().join("ws");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws.join("ws.txt"), "inside\n").unwrap();
    std::fs::write(outside.join("secret.txt"), "outside\n").unwrap();

    let mut cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
    cfg.allow_prompt = false;
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;

    // Injected cwd/allow_outside on ToolCallParams must be ignored.
    let res = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "read",
                "cwd": outside.to_string_lossy(),
                "allow_outside": true,
                "allow_outside_workspace": true,
                "arguments": {
                    "path": "../outside/secret.txt",
                    "cwd": outside.to_string_lossy(),
                    "allow_outside": true
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(res["isError"], true);
    // Typed `ReadArgs` (deny_unknown_fields) now rejects the injected keys before any path
    // resolution; either way the call must fail closed.
    let out = res["output"].as_str().unwrap();
    assert!(
        out.contains("unknown field") || out.contains("escapes workspace root"),
        "{out}"
    );

    // Top-level injected cwd/allow_outside (outside `arguments`) are ignored and the escaping
    // path is still rejected by the workspace guard.
    let res = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "read",
                "cwd": outside.to_string_lossy(),
                "allow_outside": true,
                "allow_outside_workspace": true,
                "arguments": { "path": "../outside/secret.txt" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(res["isError"], true);
    assert!(
        res["output"]
            .as_str()
            .unwrap()
            .contains("escapes workspace root"),
        "{}",
        res["output"]
    );

    // Reading a file inside the worker's fixed workspace still succeeds even with injected cwd.
    let ok = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "read",
                "cwd": outside.to_string_lossy(),
                "allow_outside": true,
                "arguments": { "path": "ws.txt" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(ok["isError"], false);
    assert!(ok["output"].as_str().unwrap().contains("inside"));

    // RunTaskParams also deserializes cleanly when injected cwd/allow_outside are present.
    let parsed_run: harness_core::fleet::proto::RunTaskParams = serde_json::from_value(json!({
        "task_id": "t1",
        "ticket": "k1",
        "prompt": "hi",
        "cwd": "/etc",
        "allow_outside": true,
        "allow_outside_workspace": true
    }))
    .unwrap();
    assert_eq!(parsed_run.task_id, "t1");
    // The injected keys leave the worker root, and with it the task workspace, unchanged.
    assert_eq!(rt.guard.root(), ws.canonicalize().unwrap());
    // A run task may request outside access, but the local flag decides.
    #[cfg(feature = "acp")]
    {
        assert!(parsed_run.allow_outside_workspace);
        let (cwd, allow_outside) =
            fleet_task::task_workspace(&rt.guard, &parsed_run, rt.cfg.allow_outside_workspace)
                .unwrap();
        assert_eq!(cwd, ws.canonicalize().unwrap());
        assert!(!allow_outside);
        // Control: the local flag opens it, but never for a confined project task.
        std::fs::create_dir(ws.join("p")).unwrap();
        let mut project_run = parsed_run;
        project_run.subdir = Some("p".into());
        let (cwd, open) = fleet_task::task_workspace(&rt.guard, &project_run, true).unwrap();
        assert_eq!(cwd, ws.canonicalize().unwrap().join("p"));
        assert!(open);
        project_run.confined = true;
        let (_, open) = fleet_task::task_workspace(&rt.guard, &project_run, true).unwrap();
        assert!(!open);
        let task_guard = WorkspaceGuard::with_scope(
            rt.guard.root().to_path_buf(),
            allow_outside,
            ScopeSet::new(),
        )
        .unwrap();
        assert!(task_guard.resolve_existing("ws.txt").is_ok());
        assert!(
            task_guard
                .resolve_existing("../outside/secret.txt")
                .is_err()
        );
    }

    task.abort();
}

#[cfg(all(unix, feature = "shell-pty"))]
#[tokio::test]
async fn remote_shell_requires_opt_in_and_enforces_limits_and_credit() {
    let dir = tempfile::tempdir().unwrap();

    let spawn_shell_rt = |cfg: WorkerConfig| {
        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(512 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);
        let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer_rpc, _peer_req_rx, peer_notif_rx) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_clone = Arc::clone(&rt);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_req = worker_req_rx.recv() => {
                        let Some(req) = maybe_req else { break; };
                        let r = Arc::clone(&rt_clone);
                        tokio::spawn(async move { r.handle_request(req).await; });
                    }
                    maybe_notif = worker_notif_rx.recv() => {
                        let Some(notif) = maybe_notif else { break; };
                        rt_clone.handle_notification(notif).await;
                    }
                }
            }
        });
        (peer_rpc, peer_notif_rx, task, rt)
    };

    // 1. Denied when allow_remote_shell=false.
    let mut denied_cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    denied_cfg.allow_outside_workspace = true;
    let (peer, _notifs, task, _rt) = spawn_shell_rt(denied_cfg);
    let err = peer
        .request(
            "shell/open",
            json!({ "shell_id": "s1", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("remote shell is disabled"),
        "{err:#}"
    );
    task.abort();

    // 2. Opted in: open, interactive input/output, max_shells, close -> single shell/exit.
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.allow_outside_workspace = true;
    cfg.allow_remote_shell = true;
    cfg.max_shells = 1;
    let (peer, mut notifs, task, _rt) = spawn_shell_rt(cfg);

    let err = peer
        .request(
            "shell/open",
            json!({ "shell_id": "", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("RPC error -32602:"), "{err:#}");

    let opened = peer
        .request(
            "shell/open",
            json!({ "shell_id": "s1", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap();
    assert_eq!(opened["shell_id"], "s1");
    assert!(opened["pid"].as_i64().is_some());

    // Duplicate shell_id and max_shells=1 enforcement.
    let dup_err = peer
        .request(
            "shell/open",
            json!({ "shell_id": "s1", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{dup_err:#}").contains("duplicate shell_id"),
        "{dup_err:#}"
    );
    let busy_err = peer
        .request(
            "shell/open",
            json!({ "shell_id": "s2", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{busy_err:#}").contains("max_shells"),
        "{busy_err:#}"
    );

    peer.notify(
        "shell/input",
        json!({ "shell_id": "s1", "b64": b64_encode(b"echo hi_$((1+1))\n") }),
    )
    .await
    .unwrap();

    let mut collected = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !collected.contains("hi_2") {
        let n = tokio::time::timeout_at(deadline, notifs.recv())
            .await
            .expect("timed out waiting for shell/output")
            .expect("notif channel closed");
        if n.method == "shell/output" && n.params["shell_id"] == "s1" {
            let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
            peer.notify(
                "shell/ack",
                json!({ "shell_id": "s1", "bytes": raw.len() as u64 }),
            )
            .await
            .unwrap();
            collected.push_str(&String::from_utf8_lossy(&raw));
        }
    }
    assert!(collected.contains("hi_2"), "{collected}");

    let closed = peer
        .request("shell/close", json!({ "shell_id": "s1" }))
        .await
        .unwrap();
    assert_eq!(closed["closed"], true);

    // Drain any trailing output and confirm exactly one shell/exit with reason "closed".
    let mut exits = Vec::new();
    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match tokio::time::timeout_at(exit_deadline, notifs.recv()).await {
            Ok(Some(n)) if n.method == "shell/exit" && n.params["shell_id"] == "s1" => {
                exits.push(n.params);
                break;
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    // Make sure no second shell/exit arrives.
    if let Ok(Some(extra)) = tokio::time::timeout(Duration::from_millis(100), notifs.recv()).await
        && extra.method == "shell/exit"
    {
        exits.push(extra.params);
    }
    assert_eq!(exits.len(), 1, "exits={exits:?}");
    assert_eq!(exits[0]["reason"], "closed");
    task.abort();
}

#[cfg(all(unix, feature = "shell-pty"))]
#[tokio::test]
async fn remote_shell_credit_window_and_idle_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let spawn_shell_rt = |cfg: WorkerConfig| {
        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(512 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);
        let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer_rpc, _peer_req_rx, peer_notif_rx) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_clone = Arc::clone(&rt);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_req = worker_req_rx.recv() => {
                        let Some(req) = maybe_req else { break; };
                        let r = Arc::clone(&rt_clone);
                        tokio::spawn(async move { r.handle_request(req).await; });
                    }
                    maybe_notif = worker_notif_rx.recv() => {
                        let Some(notif) = maybe_notif else { break; };
                        rt_clone.handle_notification(notif).await;
                    }
                }
            }
        });
        (peer_rpc, peer_notif_rx, task)
    };

    // 1. Credit window pauses without acks after ~256 KiB and resumes on ack.
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.allow_outside_workspace = true;
    cfg.allow_remote_shell = true;
    let (peer, mut notifs, task) = spawn_shell_rt(cfg);
    peer.request(
        "shell/open",
        json!({ "shell_id": "cw", "cols": 80, "rows": 24 }),
    )
    .await
    .unwrap();
    peer.notify(
        "shell/input",
        json!({ "shell_id": "cw", "b64": b64_encode(b"yes\n") }),
    )
    .await
    .unwrap();

    let mut total_received = 0usize;
    while let Ok(Some(n)) = tokio::time::timeout(Duration::from_millis(300), notifs.recv()).await {
        if n.method == "shell/output" && n.params["shell_id"] == "cw" {
            let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
            total_received += raw.len();
        }
    }
    assert!(
        total_received >= SHELL_CREDIT_WINDOW as usize,
        "expected at least 256 KiB before pausing, got {total_received}"
    );
    assert!(
        total_received < SHELL_CREDIT_WINDOW as usize + EXEC_CHUNK_BYTES,
        "exceeded credit window + 1 chunk: {total_received}"
    );

    // Send an ack (even larger than sent is clamped, and unblocks reading).
    peer.notify(
        "shell/ack",
        json!({ "shell_id": "cw", "bytes": (total_received as u64) + 10_000_000 }),
    )
    .await
    .unwrap();

    let mut more_received = 0usize;
    let resume_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while more_received == 0 {
        let n = tokio::time::timeout_at(resume_deadline, notifs.recv())
            .await
            .expect("credit ack did not resume output")
            .expect("notif channel closed");
        if n.method == "shell/output" && n.params["shell_id"] == "cw" {
            let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
            more_received += raw.len();
        }
    }
    assert!(more_received > 0);
    peer.request("shell/close", json!({ "shell_id": "cw" }))
        .await
        .unwrap();
    task.abort();

    // 2. Idle timeout (1s) kills the shell with reason "idle timeout".
    let mut idle_cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    idle_cfg.allow_outside_workspace = true;
    idle_cfg.allow_remote_shell = true;
    idle_cfg.shell_idle_secs = 1;
    let (peer2, mut notifs2, task2) = spawn_shell_rt(idle_cfg);
    peer2
        .request(
            "shell/open",
            json!({ "shell_id": "idle1", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap();

    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let exit_reason = loop {
        let n = tokio::time::timeout_at(exit_deadline, notifs2.recv())
            .await
            .expect("timed out waiting for idle timeout exit")
            .expect("notif channel closed");
        if n.method == "shell/exit" && n.params["shell_id"] == "idle1" {
            break n.params["reason"].as_str().map(ToString::to_string);
        }
    };
    assert_eq!(exit_reason.as_deref(), Some("idle timeout"));
    task2.abort();
}

#[cfg(all(unix, feature = "shell-pty"))]
#[tokio::test]
async fn remote_shell_detach_ring_buffer_and_reattach() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.allow_outside_workspace = true;
    cfg.allow_remote_shell = true;

    let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
    let (worker_stream, peer_stream) = tokio::io::duplex(512 * 1024);
    let (w_read, w_write) = tokio::io::split(worker_stream);
    let (p_read, p_write) = tokio::io::split(peer_stream);
    let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
        RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
    let (peer, _peer_req_rx, mut notifs) =
        RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
    let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
    let rt_clone = Arc::clone(&rt);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                maybe_req = worker_req_rx.recv() => {
                    let Some(req) = maybe_req else { break; };
                    let r = Arc::clone(&rt_clone);
                    tokio::spawn(async move { r.handle_request(req).await; });
                }
                maybe_notif = worker_notif_rx.recv() => {
                    let Some(notif) = maybe_notif else { break; };
                    rt_clone.handle_notification(notif).await;
                }
            }
        }
    });

    peer.request(
        "shell/open",
        json!({ "shell_id": "s-ring", "cols": 80, "rows": 24 }),
    )
    .await
    .unwrap();

    peer.notify(
        "shell/input",
        json!({ "shell_id": "s-ring", "b64": b64_encode(b"echo hello-ring\n") }),
    )
    .await
    .unwrap();

    let mut initial_out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !String::from_utf8_lossy(&initial_out).contains("hello-ring") {
        let n = tokio::time::timeout_at(deadline, notifs.recv())
            .await
            .expect("timed out waiting for hello-ring output")
            .expect("notif channel closed");
        if n.method == "shell/output" && n.params["shell_id"] == "s-ring" {
            let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
            initial_out.extend_from_slice(&raw);
        }
    }
    // Drain any remaining prompt output before detaching.
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(80), notifs.recv()).await {}

    // Detach: new output must NOT be sent while detached.
    peer.notify("shell/detach", json!({ "shell_id": "s-ring" }))
        .await
        .unwrap();
    // Give the shell loop a brief moment to process Detach before sending input.
    tokio::time::sleep(Duration::from_millis(50)).await;

    peer.notify(
        "shell/input",
        json!({ "shell_id": "s-ring", "b64": b64_encode(b"echo while-detached\n") }),
    )
    .await
    .unwrap();

    let detached_window = tokio::time::Instant::now() + Duration::from_millis(300);
    while let Ok(Some(n)) = tokio::time::timeout_at(detached_window, notifs.recv()).await {
        if n.method == "shell/output" && n.params["shell_id"] == "s-ring" {
            let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
            panic!(
                "unexpected shell/output while detached: {:?}",
                String::from_utf8_lossy(&raw)
            );
        }
    }

    // Attach: replay must contain both hello-ring and while-detached.
    let attach_res = peer
        .request(
            "shell/attach",
            json!({ "shell_id": "s-ring", "cols": 100, "rows": 30 }),
        )
        .await
        .unwrap();
    let replay_bytes = attach_res["replay_bytes"].as_u64().unwrap() as usize;
    assert!(replay_bytes > 0, "expected non-empty replay_bytes");

    let mut replay_out = Vec::new();
    let replay_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while replay_out.len() < replay_bytes {
        let n = tokio::time::timeout_at(replay_deadline, notifs.recv())
            .await
            .expect("timed out waiting for replay output")
            .expect("notif channel closed");
        if n.method == "shell/output" && n.params["shell_id"] == "s-ring" {
            let raw = b64_decode(n.params["b64"].as_str().unwrap()).unwrap();
            replay_out.extend_from_slice(&raw);
        }
    }
    let replay_text = String::from_utf8_lossy(&replay_out);
    assert!(
        replay_text.contains("hello-ring"),
        "replay missing hello-ring: {replay_text}"
    );
    assert!(
        replay_text.contains("while-detached"),
        "replay missing while-detached: {replay_text}"
    );

    // Attach to unknown shell_id -> error.
    let err = peer
        .request(
            "shell/attach",
            json!({ "shell_id": "s-missing", "cols": 80, "rows": 24 }),
        )
        .await
        .err()
        .unwrap();
    assert!(
        format!("{err:#}").contains("unknown shell_id"),
        "unexpected attach error: {err:#}"
    );

    peer.request("shell/close", json!({ "shell_id": "s-ring" }))
        .await
        .unwrap();
    task.abort();
}

#[test]
fn worker_log_ring_caps_lines_bytes_and_queries() {
    let log = WorkerLog::new();
    for i in 0..1100 {
        log.push_at(1000 + i as u64, "info", format!("line-{i}"));
    }
    let lines = log.query(None, None);
    assert_eq!(lines.len(), WORKER_LOG_MAX_LINES);
    assert_eq!(lines.first().unwrap().msg, "line-100");
    assert_eq!(lines.last().unwrap().msg, "line-1099");

    // since_ts_ms and limit filtering.
    let since = log.query(Some(2097), None);
    assert_eq!(since.len(), 2);
    assert_eq!(since[0].msg, "line-1098");
    assert_eq!(since[1].msg, "line-1099");

    let limited = log.query(None, Some(3));
    assert_eq!(limited.len(), 3);
    assert_eq!(limited[0].msg, "line-1097");
    assert_eq!(limited[2].msg, "line-1099");

    // Byte cap (256 KiB): 300 messages of ~1 KiB each -> evicted so total <= 256 KiB.
    let byte_log = WorkerLog::new();
    let payload = "x".repeat(1020);
    for i in 0..300 {
        byte_log.push_at(i as u64, "warn", format!("{i:04}{payload}"));
    }
    let kept = byte_log.query(None, None);
    let total_bytes: usize = kept.iter().map(log_line_bytes).sum();
    assert!(
        total_bytes <= WORKER_LOG_MAX_BYTES,
        "total_bytes={total_bytes}"
    );
    assert!(kept.len() < 300);
    assert!(kept.last().unwrap().msg.starts_with("0299"));

    // wlog! records to WorkerLog.
    wlog!(byte_log, "hello {}", 42);
    let tail = byte_log.query(None, Some(1));
    assert_eq!(tail[0].level, "info");
    assert_eq!(tail[0].msg, "hello 42");
}

#[tokio::test]
async fn worker_introspect_logs_processes_and_kill_exec() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
    cfg.allow_remote_control = true;
    let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;

    // Start a long exec via fleet/exec_stream.
    let p2 = peer.clone();
    let long_cmd = format!("sleep 20 # {}", "a".repeat(250));
    let exec_fut = tokio::spawn(async move {
        p2.request(
            "fleet/exec_stream",
            json!({ "exec_id": "e-long", "command": long_cmd, "timeout_ms": 30_000 }),
        )
        .await
    });

    // Wait until worker/processes lists the running exec.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let procs = loop {
        let resp = peer.request("worker/processes", json!({})).await.unwrap();
        let list = resp["processes"].as_array().unwrap().clone();
        if !list.is_empty() {
            break list;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for e-long in worker/processes"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(procs.len(), 1);
    assert_eq!(procs[0]["kind"], "exec");
    assert_eq!(procs[0]["id"], "e-long");
    assert!(procs[0]["started_ms"].as_u64().is_some());
    assert!(procs[0]["pid"].is_null());
    let summary = procs[0]["summary"].as_str().unwrap();
    assert_eq!(summary.chars().count(), PROCESS_SUMMARY_MAX_CHARS);
    assert!(summary.starts_with("sleep 20 # "));

    // worker/logs captured exec start without leaking the command body.
    let logs = peer.request("worker/logs", json!({})).await.unwrap();
    let lines = logs["lines"].as_array().unwrap();
    assert!(lines.iter().any(|l| {
        l["msg"]
            .as_str()
            .is_some_and(|m| m.contains("exec start id=e-long"))
    }));
    assert!(
        lines
            .iter()
            .all(|l| { !l["msg"].as_str().unwrap_or("").contains("aaaaaaaaaa") })
    );

    // Kill exec via worker/kill.
    let kill_res = peer
        .request("worker/kill", json!({ "kind": "exec", "id": "e-long" }))
        .await
        .unwrap();
    assert_eq!(kill_res["killed"], true);

    let exec_res = tokio::time::timeout(Duration::from_secs(5), exec_fut)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(exec_res["status"], "cancelled");

    // Process list is empty now.
    let after = peer.request("worker/processes", json!({})).await.unwrap();
    assert_eq!(after["processes"].as_array().unwrap().len(), 0);

    // Unknown id -> killed: false; invalid kind -> -32602; shell kill without opt-in -> denied.
    let miss = peer
        .request("worker/kill", json!({ "kind": "exec", "id": "missing" }))
        .await
        .unwrap();
    assert_eq!(miss["killed"], false);
    let bad_kind = peer
        .request("worker/kill", json!({ "kind": "bogus", "id": "1" }))
        .await
        .unwrap_err();
    assert!(format!("{bad_kind:#}").contains("-32602"));
    let denied_shell = peer
        .request("worker/kill", json!({ "kind": "shell", "id": "s1" }))
        .await
        .unwrap_err();
    assert!(format!("{denied_shell:#}").contains("remote shell is disabled"));

    task.abort();
}

#[cfg(all(unix, feature = "shell-pty"))]
#[tokio::test]
async fn worker_introspect_lists_and_kills_shell_with_admin_reason() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.allow_outside_workspace = true;
    cfg.allow_remote_shell = true;

    let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
    let (worker_stream, peer_stream) = tokio::io::duplex(512 * 1024);
    let (w_read, w_write) = tokio::io::split(worker_stream);
    let (p_read, p_write) = tokio::io::split(peer_stream);
    let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
        RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
    let (peer, _peer_req_rx, mut notifs) =
        RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
    let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
    let rt_clone = Arc::clone(&rt);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                maybe_req = worker_req_rx.recv() => {
                    let Some(req) = maybe_req else { break; };
                    let r = Arc::clone(&rt_clone);
                    tokio::spawn(async move { r.handle_request(req).await; });
                }
                maybe_notif = worker_notif_rx.recv() => {
                    let Some(notif) = maybe_notif else { break; };
                    rt_clone.handle_notification(notif).await;
                }
            }
        }
    });

    let opened = peer
        .request(
            "shell/open",
            json!({ "shell_id": "s-kill", "cols": 80, "rows": 24 }),
        )
        .await
        .unwrap();
    let pid = opened["pid"].as_i64().unwrap();

    let procs = peer.request("worker/processes", json!({})).await.unwrap();
    let list = procs["processes"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["kind"], "shell");
    assert_eq!(list[0]["id"], "s-kill");
    assert_eq!(list[0]["pid"], pid);
    assert_eq!(list[0]["summary"], opened["sandbox"]);

    let kill = peer
        .request("worker/kill", json!({ "kind": "shell", "id": "s-kill" }))
        .await
        .unwrap();
    assert_eq!(kill["killed"], true);

    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let reason = loop {
        let n = tokio::time::timeout_at(exit_deadline, notifs.recv())
            .await
            .expect("timed out waiting for shell/exit")
            .expect("notif channel closed");
        if n.method == "shell/exit" && n.params["shell_id"] == "s-kill" {
            break n.params["reason"].as_str().map(ToString::to_string);
        }
    };
    assert_eq!(reason.as_deref(), Some("killed by admin"));

    let after = peer.request("worker/processes", json!({})).await.unwrap();
    assert_eq!(after["processes"].as_array().unwrap().len(), 0);
    task.abort();
}

#[cfg(feature = "acp")]
#[test]
fn select_remote_permission_decision_prefers_allow_once_and_never_allow_always() {
    let opt = |id: &str, kind: &str| PermissionOption {
        option_id: id.to_string(),
        name: id.to_string(),
        kind: kind.to_string(),
    };

    // allow -> allow_once preferred even if allow_always or another allow* comes first.
    let opts = vec![
        opt("opt-always", "allow_always"),
        opt("opt-session", "allow_session"),
        opt("opt-once", "allow_once"),
        opt("opt-reject", "reject_once"),
    ];
    match select_remote_permission_decision(true, &opts) {
        PermissionDecision::SelectOption(id) => assert_eq!(id, "opt-once"),
        other => panic!("expected SelectOption(opt-once), got {other:?}"),
    }

    // allow -> fallback to first allow* that is not allow_always.
    let no_once = vec![
        opt("opt-always", "allow_always"),
        opt("opt-session", "allow_session"),
        opt("opt-reject", "reject_once"),
    ];
    match select_remote_permission_decision(true, &no_once) {
        PermissionDecision::SelectOption(id) => assert_eq!(id, "opt-session"),
        other => panic!("expected SelectOption(opt-session), got {other:?}"),
    }

    // allow with only allow_always (and reject) -> Reject (never AllowAlways).
    let only_always = vec![
        opt("opt-always", "allow_always"),
        opt("opt-reject", "reject_once"),
    ];
    assert!(matches!(
        select_remote_permission_decision(true, &only_always),
        PermissionDecision::Reject
    ));

    // deny -> Reject even when allow_once is available.
    assert!(matches!(
        select_remote_permission_decision(false, &opts),
        PermissionDecision::Reject
    ));
}

#[cfg(feature = "acp")]
#[test]
fn worker_sessions_list_filters_cwd_redacts_and_includes_running() {
    let dir = tempfile::tempdir().unwrap();
    let store = HistoryStore::new(dir.path().join("hist"));
    let ws1 = dir.path().join("ws1");
    let ws2 = dir.path().join("ws2");
    std::fs::create_dir_all(&ws1).unwrap();
    std::fs::create_dir_all(&ws2).unwrap();

    store
        .init_session("sess-ws1", "agy", "Agy", &ws1, Some("gemini-4"))
        .unwrap();
    store
        .append_turn(
            "sess-ws1",
            "user",
            "debug token=sk-0123456789abcdef please",
            Some("gemini-4"),
        )
        .unwrap();
    store
        .init_session("sess-ws2", "claude", "Claude", &ws2, None)
        .unwrap();
    store
        .append_turn("sess-ws2", "user", "other workspace", None)
        .unwrap();

    let running = vec![
        RunningSessionInfo {
            task_id: "t-1".to_string(),
            session_id: "sess-ws1".to_string(),
            started_ms: 1_700_000_000_000,
            summary: "running".to_string(),
            backend: "agy".to_string(),
            model: Some("gemini-4".to_string()),
        },
        RunningSessionInfo {
            task_id: "t-2".to_string(),
            session_id: "sess-live-only".to_string(),
            started_ms: 1_700_000_100_000,
            summary: "live prompt with mht_0123456789abcdef secret".to_string(),
            backend: "claude".to_string(),
            model: None,
        },
    ];

    let listed = list_worker_sessions(&store, &ws1, &running, 50).unwrap();
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(
        sessions
            .iter()
            .all(|s| s["session_id"].as_str() != Some("sess-ws2")),
        "other cwd session should be excluded: {sessions:?}"
    );

    let live_only = sessions
        .iter()
        .find(|s| s["session_id"] == "sess-live-only")
        .unwrap();
    assert_eq!(live_only["active_task_id"], "t-2");
    let live_preview = live_only["preview"].as_str().unwrap();
    assert!(!live_preview.contains("mht_0123456789abcdef"));
    assert!(live_preview.contains("[REDACTED]"));

    let hist_row = sessions
        .iter()
        .find(|s| s["session_id"] == "sess-ws1")
        .unwrap();
    assert_eq!(hist_row["active_task_id"], "t-1");
    assert_eq!(hist_row["turn_count"], 1);
    let hist_preview = hist_row["preview"].as_str().unwrap();
    assert!(!hist_preview.contains("sk-0123456789abcdef"));
    assert!(hist_preview.contains("[REDACTED]"));

    // Limit = 1 returns at most 1 item.
    let one = list_worker_sessions(&store, &ws1, &running, 1).unwrap();
    assert_eq!(one["sessions"].as_array().unwrap().len(), 1);
}

#[cfg(feature = "acp")]
#[test]
fn worker_session_history_sanitizes_redacts_budgets_and_enforces_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let store = HistoryStore::new(dir.path().join("hist"));
    let ws1 = dir.path().join("ws1");
    let ws2 = dir.path().join("ws2");
    std::fs::create_dir_all(&ws1).unwrap();
    std::fs::create_dir_all(&ws2).unwrap();

    // Session in ws2 is denied when queried for ws1.
    store
        .init_session("sess-other", "agy", "Agy", &ws2, None)
        .unwrap();
    let err = get_worker_session_history(&store, &ws1, "sess-other", SESSION_HISTORY_MAX_BYTES)
        .unwrap_err();
    assert_eq!(err.0, ERR_DENIED);

    // Invalid session ids are rejected.
    for bad in ["", ".dot", "a..b", "a/b", &"x".repeat(129)] {
        let err =
            get_worker_session_history(&store, &ws1, bad, SESSION_HISTORY_MAX_BYTES).unwrap_err();
        assert_eq!(err.0, ERR_INVALID_PARAMS, "bad id `{bad}`");
    }

    // Session in ws1 with secrets and long text.
    store
        .init_session("sess-ok", "agy", "Agy", &ws1, Some("m1"))
        .unwrap();
    store
        .append_entry(
            "sess-ok",
            &HistoryEntry::Turn {
                role: "user".to_string(),
                text: format!(
                    "Authorization: Bearer secret_tok_999 {}",
                    "z".repeat(SESSION_HISTORY_ENTRY_MAX_CHARS + 200)
                ),
                model: None,
                ts_secs: 10,
            },
        )
        .unwrap();
    store
        .append_entry(
            "sess-ok",
            &HistoryEntry::Tool {
                name: "shell".to_string(),
                summary: "DB_PASSWORD=hunter2 ok".to_string(),
                is_error: false,
                ts_secs: 11,
            },
        )
        .unwrap();
    store
        .append_entry(
            "sess-ok",
            &HistoryEntry::Subagent {
                session_id: "sub-1".to_string(),
                backend: "claude".to_string(),
                model: Some("sonnet".to_string()),
                worker: Some("w1".to_string()),
                task_summary: "check ghp_0123456789abcdef".to_string(),
                status: "done".to_string(),
                ts_secs: 12,
                role: Some("coder".to_string()),
            },
        )
        .unwrap();

    let full =
        get_worker_session_history(&store, &ws1, "sess-ok", SESSION_HISTORY_MAX_BYTES).unwrap();
    assert_eq!(full["truncated"], false);
    assert_eq!(full["total_entries"], 4);
    let entries = full["entries"].as_array().unwrap();
    assert_eq!(entries[0]["kind"], "meta");
    assert!(entries[0].get("cwd").is_none());
    assert_eq!(entries[1]["kind"], "turn");
    let turn_text = entries[1]["text"].as_str().unwrap();
    assert!(!turn_text.contains("secret_tok_999"));
    assert!(turn_text.contains("Bearer [REDACTED]"));
    assert_eq!(turn_text.chars().count(), SESSION_HISTORY_ENTRY_MAX_CHARS);
    assert_eq!(entries[2]["kind"], "tool");
    assert_eq!(entries[2]["summary"], "DB_PASSWORD=[REDACTED] ok");
    assert_eq!(entries[3]["kind"], "subagent");
    assert_eq!(entries[3]["task_summary"], "check [REDACTED]");
    assert!(entries[3].get("worker").is_none());

    // Budget truncation keeps newest entries that fit.
    let one_entry_budget = serde_json::to_vec(&entries[3]).unwrap().len() + 20;
    let budgeted = get_worker_session_history(&store, &ws1, "sess-ok", one_entry_budget).unwrap();
    assert_eq!(budgeted["truncated"], true);
    assert_eq!(budgeted["total_entries"], 4);
    let kept = budgeted["entries"].as_array().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["kind"], "subagent");

    // Oversized history file in worker cwd is refused.
    store
        .init_session("sess-huge", "agy", "Agy", &ws1, None)
        .unwrap();
    let huge_path = store.session_path("sess-huge");
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&huge_path)
        .unwrap();
    f.set_len(SESSION_HISTORY_FILE_MAX_BYTES + 1).unwrap();
    let err = get_worker_session_history(&store, &ws1, "sess-huge", SESSION_HISTORY_MAX_BYTES)
        .unwrap_err();
    assert_eq!(err.0, ERR_INVALID_PARAMS);
    assert!(err.1.contains("history too large"));
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn worker_rpc_sessions_and_execute_resume_validation() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.persist_history = false;
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;

    // Invalid session_id rejected by sessions/history RPC.
    let err = peer
        .request("sessions/history", json!({ "session_id": "../bad" }))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("-32602"));

    // Unknown session returns denied.
    let err = peer
        .request(
            "sessions/history",
            json!({ "session_id": "nonexistent-sess-123" }),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("-32006"));

    // Running task with an active session_id appears in sessions/list.
    let (cancel_tx, _cancel_rx) = watch::channel(false);
    rt.active_tasks.lock().await.insert(
        "t-live".to_string(),
        ActiveTaskEntry {
            cancel_tx,
            started_ms: 1_700_000_500_000,
            summary: "inspect token=mht_0123456789abcdef".to_string(),
            backend: "agy".to_string(),
            model: None,
            session_id: Arc::new(std::sync::Mutex::new(Some("live-sess-1".to_string()))),
            scope: ScopeSet::new(),
        },
    );
    let listed = peer
        .request("sessions/list", json!({ "limit": 10 }))
        .await
        .unwrap();
    let arr = listed["sessions"].as_array().unwrap();
    let row = arr
        .iter()
        .find(|s| s["session_id"] == "live-sess-1")
        .expect("live session listed");
    assert_eq!(row["active_task_id"], "t-live");
    assert!(
        !row["preview"]
            .as_str()
            .unwrap()
            .contains("mht_0123456789abcdef")
    );

    // execute_fleet_task rejects invalid resume_session and missing persist_history.
    let (_ctx, crx) = watch::channel(false);
    let sid_slot = Arc::new(std::sync::Mutex::new(None));
    let bad_params = RunTaskParams {
        task_id: "t-bad".to_string(),
        ticket: "tk".to_string(),
        prompt: "hi".to_string(),
        backend: None,
        model: None,
        reasoning: None,
        timeout_secs: Some(5),
        show_thoughts: false,
        advisor: None,
        resume_session: Some("..".to_string()),
        subdir: None,
        scope_grants: Vec::new(),
        permission: None,
        skills: Vec::new(),
        net_policy: Default::default(),
        podman_policy: Default::default(),
        git_policy: harness_core::net_policy::GitPolicy::Off,
        podman_limits: Default::default(),
        origin: None,
        knowledge_enabled: false,
        bug_report_enabled: false,
        allow_outside_workspace: false,
        confined: false,
    };
    let (sr, err_msg) =
        execute_fleet_task(&rt, bad_params, crx, Arc::clone(&sid_slot), &mut None).await;
    assert!(sr.is_none());
    assert!(err_msg.unwrap().contains("invalid resume_session id"));

    let (_ctx2, crx2) = watch::channel(false);
    let no_hist_params = RunTaskParams {
        task_id: "t-nohist".to_string(),
        ticket: "tk".to_string(),
        prompt: "hi".to_string(),
        backend: None,
        model: None,
        reasoning: None,
        timeout_secs: Some(5),
        show_thoughts: false,
        advisor: None,
        resume_session: Some("valid-sess-1".to_string()),
        subdir: None,
        scope_grants: Vec::new(),
        permission: None,
        skills: Vec::new(),
        net_policy: Default::default(),
        podman_policy: Default::default(),
        git_policy: harness_core::net_policy::GitPolicy::Off,
        podman_limits: Default::default(),
        origin: None,
        knowledge_enabled: false,
        bug_report_enabled: false,
        allow_outside_workspace: false,
        confined: false,
    };
    let (sr, err_msg) = execute_fleet_task(&rt, no_hist_params, crx2, sid_slot, &mut None).await;
    assert!(sr.is_none());
    assert!(err_msg.unwrap().contains("persist_history"));

    task.abort();
}

#[cfg(feature = "acp")]
#[test]
fn task_scope_carries_net_and_podman_policy() {
    use harness_core::net_policy::{
        GitPolicy, NetGrant, NetMode, NetPolicy, PodmanLimits, PodmanPolicy,
    };

    let mut params: RunTaskParams = serde_json::from_value(json!({
        "task_id": "t-net",
        "ticket": "tk",
        "prompt": "hi",
    }))
    .expect("minimal params");
    let scope = build_task_scope(&params);
    assert_eq!(scope.net_policy(), NetPolicy::Off);
    assert_eq!(scope.podman_policy(), PodmanPolicy::Off);
    assert_eq!(scope.git_policy(), GitPolicy::Off);

    params.net_policy = NetPolicy::Ask;
    params.podman_policy = PodmanPolicy::On;
    params.git_policy = GitPolicy::On;
    params.podman_limits = PodmanLimits {
        max_memory_mb: u32::MAX,
        max_pids: 64,
        ..Default::default()
    };
    let scope = build_task_scope(&params);
    assert_eq!(scope.net_policy(), NetPolicy::Ask);
    assert_eq!(scope.podman_policy(), PodmanPolicy::On);
    assert_eq!(scope.git_policy(), GitPolicy::On);
    assert_eq!(scope.podman_limits().max_pids, 64);
    assert_eq!(scope.podman_limits(), params.podman_limits.clamped());

    // The net session is bound to the task id: only its grant opens the network.
    assert_eq!(scope.current_net().0, NetMode::None);
    scope
        .grant_net(NetGrant {
            project_id: "p".into(),
            session_id: "t-net".into(),
            expires_at: Instant::now() + Duration::from_secs(60),
            approved_by: "admin".into(),
            request_id: [1; 16],
        })
        .expect("grant under ask");
    assert_eq!(scope.current_net().0, NetMode::UserNet);
}

#[tokio::test]
async fn files_list_stat_read_and_security_gates() {
    let base = tempfile::tempdir().unwrap();
    let ws = base.path().join("ws");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws.join("a.txt"), "alpha").unwrap();
    std::fs::write(ws.join("sub/b.bin"), vec![42u8; 300_000]).unwrap();
    std::fs::write(outside.join("secret.txt"), "topsecret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("escape_link")).unwrap();

    let cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
    let (peer, task) = spawn_test_runtime(cfg).await;

    // List root: dirs first, then files/symlinks by name.
    let root_list = peer
        .request("files/list", json!({ "path": "" }))
        .await
        .unwrap();
    assert_eq!(root_list["path"], "");
    assert_eq!(root_list["truncated"], false);
    let entries = root_list["entries"].as_array().unwrap();
    assert_eq!(entries[0]["name"], "sub");
    assert_eq!(entries[0]["kind"], "dir");
    assert_eq!(entries[1]["name"], "a.txt");
    assert_eq!(entries[1]["kind"], "file");
    assert_eq!(entries[1]["size"], 5);
    #[cfg(unix)]
    {
        assert_eq!(entries[2]["name"], "escape_link");
        assert_eq!(entries[2]["kind"], "symlink");
    }

    // List subdir.
    let sub_list = peer
        .request("files/list", json!({ "path": "sub" }))
        .await
        .unwrap();
    assert_eq!(sub_list["path"], "sub");
    assert_eq!(sub_list["entries"][0]["name"], "b.bin");

    // `..` escape denied.
    let err = peer
        .request("files/list", json!({ "path": "../outside" }))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("escapes workspace root"));

    // Symlink pointing outside denied for stat and read.
    #[cfg(unix)]
    {
        let err = peer
            .request(
                "files/read",
                json!({ "path": "escape_link", "offset": 0, "len": 64 }),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("escapes workspace root"));
    }

    // Stat file sha256 matches, and dir stat has no sha256.
    let st = peer
        .request("files/stat", json!({ "path": "sub/b.bin" }))
        .await
        .unwrap();
    assert_eq!(st["kind"], "file");
    assert_eq!(st["size"], 300_000);
    let expected_sha = digest_hex(&ring::digest::digest(
        &ring::digest::SHA256,
        &vec![42u8; 300_000],
    ));
    assert_eq!(st["sha256"], expected_sha);

    let dir_st = peer
        .request("files/stat", json!({ "path": "sub" }))
        .await
        .unwrap();
    assert_eq!(dir_st["kind"], "dir");
    assert!(dir_st.get("sha256").is_none());

    // Chunked read reassembles original bytes and reports eof.
    let mut assembled = Vec::new();
    let mut offset = 0u64;
    loop {
        let chunk = peer
            .request(
                "files/read",
                json!({ "path": "sub/b.bin", "offset": offset, "len": FILE_CHUNK_BYTES }),
            )
            .await
            .unwrap();
        let data = b64_decode(chunk["b64"].as_str().unwrap()).unwrap();
        assembled.extend_from_slice(&data);
        offset += data.len() as u64;
        if chunk["eof"].as_bool().unwrap() {
            break;
        }
    }
    assert_eq!(assembled, vec![42u8; 300_000]);

    task.abort();

    // allow_tools without `read` denies files/read and files/stat.
    let mut no_read_cfg = test_worker_config(ws, PermissionMode::AutoRead);
    no_read_cfg.allow_tools = Some(vec!["ls".to_string()]);
    let (peer2, task2) = spawn_test_runtime(no_read_cfg).await;
    assert!(
        peer2
            .request("files/list", json!({ "path": "" }))
            .await
            .is_ok()
    );
    let err = peer2
        .request(
            "files/read",
            json!({ "path": "a.txt", "offset": 0, "len": 16 }),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("disabled"));
    let err_stat = peer2
        .request("files/stat", json!({ "path": "a.txt" }))
        .await
        .unwrap_err();
    assert!(format!("{err_stat:#}").contains("disabled"));
    task2.abort();
}

#[tokio::test]
async fn files_write_opt_in_checksum_overwrite_and_offset_checks() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().to_path_buf();

    // Disabled by default.
    let (peer_dis, task_dis) =
        spawn_test_runtime(test_worker_config(ws.clone(), PermissionMode::AutoAll)).await;
    let err = peer_dis
        .request(
            "files/write",
            json!({
                "upload_id": "u1",
                "path": "x.txt",
                "offset": 0,
                "b64": b64_encode(b"hi"),
                "final_chunk": true,
                "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hi")),
            }),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("--allow-remote-upload"));
    task_dis.abort();

    // Enabled worker.
    let mut cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
    cfg.allow_remote_upload = true;
    let (peer, task) = spawn_test_runtime(cfg).await;

    // Happy path: multi-chunk upload with checksum.
    let part1 = b"hello ";
    let part2 = b"world!";
    let full = b"hello world!";
    let sha = digest_hex(&ring::digest::digest(&ring::digest::SHA256, full));
    let r1 = peer
        .request(
            "files/write",
            json!({
                "upload_id": "up_ok",
                "path": "greeting.txt",
                "offset": 0,
                "b64": b64_encode(part1),
                "final_chunk": false,
                "overwrite": false,
            }),
        )
        .await
        .unwrap();
    assert_eq!(r1["ok"], true);
    let r2 = peer
        .request(
            "files/write",
            json!({
                "upload_id": "up_ok",
                "path": "greeting.txt",
                "offset": part1.len() as u64,
                "b64": b64_encode(part2),
                "final_chunk": true,
                "sha256": sha,
                "total_size": full.len() as u64,
                "overwrite": false,
            }),
        )
        .await
        .unwrap();
    assert_eq!(r2["path"], "greeting.txt");
    assert_eq!(r2["size"], full.len() as u64);
    assert_eq!(r2["sha256"], sha);
    assert_eq!(std::fs::read(ws.join("greeting.txt")).unwrap(), full);

    // overwrite=false refuses existing target.
    let err = peer
        .request(
            "files/write",
            json!({
                "upload_id": "up_exists",
                "path": "greeting.txt",
                "offset": 0,
                "b64": b64_encode(b"new"),
                "final_chunk": true,
                "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"new")),
                "overwrite": false,
            }),
        )
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("target exists"), "{msg}");
    assert!(
        msg.contains("-32009"),
        "target-exists must use ERR_TARGET_EXISTS: {msg}"
    );

    // Checksum mismatch deletes temp file and creates no target file.
    let err = peer
        .request(
            "files/write",
            json!({
                "upload_id": "up_badsha",
                "path": "bad.txt",
                "offset": 0,
                "b64": b64_encode(b"payload"),
                "final_chunk": true,
                "sha256": "0".repeat(64),
                "overwrite": false,
            }),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("checksum mismatch"));
    assert!(!ws.join("bad.txt").exists());
    assert!(!ws.join(".bad.txt.mh-upload-up_badsha").exists());

    // Wrong offset rejected and aborts upload.
    peer.request(
        "files/write",
        json!({
            "upload_id": "up_off",
            "path": "off.txt",
            "offset": 0,
            "b64": b64_encode(b"abc"),
            "final_chunk": false,
        }),
    )
    .await
    .unwrap();
    assert!(ws.join(".off.txt.mh-upload-up_off").exists());
    let err = peer
        .request(
            "files/write",
            json!({
                "upload_id": "up_off",
                "path": "off.txt",
                "offset": 99,
                "b64": b64_encode(b"def"),
                "final_chunk": true,
                "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"abcdef")),
            }),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("unexpected offset"));
    assert!(!ws.join("off.txt").exists());
    assert!(!ws.join(".off.txt.mh-upload-up_off").exists());

    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn files_write_mkdir_mode_preserve_and_target_exists_code() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().to_path_buf();
    let mut cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
    cfg.allow_remote_upload = true;
    let (peer, task) = spawn_test_runtime(cfg).await;

    let upload = |path: &'static str,
                  upload_id: &'static str,
                  data: &'static [u8],
                  overwrite: bool,
                  mkdir: bool,
                  mode: Option<u32>| {
        let sha = digest_hex(&ring::digest::digest(&ring::digest::SHA256, data));
        let peer = peer.clone();
        async move {
            let mut params = json!({
                "upload_id": upload_id,
                "path": path,
                "offset": 0,
                "b64": b64_encode(data),
                "final_chunk": true,
                "sha256": sha,
                "total_size": data.len() as u64,
                "overwrite": overwrite,
                "mkdir": mkdir,
            });
            if let Some(mode) = mode {
                params["mode"] = json!(mode);
            }
            peer.request("files/write", params).await
        }
    };

    // --mkdir creates missing parent directories inside the workspace.
    let target = ws.join("nested/deep/new.txt");
    upload(
        "nested/deep/new.txt",
        "up_mkdir",
        b"nested",
        false,
        true,
        Some(0o640),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"nested");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );

    // Existing target without --overwrite uses the dedicated target-exists code.
    let err = upload(
        "nested/deep/new.txt",
        "up_exists2",
        b"replacement",
        false,
        true,
        None,
    )
    .await
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("-32009"), "{msg}");
    assert!(msg.contains("target exists"), "{msg}");

    // Overwriting without --mode preserves the existing file's permissions.
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o604)).unwrap();
    upload(
        "nested/deep/new.txt",
        "up_preserve",
        b"preserved",
        true,
        true,
        None,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"preserved");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o604
    );

    // An explicit --mode overrides the existing permissions.
    upload(
        "nested/deep/new.txt",
        "up_mode",
        b"explicit",
        true,
        true,
        Some(0o600),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600
    );

    task.abort();
}

async fn spawn_test_runtime_with_peer_requests(
    cfg: WorkerConfig,
) -> (
    RpcClient,
    mpsc::UnboundedReceiver<IncomingRequest>,
    tokio::task::JoinHandle<()>,
    Arc<WorkerRuntime>,
) {
    let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
    let (worker_stream, peer_stream) = tokio::io::duplex(64 * 1024);
    let (w_read, w_write) = tokio::io::split(worker_stream);
    let (p_read, p_write) = tokio::io::split(peer_stream);
    let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
        RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
    let (peer_rpc, peer_req_rx, _peer_notif_rx) =
        RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
    let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
    let rt_out = Arc::clone(&rt);
    let loop_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                maybe_req = worker_req_rx.recv() => {
                    let Some(req) = maybe_req else { break; };
                    let r = Arc::clone(&rt);
                    tokio::spawn(async move { r.handle_request(req).await });
                }
                maybe_notif = worker_notif_rx.recv() => {
                    let Some(notif) = maybe_notif else { break; };
                    rt.handle_notification(notif).await;
                }
            }
        }
    });
    (peer_rpc, peer_req_rx, loop_task, rt_out)
}

#[tokio::test]
async fn configure_rejects_unmanaged_and_enforces_permission_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    assert!(!cfg.managed);
    let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;
    let err = peer
        .request("worker/configure", json!({ "permission": "ask" }))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("not managed"), "{err:#}");
    task.abort();

    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.managed = true;
    cfg.max_permission = PermissionMode::AutoRead;
    cfg.managed_config_file = Some(dir.path().join("worker-managed.json"));
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
    let err = peer
        .request("worker/configure", json!({ "permission": "auto-all" }))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("exceeds"), "{err:#}");
    assert_eq!(rt.permission_mode().await, PermissionMode::AutoRead);
    // A change at/below the ceiling is accepted.
    let res = peer
        .request(
            "worker/configure",
            json!({ "permission": "auto-read", "max_tasks": 2 }),
        )
        .await
        .unwrap();
    assert_eq!(res["permission"], "auto-read");
    assert_eq!(res["max_tasks"], 2);
    task.abort();
}

#[tokio::test]
async fn configure_persists_runtime_settings_with_0600() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("state").join("worker-managed.json");
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.managed = true;
    cfg.max_permission = PermissionMode::AutoAll;
    cfg.managed_config_file = Some(config_path.clone());
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
    let res = peer
        .request(
            "worker/configure",
            json!({
                "permission": "ask",
                "allow_remote_shell": true,
                "allow_remote_upload": true,
                "allow_remote_control": true,
                "max_tasks": 3,
                "tags": ["ci", "edge"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(res["permission"], "ask");
    assert_eq!(res["max_permission"], "auto-all");
    assert_eq!(res["tags"], json!(["ci", "edge"]));
    assert_eq!(rt.permission_mode().await, PermissionMode::Ask);
    let settings = rt.settings_snapshot();
    assert!(settings.allow_remote_shell && settings.allow_remote_upload);
    assert_eq!(settings.max_tasks, 3);

    let persisted = load_managed_settings(&config_path).unwrap().unwrap();
    assert_eq!(persisted.permission, PermissionMode::Ask);
    assert_eq!(persisted.tags, vec!["ci", "edge"]);
    assert_eq!(persisted.max_tasks, 3);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&config_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    task.abort();
}

#[tokio::test]
async fn ask_mode_exec_routes_to_remote_approval() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::Ask);
    cfg.approval_timeout_secs = crate::fleet::proto::APPROVAL_MIN_TIMEOUT_SECS;
    let (peer, mut peer_rx, task, _rt) = spawn_test_runtime_with_peer_requests(cfg).await;
    let approvals = tokio::spawn(async move {
        while let Some(req) = peer_rx.recv().await {
            if req.method == "fleet/permission_request" {
                let task_id = req.params["task_id"].as_str().unwrap_or_default();
                assert!(task_id.starts_with("exec:"), "{task_id}");
                assert_eq!(req.params["kind"], "exec");
                let _ = req
                    .responder
                    .ok(json!({ "decision": "allow", "approval_id": "ap-test" }))
                    .await;
                return;
            }
        }
    });
    let res = peer
        .request(
            "fleet/exec_stream",
            json!({ "exec_id": "e-ask", "command": "echo approved" }),
        )
        .await
        .unwrap();
    assert_eq!(res["status"], "ok");
    tokio::time::timeout(Duration::from_secs(2), approvals)
        .await
        .unwrap()
        .unwrap();
    task.abort();
}

#[tokio::test]
async fn exec_approval_times_out_to_deny() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::Ask);
    let (_peer, mut peer_rx, task, rt) = spawn_test_runtime_with_peer_requests(cfg).await;
    let transport_timeout = Duration::from_millis(200);
    let started = tokio::time::Instant::now();
    // The request is received and held unanswered, so only the timeout can resolve it.
    let (approved, req) = tokio::join!(
        WorkerRuntime::request_remote_exec_approval_with_timeout(
            &rt.rpc,
            "exec:timeout".to_string(),
            "exec: sleep".to_string(),
            "sleep 1".to_string(),
            crate::fleet::proto::APPROVAL_MIN_TIMEOUT_SECS,
            transport_timeout,
        ),
        tokio::time::timeout(Duration::from_secs(2), peer_rx.recv()),
    );
    let req = req
        .expect("approval request must arrive")
        .expect("peer channel open");
    assert_eq!(req.method, "fleet/permission_request");
    assert_eq!(req.params["task_id"], "exec:timeout");
    assert_eq!(req.params["kind"], "exec");
    assert!(!approved, "approval must default to deny on timeout");
    assert!(
        started.elapsed() >= transport_timeout,
        "denied before the deadline: {:?}",
        started.elapsed()
    );
    drop(req);
    task.abort();
}

#[tokio::test]
async fn tool_call_exec_uses_server_exec_id_and_falls_back_when_absent() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::Ask);
    cfg.approval_timeout_secs = crate::fleet::proto::APPROVAL_MIN_TIMEOUT_SECS;
    let (peer, mut peer_rx, task, _rt) = spawn_test_runtime_with_peer_requests(cfg).await;

    let seen_task_ids: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let seen_ref = Arc::clone(&seen_task_ids);
    let approvals = tokio::spawn(async move {
        let mut count = 0usize;
        while let Some(req) = peer_rx.recv().await {
            if req.method == "fleet/permission_request" {
                let task_id = req.params["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                seen_ref.lock().unwrap().push(task_id);
                let _ = req
                    .responder
                    .ok(json!({ "decision": "allow", "approval_id": format!("ap-{count}") }))
                    .await;
                count += 1;
                if count == 2 {
                    return;
                }
            }
        }
    });

    let res_with_id = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "shell",
                "arguments": { "command": "echo bound" },
                "exec_id": "srv-exec-42",
            }),
        )
        .await
        .unwrap();
    assert_eq!(res_with_id["isError"], false, "{res_with_id}");

    let res_without_id = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "shell",
                "arguments": { "command": "echo legacy" },
            }),
        )
        .await
        .unwrap();
    assert_eq!(res_without_id["isError"], false, "{res_without_id}");

    tokio::time::timeout(Duration::from_secs(2), approvals)
        .await
        .unwrap()
        .unwrap();

    let ids = seen_task_ids.lock().unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], "exec:srv-exec-42");
    assert!(
        ids[1].starts_with("exec:tool-") && ids[1].len() > "exec:tool-".len(),
        "expected fallback exec:tool-<hex>, got {}",
        ids[1]
    );
    task.abort();
}

fn private_write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    set_private_mode(path).unwrap();
}

/// Workspace + out-of-workspace policy state; permissive U3 flags so only the policy gates.
fn policy_config(policy: &str) -> (tempfile::TempDir, tempfile::TempDir, WorkerConfig, PathBuf) {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let root = work.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("pub")).unwrap();
    std::fs::write(root.join("pub/a.txt"), "hello").unwrap();
    std::fs::write(root.join("pub/secret.txt"), "s3cret").unwrap();
    std::fs::write(root.join("other.txt"), "other").unwrap();
    let policy_path = state.path().join("policy.toml");
    private_write(
        &policy_path,
        &policy.replace("ROOT", root.to_str().unwrap()),
    );
    let mut cfg = test_worker_config(root.clone(), PermissionMode::AutoAll);
    cfg.allow_remote_upload = true;
    cfg.allow_remote_shell = true;
    cfg.policy_file = Some(policy_path);
    cfg.audit_log_file = Some(state.path().join("audit.jsonl"));
    cfg.identity_file = Some(state.path().join("identity.json"));
    (work, state, cfg, root)
}

const BASE_POLICY: &str = r#"
serial = 1
max_lease_ttl_secs = 60
[paths]
read = ["ROOT/pub", "ROOT/pub/**"]
write = ["ROOT/pub/**"]
deny = ["**/secret.txt"]
[actions.greet]
capability = "demo.greet"
argv = ["/usr/bin/printf", "%s", "{who}"]
params.who = { type = "string" }
[actions.guarded]
capability = "demo.guarded"
argv = ["/usr/bin/true"]
"#;

fn test_lease(id: &str, task: &str, capability: &str) -> Value {
    let now = now_ms() / 1000;
    json!({
        "lease_id": id, "task_id": task, "principal": "user:alice",
        "worker_id": "test-worker", "capability": capability,
        "issued_at": now, "expires_at": now + 600,
    })
}

async fn rpc_err(peer: &RpcClient, method: &str, params: Value) -> String {
    match peer.request(method, params).await {
        Ok(v) => panic!("{method} unexpectedly succeeded: {v}"),
        Err(err) => format!("{err:#}"),
    }
}

fn scoped_read(project_root: &str, path: &str) -> Value {
    json!({
        "name": "read",
        "arguments": { "path": path },
        "exec_id": "scoped-read",
        "project_root": project_root,
    })
}

#[tokio::test]
async fn scoped_tool_confines_reads_and_inherits_secret_policy() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("project")).unwrap();
    std::fs::create_dir(root.join(".mini_harness")).unwrap();
    std::fs::write(
        root.join(".mini_harness/secrets.json"),
        r#"{"deny":["project/custom.txt"]}"#,
    )
    .unwrap();
    std::fs::create_dir(root.join("project/.mini_harness")).unwrap();
    std::fs::write(
        root.join("project/.mini_harness/secrets.json"),
        r#"{"deny":["child-only.txt"]}"#,
    )
    .unwrap();
    std::fs::write(root.join("file.txt"), "worker-root sentinel").unwrap();
    let token = "mht_scopedToolRedactionSentinel123456789";
    std::fs::write(
        root.join("project/file.txt"),
        format!("project sentinel\n{token}"),
    )
    .unwrap();
    for name in ["custom.txt", "child-only.txt", ".env"] {
        std::fs::write(root.join("project").join(name), "secret sentinel").unwrap();
    }

    let outside = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.path(), root.join("outside-project")).unwrap();
        symlink(root.join("project"), root.join("aliased-project")).unwrap();
        symlink(root.join("file.txt"), root.join("project/escape.txt")).unwrap();
    }

    let mut cfg = test_worker_config(root.clone(), PermissionMode::AutoRead);
    cfg.allow_outside_workspace = true;
    let (peer, task) = spawn_test_runtime(cfg).await;
    let request = scoped_read("project", "file.txt");
    let preflight = peer
        .request(METHOD_TOOL_PREFLIGHT_V1, request.clone())
        .await
        .unwrap();
    assert_eq!(preflight, json!({"output": "", "isError": false}));
    let result = peer.request(METHOD_TOOL_CALL_V1, request).await.unwrap();
    assert_eq!(result["isError"], false, "{result}");
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("project sentinel"));
    assert!(!output.contains("worker-root sentinel"));
    assert!(!output.contains(token));
    assert!(output.contains("[REDACTED]"));

    for (request, expected) in [
        (scoped_read("project", "custom.txt"), "secret file"),
        (scoped_read("project", "child-only.txt"), "secret file"),
        (scoped_read("project", ".env"), "secret file"),
        (
            scoped_read("project", "../file.txt"),
            "escapes workspace root",
        ),
        (
            scoped_read("project", root.join("file.txt").to_str().unwrap()),
            "escapes workspace root",
        ),
        (
            scoped_read("project/../project", "file.txt"),
            "relative path",
        ),
        (
            scoped_read(root.to_str().unwrap(), "file.txt"),
            "relative path",
        ),
        (scoped_read("project", "."), "regular file"),
    ] {
        for method in [METHOD_TOOL_PREFLIGHT_V1, METHOD_TOOL_CALL_V1] {
            let result = peer.request(method, request.clone()).await.unwrap();
            assert_eq!(result["isError"], true, "{result}");
            assert!(
                result["output"].as_str().unwrap().contains(expected),
                "{result}"
            );
        }
    }

    #[cfg(unix)]
    for (request, expected) in [
        (scoped_read("outside-project", "file.txt"), "escapes"),
        (scoped_read("project", "escape.txt"), "escapes"),
        (
            scoped_read("aliased-project", "file.txt"),
            "different directory",
        ),
    ] {
        let result = peer.request(METHOD_TOOL_CALL_V1, request).await.unwrap();
        assert_eq!(result["isError"], true, "{result}");
        assert!(
            result["output"].as_str().unwrap().contains(expected),
            "{result}"
        );
    }
    drop(outside);
    task.abort();
}

#[tokio::test]
async fn scoped_tool_rejects_invalid_frames_and_respects_allowlist() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("file.txt"), "sample").unwrap();
    let mut cfg = test_worker_config(work.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.allow_tools = Some(vec!["ls".into()]);
    let (peer, task) = spawn_test_runtime(cfg).await;
    let base = scoped_read(".", "file.txt");
    assert_scoped_denied_both(&peer, &base, "tool 'read' is disabled on this worker").await;
    // Control: the allowed tool passes the same gate.
    let allowed = scoped_tool_request("ls", ".", json!({}));
    let preflight = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &allowed).await;
    assert_eq!(preflight, json!({"output": "", "isError": false}));
    let listed = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &allowed).await;
    assert!(scoped_output(&listed).contains("file.txt"), "{listed}");

    for name in [
        "worker_read",
        "worker_ls",
        "worker_search",
        "worker_edit",
        "worker_shell",
        "subagent",
        "fleet",
        "unknown",
    ] {
        let mut invalid = base.clone();
        invalid["name"] = json!(name);
        let result = peer.request(METHOD_TOOL_CALL_V1, invalid).await.unwrap();
        assert_eq!(result["isError"], true, "{result}");
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("canonical remote workspace tool"),
            "{result}"
        );
    }
    let mut extra = base;
    extra["scope_grants"] = json!([]);
    let result = peer.request(METHOD_TOOL_PREFLIGHT_V1, extra).await.unwrap();
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["output"].as_str().unwrap().contains("unknown field"),
        "{result}"
    );
    task.abort();
}

#[tokio::test]
async fn scoped_tool_preflight_preserves_exact_lease_and_execution_spends_one_use() {
    let (_work, state, cfg, _root) = policy_config(BASE_POLICY);
    let (peer, task) = spawn_test_runtime(cfg).await;
    let mut lease = test_lease("r1", "t1", "files.read");
    lease["max_uses"] = json!(1);
    peer.request("worker/lease_grant", lease).await.unwrap();
    peer.request("worker/lease_grant", test_lease("r2", "t2", "files.read"))
        .await
        .unwrap();

    let mut request = scoped_read("pub", "a.txt");
    let result = peer
        .request(METHOD_TOOL_CALL_V1, request.clone())
        .await
        .unwrap();
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("exact lease reference")
    );

    request["lease"] = json!({"task_id": "t2", "principal": "user:alice", "lease_id": "r1"});
    let result = peer
        .request(METHOD_TOOL_PREFLIGHT_V1, request.clone())
        .await
        .unwrap();
    assert_scoped_denied(&result, "no active lease for `files.read`");

    request["lease"]["task_id"] = json!("t1");
    let mut denied_path = request.clone();
    denied_path["arguments"]["path"] = json!("secret.txt");
    let result = peer
        .request(METHOD_TOOL_CALL_V1, denied_path)
        .await
        .unwrap();
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["output"].as_str().unwrap().contains("local policy"),
        "{result}"
    );

    for _ in 0..2 {
        let result = peer
            .request(METHOD_TOOL_PREFLIGHT_V1, request.clone())
            .await
            .unwrap();
        assert_eq!(result, json!({"output": "", "isError": false}));
    }
    let mut second = request.clone();
    second["exec_id"] = json!("scoped-read-2");
    let (first, second) = tokio::join!(
        peer.request(METHOD_TOOL_CALL_V1, request.clone()),
        peer.request(METHOD_TOOL_CALL_V1, second),
    );
    let results = [first.unwrap(), second.unwrap()];
    assert_eq!(
        results
            .iter()
            .filter(|result| result["isError"] == false)
            .count(),
        1
    );
    for result in &results {
        if result["isError"] == false {
            assert!(scoped_output(result).contains("hello"), "{result}");
        } else {
            assert_scoped_denied(result, "no active lease for `files.read`");
        }
    }

    let exhausted = peer
        .request(METHOD_TOOL_PREFLIGHT_V1, request.clone())
        .await
        .unwrap();
    assert_scoped_denied(&exhausted, "no active lease for `files.read`");
    request["lease"] = json!({"task_id": "t2", "principal": "user:alice", "lease_id": "r2"});
    // r2 is usable until it is revoked.
    let live = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &request).await;
    assert_eq!(live, json!({"output": "", "isError": false}));
    peer.request("worker/lease_revoke", json!({"lease_id": "r2"}))
        .await
        .unwrap();
    let revoked = peer.request(METHOD_TOOL_CALL_V1, request).await.unwrap();
    assert_scoped_denied(&revoked, "no active lease for `files.read`");
    let audit = std::fs::read_to_string(state.path().join("audit.jsonl")).unwrap();
    assert_eq!(audit.matches("\"lease_used\"").count(), 1);
    task.abort();
}

#[tokio::test]
async fn scoped_tool_rechecks_lease_after_approval() {
    let (_work, _state, mut cfg, _root) = policy_config(BASE_POLICY);
    cfg.permission = PermissionMode::Ask;
    let (peer, mut requests, task, _rt) = spawn_test_runtime_with_peer_requests(cfg).await;
    peer.request("worker/lease_grant", test_lease("r1", "t1", "files.read"))
        .await
        .unwrap();
    let mut request = scoped_read("pub", "a.txt");
    request["lease"] = json!({"task_id": "t1", "principal": "user:alice", "lease_id": "r1"});
    let result = peer
        .request(METHOD_TOOL_PREFLIGHT_V1, request.clone())
        .await
        .unwrap();
    assert_eq!(result["isError"], false, "{result}");
    assert!(requests.try_recv().is_err());

    let call = {
        let peer = peer.clone();
        tokio::spawn(async move { peer.request(METHOD_TOOL_CALL_V1, request).await.unwrap() })
    };
    let approval = tokio::time::timeout(Duration::from_secs(2), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(approval.method, "fleet/permission_request");
    assert_eq!(approval.params["task_id"], "exec:scoped-read");
    peer.request("worker/lease_revoke", json!({"lease_id": "r1"}))
        .await
        .unwrap();
    approval
        .responder
        .ok(json!({"decision": "allow"}))
        .await
        .unwrap();
    let result = call.await.unwrap();
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("no active lease"),
        "{result}"
    );
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn scoped_tool_rejects_project_replacement_during_approval() {
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("file.txt"), "original file").unwrap();
    let cfg = test_worker_config(work.path().to_path_buf(), PermissionMode::Ask);
    let (peer, mut requests, task, _rt) = spawn_test_runtime_with_peer_requests(cfg).await;
    let call = tokio::spawn(async move {
        peer.request(METHOD_TOOL_CALL_V1, scoped_read("project", "file.txt"))
            .await
            .unwrap()
    });
    let approval = tokio::time::timeout(Duration::from_secs(2), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(approval.method, "fleet/permission_request");
    std::fs::rename(&project, work.path().join("original")).unwrap();
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("file.txt"), "replaced file").unwrap();
    approval
        .responder
        .ok(json!({"decision": "allow"}))
        .await
        .unwrap();
    let result = call.await.unwrap();
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("project root changed"),
        "{result}"
    );
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn scoped_tool_rejects_shell_target_replacement_during_approval() {
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let subdir = project.join("sub");
    std::fs::create_dir_all(&subdir).unwrap();
    let cfg = test_worker_config(work.path().to_path_buf(), PermissionMode::Ask);
    let (peer, mut requests, task, _rt) = spawn_test_runtime_with_peer_requests(cfg).await;
    let call = tokio::spawn(async move {
        peer.request(
            METHOD_TOOL_CALL_V1,
            scoped_tool_request(
                "shell",
                "project",
                json!({ "command": "pwd", "cwd": "sub" }),
            ),
        )
        .await
        .unwrap()
    });
    let approval = tokio::time::timeout(Duration::from_secs(2), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(approval.method, "fleet/permission_request");
    std::fs::rename(&subdir, project.join("original-sub")).unwrap();
    std::fs::create_dir(&subdir).unwrap();
    approval
        .responder
        .ok(json!({"decision": "allow"}))
        .await
        .unwrap();
    let result = call.await.unwrap();
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("tool target changed"),
        "{result}"
    );
    task.abort();
}

fn scoped_tool_request(name: &str, project_root: &str, arguments: Value) -> Value {
    json!({
        "name": name,
        "arguments": arguments,
        "exec_id": format!("scoped-{name}"),
        "project_root": project_root,
    })
}

fn scoped_lease_ref(task: &str, lease: &str) -> Value {
    json!({"task_id": task, "principal": "user:alice", "lease_id": lease})
}

async fn scoped_tool_result(peer: &RpcClient, method: &str, request: &Value) -> Value {
    peer.request(method, request.clone()).await.unwrap()
}

fn scoped_output(result: &Value) -> &str {
    assert_eq!(result["isError"], false, "{result}");
    result["output"].as_str().unwrap()
}

fn assert_scoped_denied(result: &Value, expected: &str) {
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["output"].as_str().unwrap().contains(expected),
        "expected `{expected}` in {result}"
    );
}

/// Preflight and execution must both reject the request with the same reason.
async fn assert_scoped_denied_both(peer: &RpcClient, request: &Value, expected: &str) {
    for method in [METHOD_TOOL_PREFLIGHT_V1, METHOD_TOOL_CALL_V1] {
        let result = scoped_tool_result(peer, method, request).await;
        assert_scoped_denied(&result, expected);
    }
}

const SCOPED_OPEN_FILES_POLICY: &str = r#"
serial = 1
max_lease_ttl_secs = 60
allow_free_files = true
require_lease = []
"#;

const SCOPED_SHELL_POLICY: &str = r#"
serial = 1
max_lease_ttl_secs = 60
allow_free_exec = true
require_lease = ["shell"]
"#;

#[tokio::test]
async fn scoped_ls_and_search_run_in_read_modes_and_skip_secret_files() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("project/sub")).unwrap();
    std::fs::write(root.join("project/a.txt"), "needle-from-a\n").unwrap();
    std::fs::write(root.join("project/sub/b.txt"), "plain\n").unwrap();
    std::fs::write(root.join("project/.env"), "needle-from-env\n").unwrap();
    std::fs::write(root.join("outside.txt"), "needle-outside\n").unwrap();

    for mode in [PermissionMode::AutoRead, PermissionMode::Plan] {
        let (peer, task) = spawn_test_runtime(test_worker_config(root.clone(), mode)).await;

        let ls = scoped_tool_request("ls", "project", json!({}));
        let preflight = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &ls).await;
        assert_eq!(preflight, json!({"output": "", "isError": false}));
        let result = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &ls).await;
        let output = scoped_output(&result);
        assert!(
            output.contains("a.txt") && output.contains("sub"),
            "{output}"
        );
        // Listings carry names and sizes only, never file contents or paths outside the project.
        assert!(!output.contains("needle-from-a"), "{output}");
        assert!(!output.contains("outside.txt"), "{output}");

        // An empty or blank `path` behaves like `.`.
        for path in ["", "  ", "."] {
            let request = scoped_tool_request("ls", "project", json!({ "path": path }));
            for method in [METHOD_TOOL_PREFLIGHT_V1, METHOD_TOOL_CALL_V1] {
                let result = scoped_tool_result(&peer, method, &request).await;
                assert_eq!(result["isError"], false, "{path:?}: {result}");
            }
            let result = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &request).await;
            assert!(
                scoped_output(&result).contains("a.txt"),
                "{path:?}: {result}"
            );
        }

        // Traverse accepts a single file as well as a directory.
        let file = scoped_tool_request("ls", "project", json!({ "path": "a.txt" }));
        let result = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &file).await;
        assert!(scoped_output(&result).contains("a.txt"), "{result}");
        let sub = scoped_tool_request("ls", "project", json!({ "path": "sub" }));
        let result = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &sub).await;
        assert!(scoped_output(&result).contains("b.txt"), "{result}");

        let search = scoped_tool_request(
            "search",
            "project",
            json!({ "query": "needle", "respect_ignore": false }),
        );
        let preflight = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &search).await;
        assert_eq!(preflight, json!({"output": "", "isError": false}));
        let result = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &search).await;
        let output = scoped_output(&result);
        assert!(output.contains("a.txt"), "{output}");
        assert!(!output.contains("needle-from-env"), "{output}");
        assert!(!output.contains(".env"), "{output}");
        assert!(!output.contains("outside.txt"), "{output}");

        for (name, path, expected) in [
            ("ls", ".env", "secret file"),
            ("search", ".env", "secret file"),
            ("ls", "../outside.txt", "escapes workspace root"),
            ("search", "../outside.txt", "escapes workspace root"),
        ] {
            let arguments = if name == "search" {
                json!({ "query": "needle", "path": path })
            } else {
                json!({ "path": path })
            };
            let request = scoped_tool_request(name, "project", arguments);
            assert_scoped_denied_both(&peer, &request, expected).await;
        }
        task.abort();
    }
}

#[tokio::test]
async fn scoped_traversal_respects_deny_rules_protected_paths_and_leases() {
    let ls = scoped_tool_request("ls", "pub", json!({}));
    let search = scoped_tool_request("search", "pub", json!({ "query": "hello" }));

    // Any deny rule closes recursive traversal: its output cannot be filtered.
    let (_work, _state, cfg, _root) = policy_config(BASE_POLICY);
    let (peer, task) = spawn_test_runtime(cfg).await;
    for request in [&ls, &search] {
        assert_scoped_denied_both(&peer, request, "local policy").await;
    }
    task.abort();

    // Without deny rules and with free files the same traversal is allowed.
    let (_work, _state, cfg, _root) = policy_config(SCOPED_OPEN_FILES_POLICY);
    let (peer, task) = spawn_test_runtime(cfg).await;
    for request in [&ls, &search] {
        for method in [METHOD_TOOL_PREFLIGHT_V1, METHOD_TOOL_CALL_V1] {
            let result = scoped_tool_result(&peer, method, request).await;
            assert_eq!(result["isError"], false, "{result}");
        }
    }
    let result = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &search).await;
    assert!(scoped_output(&result).contains("a.txt"), "{result}");
    task.abort();

    // A required files.read lease must be named exactly.
    let leased =
        SCOPED_OPEN_FILES_POLICY.replace("require_lease = []", "require_lease = [\"files.read\"]");
    let (_work, _state, cfg, _root) = policy_config(&leased);
    let (peer, task) = spawn_test_runtime(cfg).await;
    assert_scoped_denied_both(&peer, &ls, "exact lease reference is required").await;
    peer.request("worker/lease_grant", test_lease("r1", "t1", "files.read"))
        .await
        .unwrap();
    let mut with_lease = ls.clone();
    with_lease["lease"] = scoped_lease_ref("t1", "r1");
    let result = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &with_lease).await;
    assert_eq!(result["isError"], false, "{result}");
    task.abort();

    // Worker secrets and policy material inside the project block traversal even without a policy.
    let work = tempfile::tempdir().unwrap();
    let root = work.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("project")).unwrap();
    std::fs::write(root.join("project/a.txt"), "hello").unwrap();
    let mut cfg = test_worker_config(root.clone(), PermissionMode::AutoRead);
    cfg.identity_file = Some(root.join("project/identity.json"));
    let (peer, task) = spawn_test_runtime(cfg).await;
    let ls = scoped_tool_request("ls", "project", json!({}));
    let search = scoped_tool_request("search", "project", json!({ "query": "hello" }));
    for request in [&ls, &search] {
        assert_scoped_denied_both(&peer, request, "protected worker path").await;
    }
    task.abort();
}

#[tokio::test]
async fn scoped_edit_is_denied_in_read_only_permission_modes() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("project")).unwrap();
    std::fs::write(root.join("project/a.txt"), "hello").unwrap();
    let request = scoped_tool_request(
        "edit",
        "project",
        json!({ "path": "a.txt", "old_text": "hello", "new_text": "howdy" }),
    );
    for mode in [PermissionMode::AutoRead, PermissionMode::Plan] {
        let (peer, task) = spawn_test_runtime(test_worker_config(root.clone(), mode)).await;
        assert_scoped_denied_both(&peer, &request, "tool denied in worker permission mode").await;
        task.abort();
    }
    assert_eq!(
        std::fs::read_to_string(root.join("project/a.txt")).unwrap(),
        "hello"
    );
}

#[tokio::test]
async fn scoped_edit_needs_read_and_write_paths_and_a_write_lease() {
    let edit = scoped_tool_request(
        "edit",
        "pub",
        json!({ "path": "a.txt", "old_text": "hello", "new_text": "howdy" }),
    );

    // Read-only and write-only path rules both fall short: edit echoes content.
    const READ_ONLY: &str = r#"
serial = 1
max_lease_ttl_secs = 60
require_lease = []
[paths]
read = ["ROOT/pub", "ROOT/pub/**"]
"#;
    const WRITE_ONLY: &str = r#"
serial = 1
max_lease_ttl_secs = 60
require_lease = []
[paths]
write = ["ROOT/pub/**"]
"#;
    for policy in [READ_ONLY, WRITE_ONLY] {
        let (_work, _state, cfg, root) = policy_config(policy);
        let (peer, task) = spawn_test_runtime(cfg).await;
        assert_scoped_denied_both(&peer, &edit, "local policy").await;
        assert_eq!(
            std::fs::read_to_string(root.join("pub/a.txt")).unwrap(),
            "hello"
        );
        task.abort();
    }

    let (_work, state, cfg, root) = policy_config(BASE_POLICY);
    std::fs::write(root.join("pub/.env"), "TOKEN=1").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("pub/a.txt"), root.join("pub/link.txt")).unwrap();
    let (peer, task) = spawn_test_runtime(cfg).await;

    // Deny rules win over the allowed pub/** write glob; secrets and symlinks never pass.
    for (path, expected) in [
        ("secret.txt", "local policy"),
        (".env", "secret file"),
        #[cfg(unix)]
        ("link.txt", "target is a symlink"),
    ] {
        let request = scoped_tool_request(
            "edit",
            "pub",
            json!({ "path": path, "old_text": "hello", "new_text": "howdy" }),
        );
        assert_scoped_denied_both(&peer, &request, expected).await;
    }

    // The policy requires a lease for files.write.
    assert_scoped_denied_both(&peer, &edit, "exact lease reference is required").await;
    let mut read_lease = test_lease("r1", "t1", "files.read");
    read_lease["max_uses"] = json!(1);
    peer.request("worker/lease_grant", read_lease)
        .await
        .unwrap();
    let mut request = edit.clone();
    request["lease"] = scoped_lease_ref("t1", "r1");
    assert_eq!(
        scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &request).await["isError"],
        true
    );
    assert_eq!(
        scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &request).await["isError"],
        true
    );

    let mut write_lease = test_lease("w1", "t2", "files.write");
    write_lease["max_uses"] = json!(1);
    peer.request("worker/lease_grant", write_lease)
        .await
        .unwrap();
    request["lease"] = scoped_lease_ref("t2", "w1");
    for _ in 0..2 {
        let result = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &request).await;
        assert_eq!(result, json!({"output": "", "isError": false}));
    }
    assert_eq!(
        std::fs::read_to_string(root.join("pub/a.txt")).unwrap(),
        "hello",
        "preflight must not write"
    );

    let result = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &request).await;
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(
        std::fs::read_to_string(root.join("pub/a.txt")).unwrap(),
        "howdy"
    );

    // max_uses = 1: the lease is spent and a second edit is refused before touching the file.
    let mut again = request.clone();
    again["arguments"] = json!({ "path": "a.txt", "old_text": "howdy", "new_text": "again" });
    assert_scoped_denied_both(&peer, &again, "lease").await;
    assert_eq!(
        std::fs::read_to_string(root.join("pub/a.txt")).unwrap(),
        "howdy"
    );
    let audit = std::fs::read_to_string(state.path().join("audit.jsonl")).unwrap();
    assert_eq!(audit.matches("\"lease_used\"").count(), 1);
    task.abort();
}

#[tokio::test]
async fn scoped_shell_is_denied_in_read_only_permission_modes() {
    let work = tempfile::tempdir().unwrap();
    let root = work.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("project")).unwrap();
    let request = scoped_tool_request("shell", "project", json!({ "command": "echo hi" }));
    for mode in [PermissionMode::AutoRead, PermissionMode::Plan] {
        let (peer, task) = spawn_test_runtime(test_worker_config(root.clone(), mode)).await;
        assert_scoped_denied_both(&peer, &request, "tool denied in worker permission mode").await;
        task.abort();
    }
}

#[tokio::test]
async fn scoped_shell_rejects_unsandboxed_and_empty_commands_and_enforces_local_policy() {
    // Input checks run before any policy decision, so they hold under every policy.
    let (_work, _state, cfg, _root) = policy_config(SCOPED_SHELL_POLICY);
    let (peer, task) = spawn_test_runtime(cfg).await;
    for (arguments, expected) in [
        (
            json!({ "command": "echo hi", "sandbox": false }),
            "scoped shell requires a sandbox",
        ),
        (json!({ "command": "   " }), "command cannot be empty"),
        (json!({ "command": "" }), "command cannot be empty"),
    ] {
        let request = scoped_tool_request("shell", "pub", arguments);
        assert_scoped_denied_both(&peer, &request, expected).await;
    }

    // allow_free_exec is on and the shell lease is required: exact reference or nothing.
    let shell = scoped_tool_request("shell", "pub", json!({ "command": "echo hi" }));
    assert_scoped_denied_both(&peer, &shell, "exact lease reference is required").await;
    peer.request("worker/lease_grant", test_lease("s1", "t1", "shell"))
        .await
        .unwrap();
    let mut leased = shell.clone();
    leased["lease"] = scoped_lease_ref("t1", "s1");
    for _ in 0..2 {
        let result = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &leased).await;
        assert_eq!(result, json!({"output": "", "isError": false}));
    }
    let mut wrong = shell.clone();
    wrong["lease"] = scoped_lease_ref("t2", "s1");
    assert_eq!(
        scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &wrong).await["isError"],
        true
    );
    task.abort();

    // Without allow_free_exec the local policy refuses every scoped shell command.
    let (_work, _state, cfg, _root) = policy_config(BASE_POLICY);
    let (peer, task) = spawn_test_runtime(cfg).await;
    assert_scoped_denied_both(&peer, &shell, "local policy").await;
    task.abort();

    // Deny rules cannot be enforced inside a shell, so they disable it as well.
    let denying = format!("{SCOPED_SHELL_POLICY}[paths]\ndeny = [\"**/secret.txt\"]\n");
    let (_work, _state, cfg, _root) = policy_config(&denying);
    let (peer, task) = spawn_test_runtime(cfg).await;
    assert_scoped_denied_both(&peer, &shell, "local policy").await;
    task.abort();
}

#[tokio::test]
async fn scoped_shell_home_root_allows_non_protected_subdir_and_denies_protected_overlaps() {
    let work = tempfile::tempdir().unwrap();
    let home = work.path().canonicalize().unwrap();
    let identity_dir = home.join(".local/share/mini_harness");
    let keys_dir = home.join(".config/mini_harness/keys");
    std::fs::create_dir_all(&identity_dir).unwrap();
    std::fs::create_dir_all(keys_dir.join("sub")).unwrap();
    std::fs::create_dir_all(home.join("Belgeler/ders/differansiyel")).unwrap();
    let identity_file = identity_dir.join("worker-identity.json");
    private_write(&identity_file, "{}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&home, home.join("Belgeler/link-home")).unwrap();
        symlink(&identity_dir, home.join("Belgeler/link-local")).unwrap();
        symlink(&keys_dir, home.join("Belgeler/link-keys")).unwrap();
    }

    let make_req = |project_root: Option<&str>, arguments: Value, lease: Option<&Value>| {
        let mut req = json!({
            "name": "shell",
            "arguments": arguments,
            "exec_id": "scoped-shell-home",
        });
        if let Some(project_root) = project_root {
            req["project_root"] = json!(project_root);
        }
        if let Some(lease) = lease {
            req["lease"] = lease.clone();
        }
        req
    };

    let denied_cases = [
        (json!({ "command": "pwd" }), "protected worker path"),
        (
            json!({ "command": "pwd", "cwd": "." }),
            "protected worker path",
        ),
        (
            json!({ "command": "pwd", "cwd": "" }),
            "path cannot be empty",
        ),
        (
            json!({ "command": "pwd", "cwd": ".local" }),
            "protected worker path",
        ),
        (
            json!({ "command": "pwd", "cwd": ".local/share" }),
            "protected worker path",
        ),
        (
            json!({ "command": "pwd", "cwd": ".config" }),
            "protected worker path",
        ),
        (
            json!({ "command": "pwd", "cwd": ".local/share/mini_harness" }),
            "protected worker path",
        ),
        (
            json!({ "command": "pwd", "cwd": ".config/mini_harness/keys" }),
            "protected worker path",
        ),
        (
            json!({ "command": "pwd", "cwd": ".config/mini_harness/keys/sub" }),
            "protected worker path",
        ),
        #[cfg(unix)]
        (
            json!({ "command": "pwd", "cwd": "Belgeler/link-home" }),
            "protected worker path",
        ),
        #[cfg(unix)]
        (
            json!({ "command": "pwd", "cwd": "Belgeler/link-local" }),
            "protected worker path",
        ),
        #[cfg(unix)]
        (
            json!({ "command": "pwd", "cwd": "Belgeler/link-keys" }),
            "protected worker path",
        ),
    ];

    // 1. AutoAll without --policy-file.
    let mut cfg = test_worker_config(home.clone(), PermissionMode::AutoAll);
    cfg.identity_file = Some(identity_file.clone());
    cfg.activation_token_file = Some(keys_dir.join("sub/activation.token"));
    let (peer, task) = spawn_test_runtime(cfg).await;
    for (arguments, expected) in &denied_cases {
        let req = make_req(None, arguments.clone(), None);
        assert_scoped_denied_both(&peer, &req, expected).await;
    }
    for (project_root, cwd) in [
        (None, Some("Belgeler/ders/differansiyel")),
        (Some("Belgeler/ders"), Some("differansiyel")),
        (Some("Belgeler/ders/differansiyel"), None),
    ] {
        let mut arguments = json!({ "command": "pwd" });
        if let Some(cwd) = cwd {
            arguments["cwd"] = json!(cwd);
        }
        let req = make_req(project_root, arguments, None);
        let preflight = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &req).await;
        assert_eq!(preflight, json!({"output": "", "isError": false}));
    }
    task.abort();

    // 2. SCOPED_SHELL_POLICY with --policy-keys-dir and an exact shell lease.
    let state = tempfile::tempdir().unwrap();
    let policy_path = state.path().join("policy.toml");
    private_write(&policy_path, SCOPED_SHELL_POLICY);
    let mut cfg = test_worker_config(home.clone(), PermissionMode::AutoAll);
    cfg.identity_file = Some(identity_file);
    cfg.policy_file = Some(policy_path);
    cfg.policy_keys_dir = Some(keys_dir);
    cfg.audit_log_file = Some(state.path().join("audit.jsonl"));
    let (peer, task) = spawn_test_runtime(cfg).await;
    peer.request(
        "worker/lease_grant",
        test_lease("s-home", "t-home", "shell"),
    )
    .await
    .unwrap();
    let lease = scoped_lease_ref("t-home", "s-home");
    for (arguments, expected) in &denied_cases {
        let req = make_req(None, arguments.clone(), Some(&lease));
        assert_scoped_denied_both(&peer, &req, expected).await;
    }
    let unleased = make_req(
        None,
        json!({ "command": "pwd", "cwd": "Belgeler/ders/differansiyel" }),
        None,
    );
    assert_scoped_denied_both(&peer, &unleased, "exact lease reference is required").await;
    for (project_root, cwd) in [
        (None, Some("Belgeler/ders/differansiyel")),
        (Some("Belgeler/ders"), Some("differansiyel")),
        (Some("Belgeler/ders/differansiyel"), None),
    ] {
        let mut arguments = json!({ "command": "pwd" });
        if let Some(cwd) = cwd {
            arguments["cwd"] = json!(cwd);
        }
        let req = make_req(project_root, arguments, Some(&lease));
        let preflight = scoped_tool_result(&peer, METHOD_TOOL_PREFLIGHT_V1, &req).await;
        assert_eq!(preflight, json!({"output": "", "isError": false}));
    }
    task.abort();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn scoped_shell_bwrap_confines_mount_root_to_target_subdir() {
    if !harness_core::tools::shell::bwrap_caps().await.available {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let home = work.path().canonicalize().unwrap();
    let identity_dir = home.join(".local/share/mini_harness");
    let target = home.join("Belgeler/ders/differansiyel");
    std::fs::create_dir_all(&identity_dir).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    let identity_file = identity_dir.join("worker-identity.json");
    private_write(&identity_file, "IDENTITY_SECRET_SENTINEL");
    std::fs::write(home.join("sibling.txt"), "SIBLING_SECRET_SENTINEL").unwrap();
    std::fs::write(target.join("ok.txt"), "TARGET_OK_SENTINEL").unwrap();
    std::fs::write(
        target.join(".git"),
        format!("gitdir: {}\n", identity_dir.display()),
    )
    .unwrap();

    let mut cfg = test_worker_config(home.clone(), PermissionMode::AutoAll);
    cfg.identity_file = Some(identity_file);
    let (peer, task) = spawn_test_runtime(cfg).await;

    let command = format!(
        "printf 'PWD=%s\\nHOME=%s\\n' \"$(pwd)\" \"$HOME\"; \
         cat ./ok.txt; echo; \
         cat ../../../.local/share/mini_harness/worker-identity.json 2>&1; echo id_rel=$?; \
         cat {home_s}/sibling.txt 2>&1; echo sib=$?; \
         cat ../../../sibling.txt 2>&1; echo sib_rel=$?; \
         cat {home_s}/.local/share/mini_harness/worker-identity.json 2>&1; echo id_git=$?",
        home_s = home.display(),
    );
    let req = json!({
        "name": "shell",
        "arguments": {
            "command": command,
            "cwd": "Belgeler/ders/differansiyel",
        },
        "exec_id": "scoped-shell-bwrap",
    });
    let result = scoped_tool_result(&peer, METHOD_TOOL_CALL_V1, &req).await;
    let out = scoped_output(&result);
    assert!(
        out.lines()
            .any(|line| line == format!("PWD={}", target.display())),
        "{out}"
    );
    assert!(
        out.lines()
            .any(|line| line == format!("HOME={}", target.display())),
        "{out}"
    );
    assert!(out.contains("TARGET_OK_SENTINEL"), "{out}");
    assert!(!out.contains("IDENTITY_SECRET_SENTINEL"), "{out}");
    assert!(!out.contains("SIBLING_SECRET_SENTINEL"), "{out}");
    assert!(out.contains("id_rel=1"), "{out}");
    assert!(out.contains("sib=1"), "{out}");
    assert!(out.contains("sib_rel=1"), "{out}");
    assert!(out.contains("id_git=1"), "{out}");
    task.abort();
}

#[tokio::test]
async fn policy_denies_free_access_and_gates_paths_with_leases() {
    let (_work, state, cfg, _root) = policy_config(BASE_POLICY);
    let (peer, task, _rt) = spawn_test_runtime_rt(cfg).await;

    // Free exec / shell stay closed even with permission auto-all, and no lease helps.
    let exec = json!({ "exec_id": "e1", "command": "id" });
    assert!(
        rpc_err(&peer, "fleet/exec_stream", exec)
            .await
            .contains("allow_free_exec")
    );
    let shell = json!({ "shell_id": "s1", "cols": 80, "rows": 24 });
    assert!(
        rpc_err(&peer, "shell/open", shell)
            .await
            .contains("allow_free_shell")
    );
    let err = rpc_err(&peer, "worker/lease_grant", test_lease("x", "t", "shell")).await;
    assert!(err.contains("exceeds"), "{err}");
    let tool = json!({ "name": "shell", "arguments": { "command": "id" } });
    assert!(
        rpc_err(&peer, "harness/tool_call", tool)
            .await
            .contains("allow_free_exec")
    );
    let search = json!({ "name": "search", "arguments": { "query": "s3cret" } });
    let err = rpc_err(&peer, "harness/tool_call", search).await;
    assert!(
        err.contains("denied by worker policy: recursive listing/search is not allowed"),
        "{err}"
    );
    // The policy gate answers first, also where the ACP-less build lacks the method.
    let err = rpc_err(&peer, "sessions/list", json!({})).await;
    assert!(
        err.contains("denied by worker policy: agent access is not allowed"),
        "{err}"
    );

    // U3 cannot lift the ceiling.
    let mut managed = test_worker_config(_work.path().to_path_buf(), PermissionMode::AutoRead);
    managed.policy_file = Some(state.path().join("policy.toml"));
    managed.audit_log_file = Some(state.path().join("audit2.jsonl"));
    managed.managed = true;
    managed.max_permission = PermissionMode::AutoAll;
    managed.managed_config_file = Some(state.path().join("managed.json"));
    let (mpeer, mtask, _mrt) = spawn_test_runtime_rt(managed).await;
    for change in [
        json!({ "permission": "auto-all" }),
        json!({ "allow_remote_shell": true }),
    ] {
        let err = rpc_err(&mpeer, "worker/configure", change).await;
        assert!(err.contains("ceiling"), "{err}");
    }
    mtask.abort();

    // Path allowed by policy, but still needs a lease.
    let read = json!({ "path": "pub/a.txt", "offset": 0, "len": 100 });
    assert!(
        rpc_err(&peer, "files/read", read.clone())
            .await
            .contains("no active lease")
    );
    peer.request("worker/lease_grant", test_lease("r1", "t1", "files.read"))
        .await
        .unwrap();
    assert_eq!(
        peer.request("files/read", read.clone()).await.unwrap()["size"],
        5
    );
    // Intersection: a lease never widens [paths]; deny wins.
    for path in ["other.txt", "pub/secret.txt", "pub/../other.txt"] {
        let err = rpc_err(
            &peer,
            "files/read",
            json!({ "path": path, "offset": 0, "len": 10 }),
        )
        .await;
        assert!(err.contains("not allowed"), "{path}: {err}");
    }
    let listing = peer
        .request("files/list", json!({ "path": "pub" }))
        .await
        .unwrap();
    assert!(listing.to_string().contains("a.txt"));
    assert!(!listing.to_string().contains("secret"));
    // A wrong owner cannot use it.
    let mut stolen = read.clone();
    stolen["lease"] = json!({ "task_id": "t1", "principal": "user:eve", "lease_id": "r1" });
    let err = rpc_err(&peer, "files/read", stolen.clone()).await;
    assert!(
        err.contains("denied by worker policy: no active lease for `files.read`"),
        "{err}"
    );
    // Control: the same request with the owner's reference is served.
    stolen["lease"]["principal"] = json!("user:alice");
    assert_eq!(peer.request("files/read", stolen).await.unwrap()["size"], 5);

    let ended = peer
        .request("worker/task_ended", json!({ "task_id": "t1" }))
        .await
        .unwrap();
    assert_eq!(ended["revoked"], 1);
    assert!(
        rpc_err(&peer, "files/read", read)
            .await
            .contains("no active lease")
    );

    let (entries, _) =
        harness_core::lease::verify_chain(&state.path().join("audit.jsonl")).unwrap();
    assert!(entries > 5);
    let log = std::fs::read_to_string(state.path().join("audit.jsonl")).unwrap();
    for event in [
        "policy_applied",
        "lease_granted",
        "lease_used",
        "lease_denied",
        "lease_revoked",
    ] {
        assert!(log.contains(event), "missing {event}");
    }
    task.abort();
}

#[tokio::test]
async fn policy_gates_files_write_below_its_subdir() {
    let (_work, _state, cfg, root) = policy_config(BASE_POLICY);
    let (peer, task) = spawn_test_runtime(cfg).await;
    peer.request("worker/lease_grant", test_lease("w1", "t1", "files.write"))
        .await
        .unwrap();
    let write = |subdir: &str, path: &str| {
        json!({
            "upload_id": "u1",
            "path": path,
            "offset": 0,
            "b64": "aGk=",
            "final_chunk": true,
            "mkdir": true,
            // sha256("hi")
            "sha256": "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4",
            "subdir": subdir,
        })
    };

    // Allowed: the path is relative to the subdir.
    let result = peer
        .request("files/write", write("pub", "in/f.txt"))
        .await
        .unwrap();
    assert_eq!(result["path"], "in/f.txt");
    assert_eq!(
        std::fs::read_to_string(root.join("pub/in/f.txt")).unwrap(),
        "hi"
    );
    assert!(!root.join("in").exists());

    // [paths] applies to the final path: deny rules and the write list.
    let err = rpc_err(&peer, "files/write", write("pub", "new/secret.txt")).await;
    assert!(err.contains("not allowed by [paths]"), "{err}");
    assert!(!root.join("pub/new").exists());
    std::fs::create_dir(root.join("private")).unwrap();
    let err = rpc_err(&peer, "files/write", write("private", "f.txt")).await;
    assert!(err.contains("not allowed by [paths]"), "{err}");
    assert!(!root.join("private/f.txt").exists());

    // Neither the subdir nor the path below it can leave.
    for subdir in ["..", "pub/..", "missing", root.to_str().unwrap()] {
        let err = rpc_err(&peer, "files/write", write(subdir, "f.txt")).await;
        assert!(err.contains("invalid subdir"), "{subdir}: {err}");
    }
    let err = rpc_err(&peer, "files/write", write("pub", "../escape.txt")).await;
    assert!(err.contains("escapes workspace root"), "{err}");
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        let err = rpc_err(&peer, "files/write", write("link", "f.txt")).await;
        assert!(err.contains("invalid subdir"), "{err}");
        assert!(!outside.path().join("f.txt").exists());
    }
    assert!(!root.join("f.txt").exists());
    assert!(!root.join("escape.txt").exists());
    task.abort();
}

#[tokio::test]
async fn named_actions_leases_revocation_and_disconnect() {
    let policy = BASE_POLICY.replace(
        "serial = 1",
        "serial = 1\nallow_free_exec = true\nrequire_lease = [\"shell\", \"action:guarded\"]",
    );
    let (_work, _state, cfg, _root) = policy_config(&policy);
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;

    let out = peer
        .request(
            "worker/action",
            json!({ "action": "greet", "params": { "who": "bob" } }),
        )
        .await
        .unwrap();
    assert_eq!(out["stdout"], "bob");
    let bad = json!({ "action": "greet", "params": { "who": "--help" } });
    assert!(
        rpc_err(&peer, "worker/action", bad)
            .await
            .contains("leading")
    );
    rpc_err(&peer, "worker/action", json!({ "action": "rm" })).await;

    let guarded = json!({ "action": "guarded" });
    assert!(
        rpc_err(&peer, "worker/action", guarded.clone())
            .await
            .contains("lease reference")
    );
    let mut lease = test_lease("a1", "t1", "action:guarded");
    lease["max_uses"] = json!(1);
    peer.request("worker/lease_grant", lease).await.unwrap();
    let mut with_ref = guarded.clone();
    with_ref["lease"] = json!({ "task_id": "t1", "principal": "user:alice", "lease_id": "a1" });
    assert_eq!(
        peer.request("worker/action", with_ref.clone())
            .await
            .unwrap()["exit_code"],
        0
    );
    rpc_err(&peer, "worker/action", with_ref).await; // max_uses exhausted

    // A running exec is cancelled when its lease is revoked.
    peer.request("worker/lease_grant", test_lease("s1", "t2", "shell"))
        .await
        .unwrap();
    let running = {
        let peer = peer.clone();
        tokio::spawn(async move {
            peer.request(
                "fleet/exec_stream",
                json!({ "exec_id": "long", "command": "sleep 20" }),
            )
            .await
        })
    };
    for _ in 0..100 {
        if rt.active_execs.lock().await.contains_key("long") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let revoked = peer
        .request("worker/lease_revoke", json!({ "lease_id": "s1" }))
        .await
        .unwrap();
    assert_eq!(revoked["revoked"], true);
    let done = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("exec must stop")
        .unwrap()
        .unwrap();
    assert_eq!(done["status"], "cancelled");

    // Reusing an id that already finished is still tied to the newer lease.
    peer.request("worker/lease_grant", test_lease("s3", "t4", "shell"))
        .await
        .unwrap();
    peer.request(
        "fleet/exec_stream",
        json!({ "exec_id": "re", "command": "true" }),
    )
    .await
    .unwrap();
    peer.request("worker/lease_grant", test_lease("s4", "t5", "shell"))
        .await
        .unwrap();
    peer.request("worker/lease_revoke", json!({ "lease_id": "s3" }))
        .await
        .unwrap();
    peer.request(
        "fleet/exec_stream",
        json!({ "exec_id": "re", "command": "true" }),
    )
    .await
    .unwrap();
    let held = rt.lease_state_has_exec_lease("re", "s4");
    assert!(held, "the newer lease must be tracked");
    peer.request("worker/lease_revoke", json!({ "lease_id": "s4" }))
        .await
        .unwrap();

    // Disconnect drops every lease.
    peer.request("worker/lease_grant", test_lease("s2", "t3", "shell"))
        .await
        .unwrap();
    rt.cancel_all_and_drain(Duration::from_secs(1)).await;
    let err = rpc_err(
        &peer,
        "fleet/exec_stream",
        json!({ "exec_id": "e2", "command": "true" }),
    )
    .await;
    assert!(err.contains("no active lease"), "{err}");
    task.abort();
}

#[tokio::test]
async fn signed_policy_updates_only() {
    let (_work, state, mut cfg, root) = policy_config(BASE_POLICY);
    let keys = state.path().join("keys");
    std::fs::create_dir(&keys).unwrap();
    let (pkcs8, public) = generate_ed25519_keypair().unwrap();
    private_write(&keys.join("ops.pub"), &b64_encode(&public));
    cfg.policy_keys_dir = Some(keys);
    let policy_path = cfg.policy_file.clone().unwrap();
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
    peer.request("worker/lease_grant", test_lease("r1", "t1", "files.read"))
        .await
        .unwrap();

    // Same paths and leases, without the actions: only revocation can block the read below.
    let new_policy = BASE_POLICY
        .split("[actions")
        .next()
        .unwrap()
        .replace("serial = 1", "serial = 2\nallow_scope_leases = true")
        .replace("ROOT", root.to_str().unwrap());
    let new_policy = new_policy.as_str();
    let old_policy = std::fs::read_to_string(&policy_path).unwrap();
    let sign = |key: &[u8]| {
        let envelope = harness_core::policy::sign_policy_envelope(
            key,
            "ops",
            "test-worker",
            new_policy,
            now_ms() / 1000,
            600,
        )
        .unwrap();
        serde_json::to_value(envelope).unwrap()
    };
    let (foreign_pkcs8, _) = generate_ed25519_keypair().unwrap();
    for (update, expected) in [
        (
            json!({ "payload": b64_encode(new_policy.as_bytes()) }),
            "unsigned or malformed policy envelope",
        ),
        (sign(&foreign_pkcs8), "policy signature verification failed"),
    ] {
        let err = rpc_err(&peer, "worker/policy_update", update).await;
        assert!(err.contains(expected), "{err}");
        let active = rt.host.as_deref().unwrap().policy();
        assert_eq!(active.serial, 1);
        assert!(!active.allow_scope_leases);
        assert_eq!(std::fs::read_to_string(&policy_path).unwrap(), old_policy);
    }
    let read = json!({ "path": "pub/a.txt", "offset": 0, "len": 5 });
    assert_eq!(
        peer.request("files/read", read.clone()).await.unwrap()["size"],
        5
    );

    let envelope = sign(&pkcs8);
    let applied = peer
        .request("worker/policy_update", envelope.clone())
        .await
        .unwrap();
    assert_eq!(applied["serial"], 2);
    assert!(rt.host.as_deref().unwrap().policy().allow_scope_leases);
    assert_eq!(std::fs::read_to_string(&policy_path).unwrap(), new_policy);
    let err = rpc_err(&peer, "worker/policy_update", envelope).await;
    assert!(err.contains("replay"), "{err}");
    // The new policy is in force and old leases are gone.
    let err = rpc_err(&peer, "files/read", read.clone()).await;
    assert!(err.contains("no active lease for `files.read`"), "{err}");
    peer.request("worker/lease_grant", test_lease("r2", "t2", "files.read"))
        .await
        .unwrap();
    assert_eq!(peer.request("files/read", read).await.unwrap()["size"], 5);
    let err = rpc_err(
        &peer,
        "worker/action",
        json!({ "action": "greet", "params": { "who": "x" } }),
    )
    .await;
    assert!(err.contains("unknown action `greet`"), "{err}");
    let log = std::fs::read_to_string(state.path().join("audit.jsonl")).unwrap();
    assert_eq!(log.matches("\"policy_rejected\"").count(), 3);
    task.abort();
}

#[tokio::test]
async fn without_policy_actions_and_leases_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
    let (peer, task) = spawn_test_runtime(cfg).await;
    let (pkcs8, _) = generate_ed25519_keypair().unwrap();
    let envelope = harness_core::policy::sign_policy_envelope(
        &pkcs8,
        "ops",
        "test-worker",
        "serial = 2\n",
        now_ms() / 1000,
        600,
    )
    .unwrap();
    for (method, params, expected) in [
        (
            "worker/action",
            json!({ "action": "x" }),
            "named actions need a local policy (--policy-file)",
        ),
        (
            "worker/lease_grant",
            test_lease("l", "t", "shell"),
            "leases need a local policy (--policy-file)",
        ),
        (
            "worker/policy_update",
            serde_json::to_value(envelope).unwrap(),
            "this worker has no local policy (--policy-file)",
        ),
    ] {
        let err = rpc_err(&peer, method, params).await;
        assert!(err.contains(expected), "{method}: {err}");
    }
    task.abort();
}

async fn insert_active_task(rt: &WorkerRuntime, id: &str) -> (ScopeSet, watch::Receiver<bool>) {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let scope = ScopeSet::new();
    rt.active_tasks.lock().await.insert(
        id.to_string(),
        ActiveTaskEntry {
            cancel_tx,
            started_ms: 0,
            summary: String::new(),
            backend: "agy".to_string(),
            model: None,
            session_id: Arc::new(std::sync::Mutex::new(None)),
            scope: scope.clone(),
        },
    );
    (scope, cancel_rx)
}

fn grant_params(id: &str, path: &Path, access: &str, origin: &str) -> Value {
    json!({ "task_id": "t1", "grant": {
        "grant_id": id, "path": path, "access": access, "origin": origin,
        "task_id": "t1", "ttl_secs": 60, "max_uses": null,
    }})
}

fn audit_details<'a>(entries: &'a [Value], event: &str) -> Vec<&'a Value> {
    entries
        .iter()
        .filter(|e| e["event"] == event)
        .map(|e| &e["detail"])
        .collect()
}

#[tokio::test]
async fn scope_grant_respects_local_ceiling_and_is_audited() {
    let base = tempfile::tempdir().unwrap();
    let ws = std::fs::canonicalize(base.path()).unwrap().join("ws");
    std::fs::create_dir_all(ws.join("projb")).unwrap();
    std::fs::create_dir_all(ws.join("state")).unwrap();
    let outside = std::fs::canonicalize(base.path()).unwrap();
    let mut cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
    cfg.max_project_escape = MaxProjectEscape::Read;
    cfg.audit_log_file = Some(outside.join("audit.jsonl"));
    cfg.identity_file = Some(ws.join("state/identity.json"));
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
    let projb = ws.join("projb");

    let ok = grant_params("g1", &projb, "read", "human");
    assert!(
        rpc_err(&peer, "scope/grant", ok.clone())
            .await
            .contains("not active")
    );
    let (scope, _rx) = insert_active_task(&rt, "t1").await;
    let denials = [
        (
            grant_params("w", &projb, "write", "human"),
            "access exceeds this worker's --max-project-escape",
        ),
        (
            grant_params("o", &outside, "read", "human"),
            "path must be strictly inside the worker root",
        ),
        (
            grant_params("r", &ws, "read", "human"),
            "path must be strictly inside the worker root",
        ),
        (
            grant_params("p", &ws.join("state"), "read", "human"),
            "path overlaps a protected worker file",
        ),
        (
            grant_params("x", &projb, "read", "parent"),
            "grant origin must be `project` or `human`",
        ),
    ];
    for (bad, reason) in &denials {
        let err = rpc_err(&peer, "scope/grant", bad.clone()).await;
        assert!(err.contains(reason), "{err}");
    }
    assert!(scope.active_grants().is_empty());
    peer.request("scope/grant", ok).await.unwrap();
    assert_eq!(scope.active_grants().len(), 1);
    let log = std::fs::read_to_string(outside.join("audit.jsonl")).unwrap();
    let entries: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let denied = audit_details(&entries, "scope_denied");
    assert_eq!(denied.len(), denials.len(), "{log}");
    for ((bad, reason), detail) in denials.iter().zip(denied) {
        assert_eq!(detail["grant_id"], bad["grant"]["grant_id"], "{log}");
        assert_eq!(detail["path"], bad["grant"]["path"], "{log}");
        assert_eq!(detail["reason"], *reason, "{log}");
    }
    let granted = audit_details(&entries, "scope_granted");
    assert_eq!(granted.len(), 1, "{log}");
    assert_eq!(granted[0]["grant_id"], "g1");
    task.abort();
}

#[tokio::test]
async fn scope_lease_needs_opt_in_signature_and_ends_with_the_task() {
    let outside = tempfile::tempdir().unwrap();
    let data = std::fs::canonicalize(outside.path()).unwrap().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let (pkcs8, public) = crate::fleet::identity::generate_ed25519_keypair().unwrap();
    let policy = |flag: bool| {
        format!(
            "serial = 1\nallow_scope_leases = {flag}\nlease_keys = [\"{}\"]\n[paths]\nread = [\"{}\"]\n",
            crate::fleet::proto::b64_encode(&public),
            data.display(),
        )
    };
    let lease = |id: &str, sign: bool| {
        let mut value = test_lease(id, "t1", "files.read");
        value["scope"] = json!(data);
        let mut lease: harness_core::lease::TaskLease = serde_json::from_value(value).unwrap();
        if sign {
            lease.sign(&pkcs8).unwrap();
        }
        serde_json::to_value(lease).unwrap()
    };

    let (_work, _state, cfg, _root) = policy_config(&policy(false));
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
    let _keep = insert_active_task(&rt, "t1").await;
    let err = rpc_err(&peer, "worker/lease_grant", lease("a", true)).await;
    assert!(err.contains("allow_scope_leases"), "{err}");
    task.abort();

    let (_work, _state, cfg, _root) = policy_config(&policy(true));
    let (peer, task, rt) = spawn_test_runtime_rt(cfg).await;
    let (scope, _rx) = insert_active_task(&rt, "t1").await;
    rpc_err(&peer, "worker/lease_grant", lease("b", false)).await;
    peer.request("worker/lease_grant", lease("c", true))
        .await
        .unwrap();
    assert_eq!(scope.active_grants().len(), 1);
    let mut copy = scope.active_grants().remove(0);
    copy.grant_id = "copy".to_string();
    copy.task_id = "task-0".to_string();
    scope.insert(copy).unwrap();
    peer.request("worker/task_ended", json!({ "task_id": "t1" }))
        .await
        .unwrap();
    assert!(scope.active_grants().is_empty());
    task.abort();
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn escalation_stays_below_the_local_ceiling() {
    use crate::tools::subagent_broker::{
        EscalationDecision, EscalationKind, EscalationRequest, Escalator, ScopeLevel,
    };

    let base = tempfile::tempdir().unwrap();
    let outside = std::fs::canonicalize(base.path()).unwrap();
    let ws = outside.join("ws");
    std::fs::create_dir_all(ws.join("projb")).unwrap();
    let mut cfg = test_worker_config(ws.clone(), PermissionMode::AutoRead);
    cfg.max_project_escape = MaxProjectEscape::Read;
    cfg.audit_log_file = Some(outside.join("audit.jsonl"));
    cfg.identity_file = Some(outside.join("identity.json"));
    let (_peer, mut peer_rx, task, rt) = spawn_test_runtime_with_peer_requests(cfg).await;
    let (scope, _rx) = insert_active_task(&rt, "t1").await;
    // Records and allows everything, so a leaked request would show up below.
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut seen = Vec::new();
        loop {
            tokio::select! {
                biased;
                maybe_req = peer_rx.recv() => {
                    let Some(req) = maybe_req else { break };
                    seen.push((req.method.clone(), req.params.clone()));
                    let _ = req.responder.ok(json!({ "decision": "allow" })).await;
                }
                _ = &mut stop_rx => break,
            }
        }
        seen
    });
    let escalator = escalation::FleetEscalator {
        rt: Arc::clone(&rt),
        task_id: "t1".to_string(),
        permission: PermissionMode::AutoRead,
        scope,
    };
    let ask = |path: &Path, access, level| {
        let kind = EscalationKind::Scope {
            path_canon: path.display().to_string(),
            access,
            level,
            ttl_secs: 60,
        };
        escalator.escalate(EscalationRequest::new(0, 0, kind, "why"))
    };

    let projb = ws.join("projb");
    let granted = ask(&projb, ScopeAccess::Read, ScopeLevel::L2).await;
    assert!(
        matches!(granted, EscalationDecision::Grant { grant: Some(_) }),
        "{granted:?}"
    );
    for refused in [
        ask(&projb, ScopeAccess::Write, ScopeLevel::L2).await,
        ask(&outside, ScopeAccess::Read, ScopeLevel::L3).await,
    ] {
        assert!(
            matches!(refused, EscalationDecision::Deny { .. }),
            "{refused:?}"
        );
    }
    let tool = EscalationKind::Tool {
        title: "shell".into(),
        summary: "id".into(),
        args_hash: String::new(),
    };
    let refused = escalator
        .escalate(EscalationRequest::new(0, 0, tool, ""))
        .await;
    assert!(matches!(refused, EscalationDecision::Deny { .. }));

    // Every escalation has resolved, so all of its requests have already been received.
    let _ = stop_tx.send(());
    let seen = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("responder must stop")
        .unwrap();
    // Only the one request within the ceiling may reach the server.
    assert_eq!(seen.len(), 1, "{seen:?}");
    let (method, params) = &seen[0];
    assert_eq!(method, "fleet/permission_request");
    assert_eq!(params["kind"], "scope");
    assert_eq!(params["access"], "read");
    assert_eq!(params["level"], "L2");
    assert_eq!(params["path_canon"], projb.display().to_string());
    task.abort();
    let log = std::fs::read_to_string(outside.join("audit.jsonl")).unwrap();
    assert!(log.contains("scope_granted"));
}

#[test]
fn advertised_tools_defaults_to_worker_toolset() {
    let cfg = test_worker_config(PathBuf::from("."), PermissionMode::AutoRead);
    let tools = advertised_tools(&cfg);
    let mut expected = vec![
        "ls".to_string(),
        "read".to_string(),
        "edit".to_string(),
        "shell".to_string(),
        "search".to_string(),
    ];
    if cfg!(feature = "acp") {
        expected.push("subagent".to_string());
    }
    assert_eq!(tools, expected);
    assert!(!tools.iter().any(|t| t == "fleet"));
}

#[test]
fn advertised_tools_respects_explicit_allow_tools() {
    let mut cfg = test_worker_config(PathBuf::from("."), PermissionMode::AutoRead);
    cfg.allow_tools = Some(vec!["read".to_string(), "ls".to_string()]);
    assert_eq!(
        advertised_tools(&cfg),
        vec!["ls".to_string(), "read".to_string()]
    );
}

#[test]
fn advertised_tools_matches_descriptor_surface_and_lite_subset() {
    use harness_core::tools::WORKSPACE_TOOL_DESCRIPTORS;

    let mut cfg = test_worker_config(PathBuf::from("."), PermissionMode::AutoRead);
    let default_tools = advertised_tools(&cfg);
    for desc in WORKSPACE_TOOL_DESCRIPTORS {
        assert_eq!(
            default_tools.iter().any(|t| t == desc.meta.name),
            desc.supports(WorkspaceSurface::FleetWorker),
            "FleetWorker advertisement mismatch for {}",
            desc.meta.name
        );
    }

    #[cfg(not(feature = "acp"))]
    {
        use harness_core::tools::CORE_WORKSPACE_TOOLS;

        let expected: Vec<String> = workspace_tool_names(WorkspaceSurface::FleetWorker)
            .map(str::to_string)
            .collect();
        assert_eq!(default_tools, expected);
        assert!(
            default_tools
                .iter()
                .all(|t| CORE_WORKSPACE_TOOLS.contains(&t.as_str()))
        );

        cfg.allow_tools = Some(vec![
            "read".to_string(),
            "subagent".to_string(),
            "fleet".to_string(),
        ]);
        assert_eq!(advertised_tools(&cfg), vec!["read".to_string()]);
    }

    #[cfg(feature = "acp")]
    {
        assert!(default_tools.iter().any(|t| t == "subagent"));
        assert!(!default_tools.iter().any(|t| t == "fleet"));

        cfg.allow_tools = Some(vec!["read".to_string(), "fleet".to_string()]);
        assert_eq!(
            advertised_tools(&cfg),
            vec!["read".to_string(), "fleet".to_string()]
        );
    }
}

#[test]
fn advertised_tools_from_enforces_compiled_surface_for_lite_and_full() {
    let workspace = ["ls", "read", "edit", "shell", "search"];
    let lite = compiled_worker_tools_lite();
    assert_eq!(lite, workspace);

    let agent = [
        "subagent",
        "fleet",
        "scope_request",
        "design_review",
        "design_edit",
        "skill_read",
        "container_run",
        "web_search",
        "web_fetch",
        "browser",
        "telegram_reply",
        "knowledge",
        "bug_report",
        "inbox",
    ];
    let ask_all: Vec<_> = agent
        .into_iter()
        .chain(workspace.into_iter().rev())
        .chain(["cli_only"])
        .map(str::to_string)
        .collect();
    assert_eq!(advertised_tools_from(lite, Some(&ask_all)), workspace);

    let mut cfg = test_worker_config(PathBuf::from("."), PermissionMode::AutoRead);
    cfg.allow_tools = Some(ask_all);
    #[cfg(not(feature = "acp"))]
    {
        assert_eq!(compiled_worker_tools(), workspace);
        assert_eq!(advertised_tools(&cfg), workspace);
    }
    #[cfg(feature = "acp")]
    {
        let full = ["ls", "read", "edit", "shell", "search", "subagent", "fleet"];
        assert_eq!(compiled_worker_tools(), full);
        assert_eq!(advertised_tools(&cfg), full);
    }
}

#[test]
fn worker_rule_and_read_classification_derive_from_descriptors() {
    use harness_core::tools::{AccessClass, WORKSPACE_TOOL_DESCRIPTORS};
    use policy_gate::worker_rule_for;

    assert_eq!(worker_rule_for("read"), Some(WorkerRule::ReadPath));
    assert_eq!(worker_rule_for("edit"), Some(WorkerRule::EditPath));
    assert_eq!(worker_rule_for("shell"), Some(WorkerRule::Shell));
    assert_eq!(worker_rule_for("ls"), Some(WorkerRule::Traverse));
    assert_eq!(worker_rule_for("search"), Some(WorkerRule::Traverse));
    assert_eq!(worker_rule_for("subagent"), None);
    assert_eq!(worker_rule_for("fleet"), None);
    assert_eq!(worker_rule_for("unknown"), None);
    // Proxy names belong to the Main Agent; the worker only knows canonical tool names.
    for proxy in ["worker_read", "worker_ls", "worker_edit", "worker_shell"] {
        assert_eq!(worker_rule_for(proxy), None, "{proxy}");
        assert!(!is_worker_read_tool(proxy), "{proxy}");
        assert!(!is_worker_shell_tool(proxy), "{proxy}");
    }

    // Every core workspace tool is descriptor-backed: no legacy name falls back to a rule.
    for name in ["ls", "read", "edit", "shell", "search"] {
        let desc = workspace_tool_descriptor(name).unwrap_or_else(|| panic!("{name} descriptor"));
        assert!(desc.supports(WorkspaceSurface::FleetWorker), "{name}");
        assert!(worker_rule_for(name).is_some(), "{name}");
    }

    assert!(is_worker_read_tool("read"));
    assert!(is_worker_read_tool("ls"));
    assert!(is_worker_read_tool("search"));
    assert!(!is_worker_read_tool("edit"));
    assert!(!is_worker_read_tool("shell"));
    assert!(!is_worker_read_tool("subagent"));
    assert!(!is_worker_read_tool("fleet"));
    assert!(!is_worker_read_tool("unknown"));

    assert!(is_worker_shell_tool("shell"));
    assert!(!is_worker_shell_tool("read"));
    assert!(!is_worker_shell_tool("ls"));
    assert!(!is_worker_shell_tool("search"));
    assert!(!is_worker_shell_tool("edit"));
    assert!(!is_worker_shell_tool("subagent"));
    assert!(!is_worker_shell_tool("fleet"));
    assert!(!is_worker_shell_tool("unknown"));

    for desc in WORKSPACE_TOOL_DESCRIPTORS {
        if desc.supports(WorkspaceSurface::FleetWorker) {
            assert_eq!(worker_rule_for(desc.meta.name), desc.worker_rule);
            assert_eq!(
                is_worker_read_tool(desc.meta.name),
                desc.meta.access == AccessClass::Read
            );
            assert_eq!(
                is_worker_shell_tool(desc.meta.name),
                desc.worker_rule == Some(WorkerRule::Shell)
            );
        } else {
            assert_eq!(worker_rule_for(desc.meta.name), None);
            assert!(!is_worker_read_tool(desc.meta.name));
            assert!(!is_worker_shell_tool(desc.meta.name));
        }
    }
}

#[cfg(not(feature = "acp"))]
#[tokio::test]
async fn worker_lite_rejects_acp_tools_and_enforces_read_policy() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ok.txt"), "hello\n").unwrap();
    std::fs::write(dir.path().join(".env"), "SECRET=env-sentinel-value\n").unwrap();

    // Even when allow_tools lists ACP tools, worker-lite rejects them and allows descriptor read.
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::Plan);
    cfg.allow_tools = Some(vec![
        "read".to_string(),
        "subagent".to_string(),
        "fleet".to_string(),
    ]);
    let (peer, task) = spawn_test_runtime(cfg).await;

    for blocked in ["subagent", "fleet"] {
        let denied = peer
            .request(
                "harness/tool_call",
                json!({ "name": blocked, "arguments": {} }),
            )
            .await
            .unwrap();
        assert_eq!(denied["isError"], true);
        assert_eq!(
            denied["output"],
            format!("tool '{blocked}' is disabled on this worker")
        );
    }

    let ok = peer
        .request(
            "harness/tool_call",
            json!({ "name": "read", "arguments": { "path": "ok.txt" } }),
        )
        .await
        .unwrap();
    assert_eq!(ok["isError"], false);
    assert!(ok["output"].as_str().unwrap().contains("hello"));

    // Secret-file denylist still blocks `.env` through the FleetWorker surface dispatch.
    let secret = peer
        .request(
            "harness/tool_call",
            json!({ "name": "read", "arguments": { "path": ".env" } }),
        )
        .await
        .unwrap();
    assert_eq!(secret["isError"], true);
    let out = secret["output"].as_str().unwrap();
    assert!(
        out.contains("refusing access to secret file `.env`"),
        "{out}"
    );
    assert!(
        !secret.to_string().contains("env-sentinel-value"),
        "{secret}"
    );
    task.abort();

    // In lite Ask mode, non-shell calls (including read) are denied; only exec approvals forward.
    let ask_cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::Ask);
    let (ask_peer, ask_task) = spawn_test_runtime(ask_cfg).await;
    let ask_read = ask_peer
        .request(
            "harness/tool_call",
            json!({ "name": "read", "arguments": { "path": "ok.txt" } }),
        )
        .await
        .unwrap();
    assert_eq!(ask_read["isError"], true);
    assert!(
        ask_read["output"]
            .as_str()
            .unwrap()
            .contains("worker-lite only forwards exec approvals")
    );
    ask_task.abort();
}

#[tokio::test]
async fn default_worker_rejects_fleet_tool_call() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoAll);
    let (peer, task) = spawn_test_runtime(cfg).await;
    let denied = peer
        .request(
            "harness/tool_call",
            json!({
                "name": "fleet",
                "arguments": {}
            }),
        )
        .await
        .unwrap();
    assert_eq!(denied["isError"], true);
    assert_eq!(denied["output"], "tool 'fleet' is disabled on this worker");
    task.abort();
}

#[cfg(feature = "acp")]
const RESUME_TEST_NOW: u64 = 1_000_000;
#[cfg(feature = "acp")]
const RESUME_TEST_TTL: u64 = 172_800;

#[cfg(feature = "acp")]
fn resume_turn(ts_secs: u64, chars: usize) -> HistoryEntry {
    HistoryEntry::Turn {
        role: "user".to_string(),
        text: "x".repeat(chars),
        model: None,
        ts_secs,
    }
}

#[cfg(feature = "acp")]
#[test]
fn plan_resume_stale_session_starts_fresh_with_checkpoint() {
    let entries = vec![resume_turn(RESUME_TEST_NOW - 200_000, 10)];
    for backend in [BackendPreset::Claude, BackendPreset::Agy] {
        let action = plan_resume(backend, &entries, None, RESUME_TEST_NOW, RESUME_TEST_TTL);
        assert!(matches!(
            action,
            ResumeAction::FreshWithCheckpoint {
                reason: "stale",
                ..
            }
        ));
    }
}

#[cfg(feature = "acp")]
#[test]
fn plan_resume_oversized_by_entries_compacts_claude_backends() {
    let entries: Vec<HistoryEntry> = (0..=RESUME_COMPACT_MAX_ENTRIES)
        .map(|_| resume_turn(RESUME_TEST_NOW - 10, 1))
        .collect();
    for backend in [BackendPreset::Claude, BackendPreset::ClaudeAdapter] {
        let action = plan_resume(backend, &entries, None, RESUME_TEST_NOW, RESUME_TEST_TTL);
        assert_eq!(action, ResumeAction::ResumeAndCompact);
    }
}

#[cfg(feature = "acp")]
#[test]
fn plan_resume_oversized_by_chars_starts_fresh_for_agy() {
    let entries = vec![resume_turn(
        RESUME_TEST_NOW - 10,
        RESUME_COMPACT_MAX_CHARS + 1,
    )];
    let action = plan_resume(
        BackendPreset::Agy,
        &entries,
        None,
        RESUME_TEST_NOW,
        RESUME_TEST_TTL,
    );
    assert!(matches!(
        action,
        ResumeAction::FreshWithCheckpoint {
            reason: "oversized",
            ..
        }
    ));
}

#[cfg(feature = "acp")]
#[test]
fn plan_resume_oversized_by_entries_starts_fresh_for_agy() {
    let entries: Vec<HistoryEntry> = (0..=RESUME_COMPACT_MAX_ENTRIES)
        .map(|_| resume_turn(RESUME_TEST_NOW - 10, 1))
        .collect();
    let action = plan_resume(
        BackendPreset::Agy,
        &entries,
        None,
        RESUME_TEST_NOW,
        RESUME_TEST_TTL,
    );
    assert!(matches!(
        action,
        ResumeAction::FreshWithCheckpoint {
            reason: "oversized",
            ..
        }
    ));
}

#[cfg(feature = "acp")]
#[test]
fn plan_resume_fresh_small_session_resumes() {
    let entries = vec![resume_turn(RESUME_TEST_NOW - 10, 20)];
    let action = plan_resume(
        BackendPreset::Agy,
        &entries,
        None,
        RESUME_TEST_NOW,
        RESUME_TEST_TTL,
    );
    assert_eq!(action, ResumeAction::Resume);
}

#[cfg(feature = "acp")]
#[test]
fn plan_resume_zero_ttl_disables_stale_check() {
    let entries = vec![resume_turn(RESUME_TEST_NOW - 200_000, 20)];
    let action = plan_resume(BackendPreset::Agy, &entries, None, RESUME_TEST_NOW, 0);
    assert_eq!(action, ResumeAction::Resume);
}

#[tokio::test]
async fn probe_subdir_validates_dirs_files_missing_and_escapes() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("ws");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(root.join("proj/nested")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(root.join("notes.txt"), "hello").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, root.join("sym_out")).unwrap();
        std::os::unix::fs::symlink(root.join("proj"), root.join("sym_in")).unwrap();
    }

    let mut cfg = test_worker_config(root.clone(), PermissionMode::AutoRead);
    // ProbeSubdir must remain confined to root even if allow_outside_workspace is true.
    cfg.allow_outside_workspace = true;
    let (peer, task) = spawn_test_runtime(cfg).await;

    let probe = |req_id: u64, subdir: &str| {
        let peer = peer.clone();
        let subdir = subdir.to_string();
        async move {
            let val = peer
                .request(
                    PROBE_SUBDIR,
                    serde_json::to_value(ProbeSubdirParams {
                        req_id,
                        subdir,
                        create: false,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            serde_json::from_value::<ProbeSubdirResult>(val).unwrap()
        }
    };

    assert_eq!(
        probe(1, "proj/nested").await,
        ProbeSubdirResult {
            req_id: 1,
            outcome: ProbeOutcome::Ok { is_dir: true },
        }
    );
    assert_eq!(
        probe(2, "notes.txt").await,
        ProbeSubdirResult {
            req_id: 2,
            outcome: ProbeOutcome::Ok { is_dir: false },
        }
    );
    assert_eq!(
        probe(3, "missing_dir").await,
        ProbeSubdirResult {
            req_id: 3,
            outcome: ProbeOutcome::NotFound,
        }
    );
    assert_eq!(
        probe(4, "../outside").await,
        ProbeSubdirResult {
            req_id: 4,
            outcome: ProbeOutcome::OutsideRoot,
        }
    );
    assert_eq!(
        probe(5, "/etc").await,
        ProbeSubdirResult {
            req_id: 5,
            outcome: ProbeOutcome::OutsideRoot,
        }
    );
    #[cfg(unix)]
    {
        assert_eq!(
            probe(6, "sym_out").await,
            ProbeSubdirResult {
                req_id: 6,
                outcome: ProbeOutcome::OutsideRoot,
            }
        );
        assert_eq!(
            probe(7, "sym_in").await,
            ProbeSubdirResult {
                req_id: 7,
                outcome: ProbeOutcome::Ok { is_dir: true },
            }
        );
    }

    task.abort();
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn worker_tg_sink_sends_resolves_times_out_and_cleans_up() {
    use harness_agent::tools::tg_reply::TgReplySink;
    use harness_core::fleet::proto::{
        OriginRef, TG_SEND, TgSendError, TgSendOutcome, TgSendParams, TgSendResult,
    };
    use harness_core::sync::lock_or_recover;

    let origin = OriginRef::generate().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let pending: tg_relay::TgPendingMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let next_req_id = Arc::new(std::sync::atomic::AtomicU64::new(1));

    let sink = tg_relay::WorkerTgSink::new(
        origin.clone(),
        tx.clone(),
        Arc::clone(&pending),
        Arc::clone(&next_req_id),
    )
    .with_timeout(Duration::from_millis(80));

    // 1. Successful send & monotonic req_id.
    let pending_c = Arc::clone(&pending);
    let responder = tokio::spawn(async move {
        let p1 = rx.recv().await.unwrap();
        assert_eq!(p1.req_id, 1);
        assert_eq!(p1.origin, origin);
        assert_eq!(p1.text, "hello");
        tg_relay::resolve_tg_result(
            &pending_c,
            TgSendResult {
                req_id: p1.req_id,
                outcome: TgSendOutcome::Sent,
            },
        );

        let p2 = rx.recv().await.unwrap();
        assert_eq!(p2.req_id, 2);
        assert_eq!(p2.text, "rate");
        tg_relay::resolve_tg_result(
            &pending_c,
            TgSendResult {
                req_id: p2.req_id,
                outcome: TgSendOutcome::Denied {
                    reason: TgSendError::RateLimited {
                        retry_after_secs: 5,
                    },
                },
            },
        );

        // 3. Let req_id 3 time out without resolving.
        let p3 = rx.recv().await.unwrap();
        assert_eq!(p3.req_id, 3);

        // 4. Dropped future: req_id 4 is received, then sink future is aborted.
        let p4 = rx.recv().await.unwrap();
        assert_eq!(p4.req_id, 4);
    });

    assert_eq!(TgReplySink::send(&sink, "hello".to_string()).await, Ok(()));
    assert_eq!(
        TgReplySink::send(&sink, "rate".to_string()).await,
        Err(TgSendError::RateLimited {
            retry_after_secs: 5
        })
    );
    assert_eq!(
        TgReplySink::send(&sink, "slow".to_string()).await,
        Err(TgSendError::Unavailable)
    );
    assert!(lock_or_recover(&pending, "test").is_empty());

    // Dropping an in-flight future cleans up its pending entry. The long timeout ensures
    // that only the abort can end this send.
    let sink_task = tg_relay::WorkerTgSink::new(
        OriginRef::generate().unwrap(),
        tx.clone(),
        Arc::clone(&pending),
        Arc::clone(&next_req_id),
    )
    .with_timeout(Duration::from_secs(30));
    let handle = tokio::spawn(async move {
        let _ = TgReplySink::send(&sink_task, "aborted".to_string()).await;
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !lock_or_recover(&pending, "test").contains_key(&4) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request 4 must become pending");
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    assert!(lock_or_recover(&pending, "test").is_empty());

    responder.await.unwrap();

    // Closed outbound channel returns Unavailable immediately and cleans up.
    drop(tx);
    let (closed_tx, closed_rx) = mpsc::unbounded_channel::<TgSendParams>();
    drop(closed_rx);
    let closed_sink = tg_relay::WorkerTgSink::new(
        OriginRef::generate().unwrap(),
        closed_tx,
        Arc::clone(&pending),
        Arc::clone(&next_req_id),
    );
    assert_eq!(
        closed_sink.send_text("offline".to_string()).await,
        Err(TgSendError::Unavailable)
    );
    assert!(lock_or_recover(&pending, "test").is_empty());

    // End-to-end dispatch_tg_send over RpcClient duplex.
    let (w_stream, s_stream) = tokio::io::duplex(16 * 1024);
    let (w_read, w_write) = tokio::io::split(w_stream);
    let (s_read, s_write) = tokio::io::split(s_stream);
    let (w_rpc, _w_req, _w_notif) = RpcClient::spawn(w_read, w_write);
    let (_s_rpc, mut s_req, _s_notif) = RpcClient::spawn(s_read, s_write);

    let (e2e_tx, mut e2e_rx) = mpsc::unbounded_channel();
    let e2e_pending: tg_relay::TgPendingMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let e2e_sink = tg_relay::WorkerTgSink::new(
        OriginRef::generate().unwrap(),
        e2e_tx,
        Arc::clone(&e2e_pending),
        Arc::new(std::sync::atomic::AtomicU64::new(10)),
    );
    let log = WorkerLog::new();
    let pending_dispatch = Arc::clone(&e2e_pending);
    let pump = tokio::spawn(async move {
        while let Some(p) = e2e_rx.recv().await {
            tg_relay::dispatch_tg_send(&w_rpc, &pending_dispatch, &log, p).await;
        }
    });
    let server = tokio::spawn(async move {
        let req = s_req.recv().await.unwrap();
        assert_eq!(req.method, TG_SEND);
        let params: TgSendParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(params.req_id, 10);
        assert_eq!(params.text, "ping");
        let res = TgSendResult {
            req_id: params.req_id,
            outcome: TgSendOutcome::Sent,
        };
        req.responder
            .ok(serde_json::to_value(res).unwrap())
            .await
            .unwrap();
    });

    assert_eq!(e2e_sink.send_text("ping".to_string()).await, Ok(()));
    server.await.unwrap();
    drop(e2e_sink);
    pump.await.unwrap();
}

#[test]
fn effective_task_timeout_supports_zero_unlimited_and_positive_caps() {
    // Worker max_task_secs == 0 (unlimited): 0 / None disables timeout; positive stays exact.
    assert_eq!(fleet_task::effective_task_timeout_secs(Some(0), 0), None);
    assert_eq!(fleet_task::effective_task_timeout_secs(None, 0), None);
    assert_eq!(
        fleet_task::effective_task_timeout_secs(Some(3600), 0),
        Some(3600)
    );
    assert_eq!(
        fleet_task::effective_task_timeout_secs(Some(45), 0),
        Some(45)
    );

    // Worker max_task_secs > 0: explicit local ceiling still caps unlimited / larger requests.
    assert_eq!(
        fleet_task::effective_task_timeout_secs(Some(0), 600),
        Some(600)
    );
    assert_eq!(
        fleet_task::effective_task_timeout_secs(None, 600),
        Some(600)
    );
    assert_eq!(
        fleet_task::effective_task_timeout_secs(Some(3600), 600),
        Some(600)
    );
    assert_eq!(
        fleet_task::effective_task_timeout_secs(Some(120), 600),
        Some(120)
    );
}

#[cfg(feature = "acp")]
#[test]
fn worker_without_allow_outside_flag_never_grants_outside_access() {
    let params: RunTaskParams = serde_json::from_value(json!({
        "task_id": "t-escape",
        "ticket": "tk",
        "prompt": "hi",
        "subdir": "proj-a",
        "allow_outside_workspace": true,
    }))
    .expect("params with allow_outside_workspace");
    assert!(params.allow_outside_workspace);

    assert!(!scope::task_allow_outside(
        params.subdir.is_some(),
        params.allow_outside_workspace,
        false,
    ));
    assert!(!scope::task_allow_outside(
        false,
        params.allow_outside_workspace,
        false,
    ));
    assert!(scope::task_allow_outside(
        params.subdir.is_some(),
        params.allow_outside_workspace,
        true,
    ));
    assert!(!scope::task_allow_outside(true, false, true));
}

#[cfg(feature = "acp")]
#[test]
fn decide_fleet_quota_retry_enforces_typed_error_budget_and_unseen_account() {
    use fleet_task::{FleetQuotaRetryDecision, MAX_FLEET_QUOTA_RETRIES, decide_fleet_quota_retry};

    let non_quota = anyhow::anyhow!("backend crashed");
    assert_eq!(
        decide_fleet_quota_retry(&non_quota, Some("acc-1"), &[], 0),
        FleetQuotaRetryDecision::Stop
    );

    let quota_err = anyhow::Error::new(harness_agent::accounts::InBandQuotaError {
        account: Some("mustafa-gemini".to_string()),
        warning: "⚠ Individual quota reached. Resets in 2h.".to_string(),
    });
    assert_eq!(
        decide_fleet_quota_retry(&quota_err, Some("mustafa-gemini"), &[], 0),
        FleetQuotaRetryDecision::Retry {
            failed_account: Some("mustafa-gemini".to_string()),
            warning: "⚠ Individual quota reached. Resets in 2h.".to_string(),
        }
    );

    // Already seen account stops immediately instead of looping.
    assert_eq!(
        decide_fleet_quota_retry(
            &quota_err,
            Some("mustafa-gemini"),
            &["mustafa-gemini".to_string()],
            1
        ),
        FleetQuotaRetryDecision::Stop
    );

    // Exhausted retry budget stops cleanly.
    assert_eq!(
        decide_fleet_quota_retry(&quota_err, Some("efe-gemini"), &[], MAX_FLEET_QUOTA_RETRIES),
        FleetQuotaRetryDecision::Stop
    );
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn execute_fleet_task_retries_on_in_band_quota_and_succeeds_on_next_account() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let prompts_seen = Arc::new(AtomicUsize::new(0));
    let prompts_seen_srv = Arc::clone(&prompts_seen);

    let srv = tokio::spawn(async move {
        let script = [
            (
                "mustafa-gemini",
                "⚠ Individual quota reached for Gemini. Resets in 2h9m7s.",
            ),
            ("efe-gemini", "handoff completed cleanly on efe-gemini"),
        ];
        for (idx, (acct, answer)) in script.into_iter().enumerate() {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let prompts_seen_conn = Arc::clone(&prompts_seen_srv);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader);
                let mut line = String::new();
                if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let welcome = json!({
                    "type": "welcome",
                    "ok": true,
                    "backend": "agy",
                    "account": acct,
                });
                let _ = writer.write_all(format!("{welcome}\n").as_bytes()).await;
                let _ = writer.flush().await;
                loop {
                    line.clear();
                    if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                        break;
                    };
                    let Some(id) = req.get("id").cloned() else {
                        continue;
                    };
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" => {
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "protocolVersion": 1, "agentInfo": { "name": "mock-agy" } }
                            });
                            let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                        }
                        "session/new" => {
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "sessionId": format!("fleet-sess-{idx}") }
                            });
                            let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                        }
                        "session/prompt" => {
                            prompts_seen_conn.fetch_add(1, Ordering::SeqCst);
                            let chunk = json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": format!("fleet-sess-{idx}"),
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": answer }
                                    }
                                }
                            });
                            let _ = writer.write_all(format!("{chunk}\n").as_bytes()).await;
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "stopReason": "end_turn" }
                            });
                            let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                        }
                        _ => {
                            let resp = json!({ "jsonrpc": "2.0", "id": id, "result": {} });
                            let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                        }
                    }
                    let _ = writer.flush().await;
                }
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.server = addr;
    cfg.persist_history = false;
    let (_peer, task, rt) = spawn_test_runtime_rt(cfg).await;

    let (_ctx, crx) = watch::channel(false);
    let sid_slot = Arc::new(std::sync::Mutex::new(None));
    let mut usage = None;
    let params = RunTaskParams {
        task_id: "t-quota-failover".to_string(),
        ticket: "tk-1".to_string(),
        prompt: "run handoff".to_string(),
        backend: Some("agy".to_string()),
        model: None,
        reasoning: None,
        timeout_secs: Some(15),
        show_thoughts: false,
        advisor: None,
        resume_session: None,
        subdir: None,
        scope_grants: Vec::new(),
        permission: None,
        skills: Vec::new(),
        net_policy: Default::default(),
        podman_policy: Default::default(),
        git_policy: harness_core::net_policy::GitPolicy::Off,
        podman_limits: Default::default(),
        origin: None,
        knowledge_enabled: false,
        bug_report_enabled: false,
        allow_outside_workspace: false,
        confined: false,
    };

    let (stop_reason, err_msg) =
        execute_fleet_task(&rt, params, crx, Arc::clone(&sid_slot), &mut usage).await;
    assert_eq!(stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(err_msg, None);
    assert_eq!(prompts_seen.load(Ordering::SeqCst), 2);
    assert_eq!(sid_slot.lock().unwrap().as_deref(), Some("fleet-sess-1"));

    srv.abort();
    task.abort();
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn execute_fleet_task_failover_closes_old_conn_and_retries_transient_busy() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let first_conn_closed = Arc::new(AtomicBool::new(false));
    let first_conn_closed_srv = Arc::clone(&first_conn_closed);
    let busy_rejects = Arc::new(AtomicUsize::new(0));
    let busy_rejects_srv = Arc::clone(&busy_rejects);

    let srv = tokio::spawn(async move {
        // Conn 1: murat-agy hits in-band quota, then client MUST close TCP cleanly.
        let (stream1, _) = listener.accept().await.unwrap();
        let closed_flag = Arc::clone(&first_conn_closed_srv);
        tokio::spawn(async move {
            let (reader, mut writer) = stream1.into_split();
            let mut lines = BufReader::new(reader);
            let mut line = String::new();
            if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let welcome = json!({
                "type": "welcome",
                "ok": true,
                "backend": "agy",
                "account": "murat-agy",
            });
            let _ = writer.write_all(format!("{welcome}\n").as_bytes()).await;
            let _ = writer.flush().await;
            loop {
                line.clear();
                match lines.read_line(&mut line).await {
                    Ok(0) | Err(_) => {
                        closed_flag.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => {}
                }
                let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                    break;
                };
                let Some(id) = req.get("id").cloned() else {
                    continue;
                };
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "protocolVersion": 1, "agentInfo": { "name": "mock-agy" } }
                        });
                        let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                    "session/new" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "sessionId": "fleet-sess-busy-0" }
                        });
                        let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                    "session/prompt" => {
                        let chunk = json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "fleet-sess-busy-0",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "⚠ Individual quota reached. Resets in 1h54m." }
                                }
                            }
                        });
                        let _ = writer.write_all(format!("{chunk}\n").as_bytes()).await;
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "stopReason": "end_turn" }
                        });
                        let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                    _ => {
                        let resp = json!({ "jsonrpc": "2.0", "id": id, "result": {} });
                        let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                }
                let _ = writer.flush().await;
            }
        });

        // Conn 2: transient `busy` rejection while previous slot is settling.
        let (stream2, _) = listener.accept().await.unwrap();
        busy_rejects_srv.fetch_add(1, Ordering::SeqCst);
        {
            let (reader, mut writer) = stream2.into_split();
            let mut lines = BufReader::new(reader);
            let mut line = String::new();
            let _ = lines.read_line(&mut line).await;
            let reject = json!({ "type": "welcome", "ok": false, "error": "busy" });
            let _ = writer.write_all(format!("{reject}\n").as_bytes()).await;
            let _ = writer.flush().await;
        }

        // Conn 3: failover reconnect succeeds on efe-gemini.
        let (stream3, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream3.into_split();
        let mut lines = BufReader::new(reader);
        let mut line = String::new();
        if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let welcome = json!({
            "type": "welcome",
            "ok": true,
            "backend": "agy",
            "account": "efe-gemini",
        });
        let _ = writer.write_all(format!("{welcome}\n").as_bytes()).await;
        let _ = writer.flush().await;
        loop {
            line.clear();
            if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                break;
            }
            let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                break;
            };
            let Some(id) = req.get("id").cloned() else {
                continue;
            };
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "initialize" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "protocolVersion": 1, "agentInfo": { "name": "mock-agy" } }
                    });
                    let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                }
                "session/new" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "sessionId": "fleet-sess-busy-1" }
                    });
                    let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                }
                "session/prompt" => {
                    let chunk = json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "fleet-sess-busy-1",
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": "recovered after busy" }
                            }
                        }
                    });
                    let _ = writer.write_all(format!("{chunk}\n").as_bytes()).await;
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "stopReason": "end_turn" }
                    });
                    let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                }
                _ => {
                    let resp = json!({ "jsonrpc": "2.0", "id": id, "result": {} });
                    let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                }
            }
            let _ = writer.flush().await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_worker_config(dir.path().to_path_buf(), PermissionMode::AutoRead);
    cfg.server = addr;
    cfg.persist_history = false;
    let (_peer, task, rt) = spawn_test_runtime_rt(cfg).await;

    let (_ctx, crx) = watch::channel(false);
    let sid_slot = Arc::new(std::sync::Mutex::new(None));
    let mut usage = None;
    let params = RunTaskParams {
        task_id: "t-busy-failover".to_string(),
        ticket: "tk-busy".to_string(),
        prompt: "run handoff".to_string(),
        backend: Some("agy".to_string()),
        model: None,
        reasoning: None,
        timeout_secs: Some(15),
        show_thoughts: false,
        advisor: None,
        resume_session: None,
        subdir: None,
        scope_grants: Vec::new(),
        permission: None,
        skills: Vec::new(),
        net_policy: Default::default(),
        podman_policy: Default::default(),
        git_policy: harness_core::net_policy::GitPolicy::Off,
        podman_limits: Default::default(),
        origin: None,
        knowledge_enabled: false,
        bug_report_enabled: false,
        allow_outside_workspace: false,
        confined: false,
    };

    let (stop_reason, err_msg) =
        execute_fleet_task(&rt, params, crx, Arc::clone(&sid_slot), &mut usage).await;
    assert_eq!(stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(err_msg, None);
    assert_eq!(busy_rejects.load(Ordering::SeqCst), 1);
    assert!(
        first_conn_closed.load(Ordering::SeqCst),
        "first remote session TCP connection must be closed on shutdown before failover"
    );
    assert_eq!(
        sid_slot.lock().unwrap().as_deref(),
        Some("fleet-sess-busy-1")
    );

    srv.abort();
    task.abort();
}

#[cfg(feature = "acp")]
fn confined_params(subdir: Option<&str>) -> RunTaskParams {
    let mut params: RunTaskParams = serde_json::from_value(json!({
        "task_id": "t-confined",
        "ticket": "tk",
        "prompt": "hi",
        "confined": true,
    }))
    .expect("minimal params");
    params.subdir = subdir.map(str::to_string);
    params
}

#[cfg(feature = "acp")]
#[test]
fn confined_task_requires_a_subdir_and_bwrap() {
    let err = check_confined_task(&confined_params(None), true).unwrap_err();
    assert!(err.contains("project subdir is required"), "{err}");
    let err = check_confined_task(&confined_params(Some("users/a")), false).unwrap_err();
    assert!(err.contains("requires bubblewrap"), "{err}");
    assert!(check_confined_task(&confined_params(Some("users/a")), true).is_ok());

    let mut open = confined_params(None);
    open.confined = false;
    assert!(check_confined_task(&open, false).is_ok());
}

#[cfg(feature = "acp")]
#[test]
fn confined_task_drops_subagent_and_ignores_allow_outside() {
    let mut tools: Vec<String> = ["ls", "read", "edit", "search", "shell", "subagent", "fleet"]
        .map(str::to_string)
        .to_vec();
    restrict_task_tools(&mut tools, true, false);
    assert_eq!(tools, ["ls", "read", "edit", "search", "shell"]);

    let dir = tempfile::tempdir().unwrap();
    let mut params = confined_params(Some("users/a"));
    params.allow_outside_workspace = true;
    params.git_policy = harness_core::net_policy::GitPolicy::On;
    let scope = build_task_scope(&params);
    assert_eq!(scope.git_policy(), harness_core::net_policy::GitPolicy::Off);
    let guard = WorkspaceGuard::with_scope(dir.path().to_path_buf(), true, scope).unwrap();
    assert!(guard.confined());
    assert!(!guard.allow_outside());
}

#[cfg(unix)]
#[test]
fn files_write_with_subdir_cannot_leave_it_through_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("users/a");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, project.join("uploads")).unwrap();
    // The worker itself may write anywhere; a subdir write still may not.
    let worker = WorkspaceGuard::new(dir.path().to_path_buf(), true).unwrap();
    let guard = files_write_guard(&worker, Some("users/a")).unwrap();

    let params = |path: &str| -> FileWriteParams {
        serde_json::from_value(json!({
            "upload_id": "u1",
            "path": path,
            "offset": 0,
            "b64": "aGk=",
            "final_chunk": true,
            "mkdir": true,
            // sha256("hi"), required on the final chunk
            "sha256": "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4",
            "subdir": "users/a",
        }))
        .unwrap()
    };
    let Err((_, msg)) = files_write_blocking(&guard, None, params("uploads/f.txt")) else {
        panic!("a symlinked directory must not redirect the write");
    };
    assert!(msg.contains("escapes workspace root"), "{msg}");
    assert!(!outside.join("f.txt").exists());

    if let Err((_, msg)) = files_write_blocking(&guard, None, params("in/deep/f.txt")) {
        panic!("a normal nested write must succeed: {msg}");
    }
    assert_eq!(
        std::fs::read_to_string(project.join("in/deep/f.txt")).unwrap(),
        "hi"
    );

    let Err((_, msg)) = files_write_guard(&worker, Some("../outside")) else {
        panic!("`..` must be refused");
    };
    assert!(msg.contains("without `..`"), "{msg}");
}

#[test]
fn agents_snapshot_serde_round_trip_and_missing_optional_fields() {
    use harness_core::fleet::proto::{AgentNode, AgentsSnapshot, MAX_AGENT_NODES, METHOD_AGENTS};

    assert_eq!(METHOD_AGENTS, "fleet/agents");
    assert_eq!(MAX_AGENT_NODES, 64);

    let minimal_json = r#"{"id":"manager","role":"middle_manager"}"#;
    let minimal: AgentNode = serde_json::from_str(minimal_json).unwrap();
    assert_eq!(minimal.id, "manager");
    assert_eq!(minimal.parent_id, None);
    assert_eq!(minimal.role, "middle_manager");
    assert_eq!(minimal.backend, "");
    assert_eq!(minimal.model, None);
    assert_eq!(minimal.account, None);
    assert_eq!(minimal.current_tool, None);
    assert_eq!(minimal.step, None);
    assert!(!minimal.finished);
    assert_eq!(minimal.elapsed_ms, 0);
    assert_eq!(minimal.idle_ms, 0);

    let minimal_ser = serde_json::to_value(&minimal).unwrap();
    assert!(minimal_ser.get("parent_id").is_none());
    assert!(minimal_ser.get("model").is_none());
    assert!(minimal_ser.get("account").is_none());
    assert!(minimal_ser.get("current_tool").is_none());
    assert!(minimal_ser.get("step").is_none());

    let snap = AgentsSnapshot {
        task_id: "task-serde".to_string(),
        nodes: vec![
            minimal,
            AgentNode {
                id: "sub-1".to_string(),
                parent_id: Some("manager".to_string()),
                role: "coder".to_string(),
                backend: "claude".to_string(),
                model: Some("sonnet".to_string()),
                account: Some("acct-a".to_string()),
                current_tool: Some("edit".to_string()),
                step: Some("tool".to_string()),
                finished: false,
                elapsed_ms: 420,
                idle_ms: 15,
            },
        ],
    };
    let encoded = serde_json::to_string(&snap).unwrap();
    let decoded: AgentsSnapshot = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, snap);
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn agents_reporter_debounces_bursts_heartbeats_when_idle_and_stops_cleanly() {
    use harness_agent::tools::agent_tracker::AgentTracker;
    use harness_core::fleet::proto::{AgentsSnapshot, METHOD_AGENTS};

    assert_eq!(fleet_task::AGENTS_DEBOUNCE, Duration::from_secs(2));
    assert_eq!(fleet_task::AGENTS_HEARTBEAT, Duration::from_secs(15));

    let (w_stream, s_stream) = tokio::io::duplex(64 * 1024);
    let (w_read, w_write) = tokio::io::split(w_stream);
    let (s_read, s_write) = tokio::io::split(s_stream);
    let (w_rpc, _w_req, _w_notif) = RpcClient::spawn(w_read, w_write);
    let (_s_rpc, _s_req, mut s_notif) = RpcClient::spawn(s_read, s_write);

    let tracker = AgentTracker::new("t-rep");
    let manager =
        tracker.register_manager("middle_manager", "claude", Some("opus"), Some("acct-1"));
    let (stop_tx, stop_rx) = watch::channel(false);

    let reporter_task = tokio::spawn(fleet_task::run_agents_reporter_with_intervals(
        w_rpc,
        Arc::clone(&tracker),
        stop_rx,
        Duration::from_millis(80),
        Duration::from_millis(240),
    ));

    // Initial snapshot arrives immediately on startup.
    let first = tokio::time::timeout(Duration::from_secs(1), s_notif.recv())
        .await
        .expect("initial fleet/agents notification")
        .expect("notification stream open");
    assert_eq!(first.method, METHOD_AGENTS);
    let first_snap: AgentsSnapshot = serde_json::from_value(first.params).unwrap();
    assert_eq!(first_snap.task_id, "t-rep");
    assert_eq!(first_snap.nodes.len(), 1);
    assert_eq!(first_snap.nodes[0].id, "manager");
    assert_eq!(first_snap.nodes[0].role, "middle_manager");
    assert_eq!(first_snap.nodes[0].account.as_deref(), Some("acct-1"));

    // Rapid burst of updates within the debounce window coalesces into a single snapshot.
    manager.set_session_info(Some("claude"), Some("opus-4"), Some(Some("acct-2")));
    manager.tool_started("subagent");
    let child =
        tracker.register_subagent(Some(manager.id()), "coder", "codex", Some("gpt-5"), None);

    assert!(
        tokio::time::timeout(Duration::from_millis(30), s_notif.recv())
            .await
            .is_err(),
        "debounce must suppress immediate flood notifications"
    );

    let second = tokio::time::timeout(Duration::from_secs(1), s_notif.recv())
        .await
        .expect("debounced fleet/agents notification")
        .expect("notification stream open");
    assert_eq!(second.method, METHOD_AGENTS);
    let second_snap: AgentsSnapshot = serde_json::from_value(second.params).unwrap();
    assert_eq!(second_snap.nodes.len(), 2);
    let mgr_node = second_snap
        .nodes
        .iter()
        .find(|n| n.id == "manager")
        .unwrap();
    assert_eq!(mgr_node.account.as_deref(), Some("acct-2"));
    assert_eq!(mgr_node.current_tool.as_deref(), Some("subagent"));
    assert_eq!(mgr_node.step.as_deref(), Some("tool"));
    let child_node = second_snap
        .nodes
        .iter()
        .find(|n| n.id == child.id())
        .unwrap();
    assert_eq!(child_node.parent_id.as_deref(), Some("manager"));
    assert_eq!(child_node.role, "coder");

    // When nothing further changes, a heartbeat notification is sent on schedule.
    let heartbeat = tokio::time::timeout(Duration::from_secs(1), s_notif.recv())
        .await
        .expect("idle heartbeat notification")
        .expect("notification stream open");
    assert_eq!(heartbeat.method, METHOD_AGENTS);
    let hb_snap: AgentsSnapshot = serde_json::from_value(heartbeat.params).unwrap();
    assert_eq!(hb_snap.nodes.len(), 2);

    drop(child);
    let _ = stop_tx.send(true);
    tokio::time::timeout(Duration::from_millis(500), reporter_task)
        .await
        .expect("reporter stops promptly when signalled")
        .expect("reporter task must not panic");
}

#[cfg(feature = "acp")]
#[tokio::test]
async fn fleet_event_pump_feeds_manager_node_and_waiting_step() {
    use harness_agent::tools::agent_tracker::AgentTracker;
    use tokio::sync::oneshot;

    let (w_stream, s_stream) = tokio::io::duplex(64 * 1024);
    let (w_read, w_write) = tokio::io::split(w_stream);
    let (s_read, s_write) = tokio::io::split(s_stream);
    let (w_rpc, _w_req, _w_notif) = RpcClient::spawn(w_read, w_write);
    let (_s_rpc, mut s_req, mut s_notif) = RpcClient::spawn(s_read, s_write);

    let tracker = AgentTracker::new("t-pump");
    let manager = tracker.register_manager("middle_manager", "claude", None, None);
    let mut rev_rx = tracker.subscribe();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let pump_task = tokio::spawn(fleet_task::pump_fleet_events(
        ev_rx,
        w_rpc,
        "t-pump".to_string(),
        WorkerLog::new(),
        false,
        true,
        5,
        manager.handle(),
    ));

    // Hidden thought still promotes starting -> thinking without leaking thought text.
    ev_tx
        .send(HarnessEvent::ThoughtChunk("private reasoning".to_string()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), rev_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tracker.snapshot()[0].step.as_deref(), Some("thinking"));

    ev_tx
        .send(HarnessEvent::ToolCall {
            id: "c1".to_string(),
            title: "mcp__mini-harness__read(path=\"/secret/file\")".to_string(),
            status: "in_progress".to_string(),
        })
        .unwrap();
    ev_tx
        .send(HarnessEvent::Status(
            "Remote account switched from `acct-old` to `acct-remote` (claude)".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(HarnessEvent::Status(
            "Model changed to claude-opus-4-6".to_string(),
        ))
        .unwrap();

    // Expect ToolCall -> fleet/event notification (ThoughtChunk was skipped by show_thoughts=false).
    let tool_notif = tokio::time::timeout(Duration::from_secs(1), s_notif.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tool_notif.method, "fleet/event");

    // PermissionPrompt holds step at "waiting" while server request is unanswered.
    let (reply_tx, reply_rx) = oneshot::channel();
    ev_tx
        .send(HarnessEvent::PermissionPrompt(PendingPermission {
            title: "edit".to_string(),
            kind: Some("edit".to_string()),
            summary: "edit file".to_string(),
            options: vec![PermissionOption {
                option_id: "opt-1".to_string(),
                name: "Allow once".to_string(),
                kind: "allow_once".to_string(),
            }],
            input: Value::Null,
            reply: reply_tx,
        }))
        .unwrap();

    let req = tokio::time::timeout(Duration::from_secs(1), s_req.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(req.method, "fleet/permission_request");
    {
        let snap = tracker.snapshot();
        assert_eq!(snap[0].step.as_deref(), Some("waiting"));
        assert_eq!(snap[0].current_tool.as_deref(), Some("read"));
        assert_eq!(snap[0].account.as_deref(), Some("acct-remote"));
        assert_eq!(snap[0].model.as_deref(), Some("claude-opus-4-6"));
    }

    req.responder
        .ok(json!({ "decision": "allow" }))
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), reply_rx)
            .await
            .unwrap()
            .unwrap(),
        PermissionDecision::SelectOption("opt-1".to_string())
    );

    ev_tx
        .send(HarnessEvent::HarnessToolExecuted {
            name: "read".to_string(),
            summary: "secret output".to_string(),
            is_error: false,
        })
        .unwrap();
    drop(ev_tx);
    tokio::time::timeout(Duration::from_secs(1), pump_task)
        .await
        .unwrap()
        .unwrap();

    // The spawned approval task drops its WaitingGuard right after sending the reply.
    while tracker.snapshot()[0].step.as_deref() != Some("thinking") {
        tokio::time::timeout(Duration::from_secs(1), rev_rx.changed())
            .await
            .unwrap()
            .unwrap();
    }
    let final_snap = tracker.snapshot();
    assert_eq!(final_snap[0].current_tool, None);
    assert_eq!(final_snap[0].step.as_deref(), Some("thinking"));
}
