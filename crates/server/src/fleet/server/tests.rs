use super::*;
use crate::fleet::proto::METHOD_TOOL_PREFLIGHT_V1;
use crate::fleet::proto::WorkerCaps;
use tokio::io::{AsyncBufReadExt, BufReader, duplex};

#[test]
fn revoking_a_token_cancels_its_running_tasks_g12() {
    let state = FleetState::new(FleetServerConfig::default(), None);
    let insert_task = |id: &str, worker: &str, token_id: &str| {
        let (events_tx, _events_rx) = mpsc::channel(4);
        let (done_tx, _done_rx) = oneshot::channel();
        let (kill_tx, kill_rx) = watch::channel(false);
        state.tasks.lock().unwrap().insert(
            id.to_string(),
            TaskEntry {
                worker_id: worker.to_string(),
                worker_conn_id: 1,
                token_id: token_id.to_string(),
                token_name: token_id.to_string(),
                ticket: "t".to_string(),
                owner: TaskOwner::Ctl(1),
                first_slot: None,
                acp_count: Arc::new(AtomicUsize::new(0)),
                slot_freed: Arc::new(Notify::new()),
                acp_kills: vec![kill_tx],
                events: events_tx,
                done: Some(done_tx),
                dropped: Arc::new(AtomicU64::new(0)),
                project_id: None,
                agents: None,
            },
        );
        kill_rx
    };

    let mine = insert_task("t-mine", "w1", "tok-a");
    let other = insert_task("t-other", "w1", "tok-b");

    let cancelled = state.cancel_tasks_of_token("tok-a");
    assert_eq!(cancelled, 1);
    assert!(*mine.borrow(), "own task must be killed");
    assert!(!*other.borrow(), "other token's task must be untouched");

    // Unknown token cancels nothing.
    assert_eq!(state.cancel_tasks_of_token("tok-none"), 0);
}

#[test]
fn enroll_attempts_are_rate_limited_per_ip_g10() {
    let state = FleetState::new(FleetServerConfig::default(), None);
    let ip: IpAddr = "192.0.2.7".parse().unwrap();
    let other: IpAddr = "192.0.2.8".parse().unwrap();

    for _ in 0..FleetState::MAX_ENROLL_ATTEMPTS_PER_MIN {
        assert!(state.check_enroll_rate(ip));
    }
    assert!(!state.check_enroll_rate(ip), "budget must be exhausted");
    // Another IP is unaffected.
    assert!(state.check_enroll_rate(other));
}

#[test]
fn truncate_utf8_bounded_limits_bytes_and_keeps_chars_g11() {
    assert_eq!(truncate_utf8_bounded("hello", 100), "hello");
    assert_eq!(truncate_utf8_bounded("hello", 4), "hell…");
    // Multi-byte characters are never split.
    let s = "ääää";
    let out = truncate_utf8_bounded(s, 3);
    assert!(out.chars().count() <= 2);
    assert!(out.ends_with('…'));
    assert_eq!(truncate_utf8_bounded("", 10), "");
}

#[test]
fn scope_files_actions_are_separate_and_empty_is_allow_all() {
    let scope = |actions: &[&str]| TokenScope {
        actions: actions.iter().map(ToString::to_string).collect(),
        ..TokenScope::default()
    };
    let p = json!({});
    let read = ["fleet/files_list", "fleet/files_stat", "fleet/files_read"];
    let files = scope(&["files"]);
    for m in read {
        assert!(scope_check_action(Some(&files), m, &p).is_none(), "{m}");
    }
    let denied = scope_check_action(Some(&files), "fleet/files_write", &p).unwrap();
    assert_eq!(denied.0, ERR_DENIED);
    assert!(denied.1.contains("files.write"));

    let write = scope(&["files.write"]);
    assert!(scope_check_action(Some(&write), "fleet/files_write", &p).is_none());
    for m in read {
        assert!(scope_check_action(Some(&write), m, &p).is_some(), "{m}");
    }
    // Existing scoped tokens (no file actions) gain nothing.
    let legacy = scope(&["list", "exec", "tool", "prompt", "cancel"]);
    assert!(scope_check_action(Some(&legacy), "fleet/files_read", &p).is_some());
    assert!(scope_check_action(Some(&legacy), "fleet/files_write", &p).is_some());
    // Unrestricted (empty actions / no scope) stays allow-all.
    assert!(scope_check_action(Some(&scope(&[])), "fleet/files_write", &p).is_none());
    assert!(scope_check_action(None, "fleet/files_write", &p).is_none());
}

#[test]
fn scope_tool_action_is_read_only_and_mutating_tools_have_own_actions_g6() {
    let scope = |actions: &[&str]| TokenScope {
        actions: actions.iter().map(ToString::to_string).collect(),
        ..TokenScope::default()
    };
    let tool_req = |name: &str| json!({ "name": name });

    // A `tool`-scoped token may call only the read-only tools...
    let tool_only = scope(&["tool"]);
    for name in ["ls", "read", "search"] {
        assert!(
            scope_check_action(Some(&tool_only), "fleet/tool", &tool_req(name)).is_none(),
            "tool scope must allow read-only tool `{name}`"
        );
    }
    // ...and must NOT reach the mutating tools that previously rode on `tool`.
    for name in ["edit", "subagent", "shell"] {
        let denied = scope_check_action(Some(&tool_only), "fleet/tool", &tool_req(name))
            .unwrap_or_else(|| panic!("tool scope must deny `{name}`"));
        assert_eq!(denied.0, ERR_DENIED, "{name}");
    }

    // The dedicated actions unlock exactly their tool.
    let edit_only = scope(&["edit"]);
    assert!(scope_check_action(Some(&edit_only), "fleet/tool", &tool_req("edit")).is_none());
    assert!(scope_check_action(Some(&edit_only), "fleet/tool", &tool_req("shell")).is_some());
    assert!(scope_check_action(Some(&edit_only), "fleet/tool", &tool_req("ls")).is_some());

    let sub_only = scope(&["subagent"]);
    assert!(scope_check_action(Some(&sub_only), "fleet/tool", &tool_req("subagent")).is_none());
    assert!(scope_check_action(Some(&sub_only), "fleet/tool", &tool_req("edit")).is_some());

    // Empty actions (legacy allow-all tokens) keep working for every tool.
    for name in ["ls", "read", "search", "edit", "subagent", "shell"] {
        assert!(
            scope_check_action(Some(&scope(&[])), "fleet/tool", &tool_req(name)).is_none(),
            "allow-all scope must keep permitting `{name}`"
        );
        assert!(scope_check_action(None, "fleet/tool", &tool_req(name)).is_none());
    }
}

#[test]
fn scope_files_actions_validate_in_tokens() {
    let ok = TokenScope {
        actions: vec!["Files".into(), "files.write".into()],
        ..TokenScope::default()
    }
    .normalized()
    .unwrap()
    .unwrap();
    assert_eq!(ok.actions, vec!["files", "files.write"]);
}

#[test]
fn b64_decoded_len_matches_decoder() {
    for n in 0..40usize {
        let data = vec![7u8; n];
        assert_eq!(b64_decoded_len(&b64_encode(&data)), n as u64);
    }
}

fn test_worker_hello(id: &str, nonce: &str, token: Option<&str>) -> WorkerHello {
    WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token: token.map(ToString::to_string),
        id: id.to_string(),
        nonce: nonce.to_string(),
        version: "0.1.0".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        hostname: "node-a".to_string(),
        cwd: "/work".to_string(),
        tags: vec!["gpu".to_string()],
        permission: "auto-read".to_string(),
        allow_outside_workspace: false,
        caps: WorkerCaps {
            subdir: false,
            scope: false,
            backends: Vec::new(),
            tools: vec!["ls".into(), "read".into(), "shell".into()],
            prompt: true,
            max_tasks: 2,
            max_inflight: 4,
            control: false,
            exec_stream: false,
            shell_pty: false,
            shell_reattach: false,
            introspect: false,
            configure: false,
            remote_approval: false,
            sessions: false,
            files: false,
            upload: false,
            ed25519_auth: false,
            skills: false,
            tg_relay: false,
            knowledge_relay: false,
            probe_subdir: false,
            confined: false,
            scoped_tool_call: true,
            pre_approved_exec: false,
            task_steer: false,
        },
        auth_mode: None,
        pubkey: None,
        new_pubkey: None,
        worker_name: None,
    }
}

#[tokio::test]
async fn confined_project_is_refused_on_a_worker_without_the_capability() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let mut hello = test_worker_hello("w-old", "n-old", None);
    hello.caps.subdir = true;
    let (srv, cli) = duplex(64 * 1024);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, _cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r).lines();
    let peer: SocketAddr = "127.0.0.1:50711".parse().unwrap();
    let _worker = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), hello));
    let welcome: Welcome =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok);
    while state.worker("w-old").is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    state
        .projects
        .create(
            crate::projects::ProjectSpec::confined("u1", "U1", "w-old", "users/1", "claude"),
            "test",
        )
        .unwrap();
    let request = PromptRequest {
        selector: "w-old".to_string(),
        prompt: "work".to_string(),
        backend: None,
        model: None,
        reasoning: None,
        timeout_secs: 60,
        queue_secs: 5,
        show_thoughts: false,
        advisor: None,
        resume_session: None,
    };
    // The caller says nothing about confinement: it comes from the record.
    let project = TaskProject {
        project_id: "u1".to_string(),
        subdir: "users/1".to_string(),
        permission: PermissionMode::Ask,
        net_policy: Default::default(),
        podman_policy: Default::default(),
        git_policy: Default::default(),
        podman_limits: Default::default(),
    };
    let Err((code, msg)) = state
        .start_prompt_with(&request, TaskOwner::Admin(0), None, None, Some(project))
        .await
    else {
        panic!("a worker without `confined` must be refused");
    };
    assert_eq!(code, ERR_DENIED);
    assert!(msg.contains("missing the `confined` capability"), "{msg}");
}

#[test]
fn token_role_separation_and_loopback_rules() {
    let loopback: SocketAddr = "127.0.0.1:4000".parse().unwrap();
    let remote: SocketAddr = "10.1.2.3:4000".parse().unwrap();

    // Worker-only token configured, no ctl_token, no fallback_token:
    // - worker auth requires worker_token
    // - ctl auth NEVER accepts worker_token; only loopback allowed when no ctl/fallback
    let worker_only = FleetState::new(
        FleetServerConfig {
            worker_token: Some("wk-secret".into()),
            ctl_token: None,
            ..Default::default()
        },
        None,
    );
    assert!(worker_only.verify_worker_token(Some("wk-secret")));
    assert!(!worker_only.verify_worker_token(Some("wrong")));
    assert!(!worker_only.verify_worker_token(None));
    // G5: roles are disjoint — the worker token never doubles as a legacy client token.
    assert!(!worker_only.verify_legacy_token(Some("wk-secret")));
    assert!(!worker_only.verify_legacy_token(None));
    assert!(!worker_only.verify_ctl_token(Some("wk-secret"), remote));
    assert!(!worker_only.verify_ctl_token(None, remote));
    assert!(worker_only.verify_ctl_token(None, loopback));

    // Separate worker_token and ctl_token:
    let split_tokens = FleetState::new(
        FleetServerConfig {
            worker_token: Some("wk-secret".into()),
            ctl_token: Some("ctl-secret".into()),
            ..Default::default()
        },
        Some("fallback-secret".into()),
    );
    assert!(split_tokens.verify_worker_token(Some("wk-secret")));
    assert!(!split_tokens.verify_worker_token(Some("ctl-secret")));
    assert!(!split_tokens.verify_ctl_token(Some("wk-secret"), loopback));
    assert!(!split_tokens.verify_ctl_token(Some("wk-secret"), remote));
    assert!(!split_tokens.verify_ctl_token(Some("fallback-secret"), loopback));
    assert!(split_tokens.verify_ctl_token(Some("ctl-secret"), remote));

    // Fallback token only:
    let fb_only = FleetState::new(FleetServerConfig::default(), Some("shared".into()));
    assert!(fb_only.verify_worker_token(Some("shared")));
    assert!(fb_only.verify_ctl_token(Some("shared"), remote));
    assert!(!fb_only.verify_ctl_token(None, loopback));
    assert!(fb_only.verify_legacy_token(Some("shared")));
    assert!(!fb_only.verify_legacy_token(None));
}

/// Regression: a worker writes `fleet/exec_out` notifications immediately followed by the
/// exec_stream response. The response used to win the race against the notification task,
/// the exec entry was removed, and the already-received output was silently dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_stream_delivers_all_output_before_finalizing() {
    for with_chunks in [true, false] {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let peer: SocketAddr = "127.0.0.1:50009".parse().unwrap();
        let (srv, cli) = duplex(1 << 20);
        let (r, w) = tokio::io::split(srv);
        let (cli_r, mut cli_w) = tokio::io::split(cli);
        let mut hello = test_worker_hello("wx", "nonce-x", None);
        hello.caps.exec_stream = true;
        hello.caps.max_inflight = 16;
        let h = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), hello));

        const CHUNKS: u64 = 5;
        tokio::spawn(async move {
            let mut lines = BufReader::new(cli_r).lines();
            let _welcome = lines.next_line().await.unwrap().unwrap();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let mut out = String::new();
                if method == "ping" {
                    out = json!({"jsonrpc":"2.0","id":msg["id"],"result":{"ok":true}}).to_string();
                    out.push('\n');
                } else if method == "fleet/exec_stream" {
                    let exec_id = msg["params"]["exec_id"].as_str().unwrap().to_string();
                    for i in 0..CHUNKS {
                        out.push_str(
                            &json!({"jsonrpc":"2.0","method":"fleet/exec_out","params":{
                                "exec_id": exec_id, "stream": "stdout",
                                "b64": crate::fleet::proto::b64_encode(format!("c{i};").as_bytes()),
                            }})
                            .to_string(),
                        );
                        out.push('\n');
                    }
                    let mut result = json!({"exec_id": exec_id, "status": "ok", "exitCode": 0});
                    if with_chunks {
                        result["chunks"] = json!(CHUNKS);
                    }
                    out.push_str(
                        &json!({"jsonrpc":"2.0","id":msg["id"],"result":result}).to_string(),
                    );
                    out.push('\n');
                }
                if !out.is_empty() {
                    // One write: notifications and response arrive back-to-back.
                    cli_w.write_all(out.as_bytes()).await.unwrap();
                    cli_w.flush().await.unwrap();
                }
            }
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        let worker = state.worker("wx").expect("worker registered");
        for _round in 0..10 {
            let mut tasks = Vec::new();
            for _ in 0..16 {
                let handle = state.start_exec(
                    &worker,
                    ExecRequest {
                        command: "x".into(),
                        cwd: None,
                        timeout_ms: 5_000,
                        max_bytes: 1 << 20,
                    },
                );
                tasks.push(tokio::spawn(async move {
                    let mut handle = handle;
                    let mut got = Vec::new();
                    while let Some(ev) = handle.events.recv().await {
                        if let ExecEvent::Out { data, .. } = ev {
                            got.extend(data);
                        }
                    }
                    let res = handle.done.await.unwrap();
                    (res, String::from_utf8(got).unwrap())
                }));
            }
            let expected: String = (0..CHUNKS).map(|i| format!("c{i};")).collect();
            for t in tasks {
                let (res, out) = t.await.unwrap();
                assert_eq!(res.status, "ok");
                assert_eq!(out, expected, "with_chunks={with_chunks}");
            }
        }
        h.abort();
    }
}

#[tokio::test]
async fn worker_same_nonce_replaces_old_and_stale_cleanup_preserves_new() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let peer: SocketAddr = "127.0.0.1:50001".parse().unwrap();

    let (srv_a, cli_a) = duplex(8192);
    let (ra, wa) = tokio::io::split(srv_a);
    let (cli_ra, _cli_wa) = tokio::io::split(cli_a);
    let mut lines_a = BufReader::new(cli_ra).lines();

    let h1 = tokio::spawn(handle_worker(
        ra,
        wa,
        peer,
        Arc::clone(&state),
        test_worker_hello("w1", "nonce-1", None),
    ));
    let w1_welcome: Welcome =
        serde_json::from_str(&lines_a.next_line().await.unwrap().unwrap()).unwrap();
    assert!(w1_welcome.ok);
    let conn1 = state.workers.lock().unwrap().get("w1").unwrap().conn_id;

    // Reconnect with same nonce -> replaces conn1 cleanly.
    let (srv_b, cli_b) = duplex(8192);
    let (rb, wb) = tokio::io::split(srv_b);
    let (cli_rb, cli_wb) = tokio::io::split(cli_b);
    let mut lines_b = BufReader::new(cli_rb).lines();

    let h2 = tokio::spawn(handle_worker(
        rb,
        wb,
        peer,
        Arc::clone(&state),
        test_worker_hello("w1", "nonce-1", None),
    ));
    let w2_welcome: Welcome =
        serde_json::from_str(&lines_b.next_line().await.unwrap().unwrap()).unwrap();
    assert!(w2_welcome.ok);

    // Old connection exits; its stale conn_id cleanup must NOT remove conn2.
    h1.await.unwrap().unwrap();
    let cur_conn = state.workers.lock().unwrap().get("w1").unwrap().conn_id;
    assert_ne!(cur_conn, conn1);

    drop(cli_wb);
    drop(lines_b);
    h2.await.unwrap().unwrap();
    assert!(!state.workers.lock().unwrap().contains_key("w1"));
}

#[tokio::test]
async fn worker_different_nonce_live_old_returns_id_conflict() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let peer: SocketAddr = "127.0.0.1:50002".parse().unwrap();

    let (srv_a, cli_a) = duplex(8192);
    let (ra, wa) = tokio::io::split(srv_a);
    let (cli_ra, mut cli_wa) = tokio::io::split(cli_a);

    let h1 = tokio::spawn(handle_worker(
        ra,
        wa,
        peer,
        Arc::clone(&state),
        test_worker_hello("w1", "nonce-old", None),
    ));

    // Responder task on client side: consume welcome, then answer ping.
    let ping_responder = tokio::spawn(async move {
        let mut lines = BufReader::new(cli_ra).lines();
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome.ok);
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("ping") {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "ok": true }
                });
                let mut s = serde_json::to_string(&resp).unwrap();
                s.push('\n');
                let _ = cli_wa.write_all(s.as_bytes()).await;
                let _ = cli_wa.flush().await;
            }
        }
    });

    // Wait until w1 is registered.
    tokio::time::sleep(Duration::from_millis(30)).await;

    let (srv_b, cli_b) = duplex(8192);
    let (rb, wb) = tokio::io::split(srv_b);
    let (cli_rb, _cli_wb) = tokio::io::split(cli_b);
    let mut lines_b = BufReader::new(cli_rb).lines();

    let h2 = tokio::spawn(handle_worker(
        rb,
        wb,
        peer,
        Arc::clone(&state),
        test_worker_hello("w1", "nonce-new", None),
    ));
    let w2_welcome: Welcome =
        serde_json::from_str(&lines_b.next_line().await.unwrap().unwrap()).unwrap();
    assert!(!w2_welcome.ok);
    assert_eq!(w2_welcome.error.as_deref(), Some("id_conflict"));
    h2.await.unwrap().unwrap();

    // Old worker must still be registered.
    assert_eq!(
        state.workers.lock().unwrap().get("w1").unwrap().nonce,
        "nonce-old"
    );

    ping_responder.abort();
    drop(h1);
}

#[tokio::test]
async fn worker_different_nonce_dead_old_replaces() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let peer: SocketAddr = "127.0.0.1:50003".parse().unwrap();

    let (srv_a, cli_a) = duplex(8192);
    let (ra, wa) = tokio::io::split(srv_a);
    let (cli_ra, cli_wa) = tokio::io::split(cli_a);
    let mut lines_a = BufReader::new(cli_ra).lines();

    let h1 = tokio::spawn(handle_worker(
        ra,
        wa,
        peer,
        Arc::clone(&state),
        test_worker_hello("w1", "nonce-dead", None),
    ));
    let w1_welcome: Welcome =
        serde_json::from_str(&lines_a.next_line().await.unwrap().unwrap()).unwrap();
    assert!(w1_welcome.ok);
    let old_conn_id = state.workers.lock().unwrap().get("w1").unwrap().conn_id;

    // Close client writer so old worker's ping fails immediately.
    drop(cli_wa);
    drop(lines_a);
    h1.await.unwrap().unwrap();

    // Also test live-but-unresponsive old worker: insert dummy dead RPC or keep open without replying?
    // Above already tests EOF; let's test an open socket that immediately hits EOF on ping.
    let (srv_b, cli_b) = duplex(8192);
    let (rb, wb) = tokio::io::split(srv_b);
    let (cli_rb, cli_wb) = tokio::io::split(cli_b);
    let mut lines_b = BufReader::new(cli_rb).lines();

    let h2 = tokio::spawn(handle_worker(
        rb,
        wb,
        peer,
        Arc::clone(&state),
        test_worker_hello("w1", "nonce-fresh", None),
    ));
    let w2_welcome: Welcome =
        serde_json::from_str(&lines_b.next_line().await.unwrap().unwrap()).unwrap();
    assert!(w2_welcome.ok);
    let cur = state.workers.lock().unwrap().get("w1").unwrap().clone();
    assert_eq!(cur.nonce, "nonce-fresh");
    assert_ne!(cur.conn_id, old_conn_id);

    drop(cli_wb);
    drop(lines_b);
    h2.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_sent_request_receives_method_not_found() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let peer: SocketAddr = "127.0.0.1:50004".parse().unwrap();

    let (srv, cli) = duplex(8192);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, mut cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r).lines();

    let h = tokio::spawn(handle_worker(
        r,
        w,
        peer,
        Arc::clone(&state),
        test_worker_hello("w1", "n1", None),
    ));
    let welcome: Welcome =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok);

    let rogue_req = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "fleet/list",
        "params": {}
    });
    let mut line = serde_json::to_string(&rogue_req).unwrap();
    line.push('\n');
    cli_w.write_all(line.as_bytes()).await.unwrap();
    cli_w.flush().await.unwrap();

    let resp_line = lines.next_line().await.unwrap().unwrap();
    let resp: Value = serde_json::from_str(&resp_line).unwrap();
    assert_eq!(resp["id"], 99);
    assert_eq!(resp["error"]["code"], ERR_METHOD_NOT_FOUND);

    drop(cli_w);
    drop(lines);
    h.await.unwrap().unwrap();
}

#[test]
fn ticket_validation_limits_and_permit_release() {
    let state = FleetState::new(
        FleetServerConfig {
            max_acp: 2,
            max_acp_per_task: 2,
            ..Default::default()
        },
        None,
    );
    let first_permit = state.try_acquire_acp_slot().unwrap();
    let (events_tx, _events_rx) = mpsc::channel(8);
    let (done_tx, _done_rx) = oneshot::channel();
    state.tasks.lock().unwrap().insert(
        "t-1".to_string(),
        TaskEntry {
            worker_id: "w-alpha".to_string(),
            worker_conn_id: 1,
            token_id: "open:worker".to_string(),
            token_name: "Open (worker)".to_string(),
            ticket: "secret-ticket".to_string(),
            owner: TaskOwner::Ctl(2),
            first_slot: Some(first_permit),
            acp_count: Arc::new(AtomicUsize::new(0)),
            slot_freed: Arc::new(Notify::new()),
            acp_kills: Vec::new(),
            events: events_tx,
            done: Some(done_tx),
            dropped: Arc::new(AtomicU64::new(0)),
            project_id: None,
            agents: None,
        },
    );

    assert_eq!(
        state
            .claim_fleet_ticket("t-missing", "secret-ticket")
            .unwrap_err(),
        "invalid ticket"
    );
    assert_eq!(
        state.claim_fleet_ticket("t-1", "wrong-ticket").unwrap_err(),
        "invalid ticket"
    );

    let (scope1, p1, _k1, tid1, _tname1) =
        state.claim_fleet_ticket("t-1", "secret-ticket").unwrap();
    assert_eq!(scope1, "w-alpha");
    assert_eq!(tid1, "open:worker");
    assert_eq!(state.acp_counts(), (1, 2));

    let (scope2, p2, _k2, _tid2, _tname2) =
        state.claim_fleet_ticket("t-1", "secret-ticket").unwrap();
    assert_eq!(scope2, "w-alpha");
    assert_eq!(state.acp_counts(), (2, 2));

    // Third claim exceeds max_acp_per_task even if slots were available.
    assert_eq!(
        state
            .claim_fleet_ticket("t-1", "secret-ticket")
            .unwrap_err(),
        "busy"
    );

    drop(p2);
    assert_eq!(state.acp_counts(), (1, 2));
    // Dropping a finished subagent releases its per-task slot so sequential subagents succeed.
    let (scope3, p3, _k3, _tid3, _tname3) =
        state.claim_fleet_ticket("t-1", "secret-ticket").unwrap();
    assert_eq!(scope3, "w-alpha");
    assert_eq!(state.acp_counts(), (2, 2));
    drop(p3);
    assert_eq!(state.acp_counts(), (1, 2));
    drop(p1);
    assert_eq!(state.acp_counts(), (0, 2));
}

#[tokio::test]
async fn claim_fleet_ticket_wait_recovers_when_previous_slot_releases() {
    let state = Arc::new(FleetState::new(
        FleetServerConfig {
            max_acp: 2,
            max_acp_per_task: 1,
            ..FleetServerConfig::default()
        },
        None,
    ));
    let first_permit = state.acp_slots.clone().try_acquire_owned().unwrap();
    let (events_tx, _events_rx) = mpsc::channel(8);
    let (done_tx, _done_rx) = oneshot::channel();
    state.tasks.lock().unwrap().insert(
        "t-failover".to_string(),
        TaskEntry {
            worker_id: "w-alpha".to_string(),
            worker_conn_id: 1,
            token_id: "open:worker".to_string(),
            token_name: "Open (worker)".to_string(),
            ticket: "secret-ticket".to_string(),
            owner: TaskOwner::Ctl(2),
            first_slot: Some(first_permit),
            acp_count: Arc::new(AtomicUsize::new(0)),
            slot_freed: Arc::new(Notify::new()),
            acp_kills: Vec::new(),
            events: events_tx,
            done: Some(done_tx),
            dropped: Arc::new(AtomicU64::new(0)),
            project_id: None,
            agents: None,
        },
    );

    let (_, p1, _, _, _) = state
        .claim_fleet_ticket("t-failover", "secret-ticket")
        .unwrap();
    assert_eq!(
        state
            .claim_fleet_ticket("t-failover", "secret-ticket")
            .unwrap_err(),
        "busy"
    );

    // Simulate old session tearing down 40ms later (e.g. quota failover reconnect).
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        drop(p1);
    });

    let (scope, p2, _, _, _) = state
        .claim_fleet_ticket_wait("t-failover", "secret-ticket", Duration::from_secs(2))
        .await
        .expect("claim_fleet_ticket_wait should succeed once previous slot drops");
    assert_eq!(scope, "w-alpha");
    assert_eq!(state.acp_counts(), (1, 2));
    drop(p2);
    assert_eq!(state.acp_counts(), (0, 2));
}

#[tokio::test]
async fn active_task_guard_drop_clamps_stale_health_acp_tasks() {
    let (a, _b) = duplex(1024);
    let (ar, aw) = tokio::io::split(a);
    let (rpc, _req, _notif) = RpcClient::spawn_with_limit(ar, aw, 64 * 1024);
    let hello = test_worker_hello("w-health", "n-health", None);
    let worker = Arc::new(WorkerHandle {
        info: WorkerInfo::from_hello(&hello, "127.0.0.1:1234"),
        nonce: hello.nonce,
        conn_id: 1,
        token_id: "tok".into(),
        token_name: "tok".into(),
        rpc,
        inflight: Arc::new(Semaphore::new(1)),
        active_tasks: AtomicUsize::new(1),
        missed_pings: AtomicU32::new(0),
        rtt_ms: AtomicU32::new(RTT_UNSET),
        connected_at: Instant::now(),
        kill: watch::channel(false).0,
        tags: std::sync::RwLock::new(vec![]),
        caps: std::sync::RwLock::new(hello.caps.clone()),
        draining: AtomicBool::new(false),
        disc_reason: std::sync::Mutex::new(None),
        health: std::sync::Mutex::new(Some((
            WorkerHealth {
                acp_tasks: Some(1),
                ..WorkerHealth::default()
            },
            1_000,
        ))),
    });

    let guard = ActiveTaskGuard {
        worker: Arc::clone(&worker),
    };
    drop(guard);

    assert_eq!(worker.active_tasks.load(Ordering::SeqCst), 0);
    let (h, _) = worker.health_snapshot().expect("health present");
    assert_eq!(
        h.acp_tasks,
        Some(0),
        "stale health.acp_tasks must drop to 0 when active_tasks reaches 0"
    );
}

#[test]
fn cancel_task_ownership_and_expected_worker_matrix() {
    let state = FleetState::new(FleetServerConfig::default(), None);
    let insert_task = |id: &str, worker: &str, owner: TaskOwner| {
        let (events_tx, _events_rx) = mpsc::channel(4);
        let (done_tx, _done_rx) = oneshot::channel();
        let (kill_tx, kill_rx) = watch::channel(false);
        state.tasks.lock().unwrap().insert(
            id.to_string(),
            TaskEntry {
                worker_id: worker.to_string(),
                worker_conn_id: 1,
                token_id: "tok".to_string(),
                token_name: "tok".to_string(),
                ticket: "t".to_string(),
                owner,
                first_slot: None,
                acp_count: Arc::new(AtomicUsize::new(0)),
                slot_freed: Arc::new(Notify::new()),
                acp_kills: vec![kill_tx],
                events: events_tx,
                done: Some(done_tx),
                dropped: Arc::new(AtomicU64::new(0)),
                project_id: None,
                agents: None,
            },
        );
        kill_rx
    };

    let ctl_kill = insert_task("t-ctl", "w1", TaskOwner::Ctl(10));
    let adm_kill = insert_task("t-adm", "w2", TaskOwner::Admin(20));

    // G12: a ctl caller with a *different* token cannot cancel the task.
    let err = state
        .cancel_task(
            "t-ctl",
            CancelAuthority::Ctl,
            None,
            None,
            Some("other-token"),
        )
        .unwrap_err();
    assert_eq!(err.0, ERR_DENIED);
    assert!(err.1.contains("another controller token"));
    assert!(!*ctl_kill.borrow());

    // G12 (neon review): a tokenless (unauthenticated) ctl caller is denied too —
    // the ownership check fails closed when the task was started by a specific token.
    let err = state
        .cancel_task("t-ctl", CancelAuthority::Ctl, None, None, None)
        .unwrap_err();
    assert_eq!(err.0, ERR_DENIED);
    assert!(err.1.contains("another controller token"));
    assert!(!*ctl_kill.borrow());

    // Ctl authority cannot cancel an Admin task -> ERR_DENIED.
    let err = state
        .cancel_task("t-adm", CancelAuthority::Ctl, None, None, None)
        .unwrap_err();
    assert_eq!(err.0, ERR_DENIED);
    assert!(!*adm_kill.borrow());

    // AdminOperator cannot cancel a Ctl task -> ERR_DENIED.
    let err = state
        .cancel_task(
            "t-ctl",
            CancelAuthority::AdminOperator,
            None,
            Some("w1"),
            None,
        )
        .unwrap_err();
    assert_eq!(err.0, ERR_DENIED);
    assert!(!*ctl_kill.borrow());

    // expected_worker mismatch returns Ok(false) without cancelling.
    assert!(
        !state
            .cancel_task(
                "t-adm",
                CancelAuthority::AdminOperator,
                None,
                Some("w1"),
                None
            )
            .unwrap()
    );
    assert!(!*adm_kill.borrow());

    // AdminOperator can cancel an Admin task when worker matches.
    assert!(
        state
            .cancel_task(
                "t-adm",
                CancelAuthority::AdminOperator,
                None,
                Some("w2"),
                None
            )
            .unwrap()
    );
    assert!(*adm_kill.borrow());

    // AdminFull can cancel a Ctl task.
    assert!(
        state
            .cancel_task("t-ctl", CancelAuthority::AdminFull, None, Some("w1"), None)
            .unwrap()
    );
    assert!(*ctl_kill.borrow());

    // ...and so can the owning controller token (entry stays until the task finishes).
    assert!(
        state
            .cancel_task("t-ctl", CancelAuthority::Ctl, None, None, Some("tok"))
            .unwrap()
    );

    // Unknown task returns Ok(false).
    assert!(
        !state
            .cancel_task("t-missing", CancelAuthority::AdminFull, None, None, None)
            .unwrap()
    );
}

#[tokio::test]
async fn fleet_exec_audit_record_lists_matched_worker_ids() {
    use crate::fleet::audit::AuditQuery;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let peer: SocketAddr = "127.0.0.1:50010".parse().unwrap();

    // Worker side: answers `harness/tool_call` and the scoped `METHOD_TOOL_CALL_V1`
    // (`fleet/exec` is admitted as the descriptor-backed `shell` tool).
    let (srv_w, cli_w) = duplex(65536);
    let (wr, ww) = tokio::io::split(srv_w);
    let (cli_wr, mut cli_ww) = tokio::io::split(cli_w);
    let hw = tokio::spawn(handle_worker(
        wr,
        ww,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-audit", "n-audit", None),
    ));
    let worker_side = tokio::spawn(async move {
        let mut lines = BufReader::new(cli_wr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let result = match msg.get("method").and_then(Value::as_str) {
                Some("ping") => json!({ "ok": true }),
                Some("harness/tool_call") | Some(METHOD_TOOL_CALL_V1) => {
                    json!({ "output": "hi", "isError": false, "exitCode": 0 })
                }
                _ => continue,
            };
            let mut s = serde_json::to_string(
                &json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
            )
            .unwrap();
            s.push('\n');
            let _ = cli_ww.write_all(s.as_bytes()).await;
            let _ = cli_ww.flush().await;
        }
    });
    for _ in 0..100 {
        if state.workers.lock().unwrap().contains_key("w-audit") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Ctl side.
    let (srv_c, cli_c) = duplex(65536);
    let (cr, cw) = tokio::io::split(srv_c);
    let (cli_cr, mut cli_cw) = tokio::io::split(cli_c);
    let hello = CtlHello {
        msg_type: "ctl_hello".into(),
        proto: FLEET_PROTO_VERSION,
        token: None,
        client: "test".into(),
    };
    let hc = tokio::spawn(handle_ctl(
        cr,
        cw,
        "127.0.0.1:50011".parse().unwrap(),
        Arc::clone(&state),
        hello,
    ));
    let mut lines = BufReader::new(cli_cr).lines();
    let welcome: Welcome =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok);
    let req = json!({
        "jsonrpc": "2.0", "id": 7, "method": "fleet/exec",
        "params": { "selector": "tag:gpu", "command": "echo hi" }
    });
    let mut line = serde_json::to_string(&req).unwrap();
    line.push('\n');
    cli_cw.write_all(line.as_bytes()).await.unwrap();
    cli_cw.flush().await.unwrap();
    let resp = loop {
        let v: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if v.get("id") == Some(&json!(7)) {
            break v;
        }
    };
    // Wire protocol still carries the summary counters.
    assert_eq!(resp["result"]["total"], 1);
    assert_eq!(resp["result"]["ok"], 1);

    let recs = state.audit.recent(&AuditQuery {
        action_prefix: Some("fleet.exec".into()),
        ..Default::default()
    });
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].target.as_deref(), Some("tag:gpu"));
    assert_eq!(recs[0].detail["workers"], json!(["w-audit"]));
    assert!(recs[0].detail["result"].get("workers").is_none());

    drop(cli_cw);
    drop(lines);
    let _ = hc.await;
    worker_side.abort();
    hw.abort();
}

/// Spawns a worker task answering ping / tool_call; returns its join handles.
async fn spawn_test_worker(
    state: &Arc<FleetState>,
    id: &str,
    tag: &str,
    port: u16,
) -> (
    tokio::task::JoinHandle<Result<()>>,
    tokio::task::JoinHandle<()>,
) {
    let peer: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let (srv_w, cli_w) = duplex(65536);
    let (wr, ww) = tokio::io::split(srv_w);
    let (cli_wr, mut cli_ww) = tokio::io::split(cli_w);
    let mut hello = test_worker_hello(id, &format!("n-{id}"), None);
    hello.tags = vec![tag.to_string()];
    let hw = tokio::spawn(handle_worker(wr, ww, peer, Arc::clone(state), hello));
    let side = tokio::spawn(async move {
        let mut lines = BufReader::new(cli_wr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let result = match msg.get("method").and_then(Value::as_str) {
                Some("ping") => json!({ "ok": true }),
                Some("harness/tool_call") | Some(METHOD_TOOL_CALL_V1) => {
                    json!({ "output": "hi", "isError": false, "exitCode": 0 })
                }
                Some(METHOD_TOOL_PREFLIGHT_V1) => {
                    json!({ "output": "", "isError": false })
                }
                _ => continue,
            };
            let mut s = serde_json::to_string(
                &json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
            )
            .unwrap();
            s.push('\n');
            let _ = cli_ww.write_all(s.as_bytes()).await;
            let _ = cli_ww.flush().await;
        }
    });
    for _ in 0..100 {
        if state.workers.lock().unwrap().contains_key(id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (hw, side)
}

struct TestCtl {
    lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    handle: tokio::task::JoinHandle<Result<()>>,
    next_id: u64,
}

impl TestCtl {
    async fn connect(state: &Arc<FleetState>, token: &str, port: u16) -> Self {
        let (srv_c, cli_c) = duplex(65536);
        let (cr, cw) = tokio::io::split(srv_c);
        let (cli_cr, cli_cw) = tokio::io::split(cli_c);
        let hello = CtlHello {
            msg_type: "ctl_hello".into(),
            proto: FLEET_PROTO_VERSION,
            token: Some(token.to_string()),
            client: "test".into(),
        };
        let handle = tokio::spawn(handle_ctl(
            cr,
            cw,
            format!("127.0.0.1:{port}").parse().unwrap(),
            Arc::clone(state),
            hello,
        ));
        let mut lines = BufReader::new(cli_cr).lines();
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome.ok, "{welcome:?}");
        Self {
            lines,
            writer: cli_cw,
            handle,
            next_id: 1,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
        loop {
            let v: Value =
                serde_json::from_str(&self.lines.next_line().await.unwrap().unwrap()).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    }
}

#[tokio::test]
async fn effective_tags_drive_selectors_and_token_scope() {
    use crate::fleet::tokens::{CreateTokenOpts, TokenScope};
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw1, ws1) = spawn_test_worker(&state, "w-a", "web", 50201).await;
    let (hw2, ws2) = spawn_test_worker(&state, "w-b", "db", 50202).await;
    let core = state.admin_core();

    let sel = Selector::parse("tag:prod").unwrap();
    assert!(state.snapshot_workers(&sel).is_empty());

    // Add `prod` to w-a and hide w-b's `db` tag; live handles update immediately.
    let v = core
        .patch_worker("w-a", Some(&["prod".to_string()]), None, Some("n"))
        .unwrap()
        .unwrap();
    assert_eq!(v.tags, vec!["prod".to_string(), "web".to_string()]);
    core.patch_worker("w-b", None, Some(&["db".to_string()]), None)
        .unwrap();
    let ids = |s: &str| -> Vec<String> {
        let mut v: Vec<String> = state
            .snapshot_workers(&Selector::parse(s).unwrap())
            .iter()
            .map(|w| w.info.id.clone())
            .collect();
        v.sort();
        v
    };
    assert_eq!(ids("tag:prod"), vec!["w-a"]);
    assert_eq!(ids("tag:web"), vec!["w-a"]);
    assert!(ids("tag:db").is_empty());
    assert_eq!(ids("all").len(), 2);

    // A scoped ctl token sees workers through effective tags too.
    let scoped = state
        .tokens
        .create_with(
            "scoped",
            Role::Ctl,
            CreateTokenOpts {
                scope: Some(TokenScope {
                    workers: vec!["tag:prod".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let mut ctl = TestCtl::connect(&state, &scoped.secret, 50203).await;
    let r = ctl.call("fleet/list", json!({})).await;
    let ws = r["result"]["workers"].as_array().unwrap();
    assert_eq!(ws.len(), 1, "{r}");
    assert_eq!(ws[0]["id"], "w-a");
    assert_eq!(ws[0]["tags"], json!(["prod", "web"]));
    // Overrides persist across a reconnect of the same worker id.
    drop(ctl);
    for h in [&hw1, &hw2] {
        h.abort();
    }
    for h in [&ws1, &ws2] {
        h.abort();
    }
    assert_eq!(
        state.inventory.get("w-a").unwrap().effective_tags(),
        vec!["prod".to_string(), "web".to_string()]
    );
}

#[tokio::test]
async fn worker_control_rpc_updates_draining_and_requires_caps() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    // Worker without caps.control -> 409 without touching the wire.
    let (hw0, ws0) = spawn_test_worker(&state, "w-old", "x", 50301).await;
    let err = core
        .worker_control("w-old", ControlAction::Drain)
        .await
        .unwrap_err();
    assert_eq!(err.0, 409);
    assert_eq!(
        core.worker_control("nope", ControlAction::Drain)
            .await
            .unwrap_err()
            .0,
        404
    );
    hw0.abort();
    ws0.abort();

    // Worker advertising control and answering worker/control.
    let peer: SocketAddr = "127.0.0.1:50302".parse().unwrap();
    let (srv_w, cli_w) = duplex(65536);
    let (wr, ww) = tokio::io::split(srv_w);
    let (cli_wr, mut cli_ww) = tokio::io::split(cli_w);
    let mut hello = test_worker_hello("w-ctl", "n-ctl", None);
    hello.caps.control = true;
    let hw = tokio::spawn(handle_worker(wr, ww, peer, Arc::clone(&state), hello));
    let side = tokio::spawn(async move {
        let mut lines = BufReader::new(cli_wr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let result = match msg.get("method").and_then(Value::as_str) {
                Some("ping") => json!({ "pong": 1, "draining": false }),
                Some("worker/control") => {
                    let a = msg["params"]["action"].as_str().unwrap().to_string();
                    json!({ "ok": true, "action": a, "draining": a != "undrain" })
                }
                _ => continue,
            };
            let mut s = serde_json::to_string(
                &json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
            )
            .unwrap();
            s.push('\n');
            let _ = cli_ww.write_all(s.as_bytes()).await;
            let _ = cli_ww.flush().await;
        }
    });
    for _ in 0..100 {
        if state.workers.lock().unwrap().contains_key("w-ctl") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let view = |c: &AdminCore| {
        c.list_workers()
            .into_iter()
            .find(|w| w.id == "w-ctl")
            .unwrap()
    };
    assert!(view(&core).control);
    assert!(!view(&core).draining);
    core.worker_control("w-ctl", ControlAction::Drain)
        .await
        .unwrap();
    assert!(view(&core).draining);
    core.worker_control("w-ctl", ControlAction::Undrain)
        .await
        .unwrap();
    assert!(!view(&core).draining);
    hw.abort();
    side.abort();
}

#[tokio::test]
async fn scoped_ctl_token_is_limited_to_scope_workers_and_actions() {
    use crate::fleet::audit::{AuditOutcome, AuditQuery};
    use crate::fleet::tokens::{CreateTokenOpts, TokenScope};
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw1, ws1) = spawn_test_worker(&state, "w-in", "web", 50101).await;
    let (hw2, ws2) = spawn_test_worker(&state, "w-out", "db", 50102).await;

    let scoped = state
        .tokens
        .create_with(
            "scoped",
            Role::Ctl,
            CreateTokenOpts {
                ttl_secs: None,
                scope: Some(TokenScope {
                    workers: vec!["tag:web".into()],
                    actions: vec!["list".into(), "exec".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let mut ctl = TestCtl::connect(&state, &scoped.secret, 50103).await;

    // In-scope worker: allowed.
    let ok = ctl
        .call(
            "fleet/exec",
            json!({ "selector": "w-in", "command": "echo hi" }),
        )
        .await;
    assert_eq!(ok["result"]["ok"], 1, "{ok}");

    // Out-of-scope worker: denied.
    let denied = ctl
        .call(
            "fleet/exec",
            json!({ "selector": "w-out", "command": "echo hi" }),
        )
        .await;
    assert_eq!(denied["error"]["code"], ERR_DENIED, "{denied}");
    // A broad selector that also matches an out-of-scope worker is denied as a whole.
    let broad = ctl
        .call(
            "fleet/exec",
            json!({ "selector": "all", "command": "echo hi" }),
        )
        .await;
    assert_eq!(broad["error"]["code"], ERR_DENIED, "{broad}");

    // Action not in scope.
    let no_prompt = ctl
        .call(
            "fleet/prompt",
            json!({ "selector": "w-in", "prompt": "hello" }),
        )
        .await;
    assert_eq!(no_prompt["error"]["code"], ERR_DENIED, "{no_prompt}");

    // list only shows in-scope workers.
    let list = ctl.call("fleet/list", json!({ "selector": "all" })).await;
    let ids: Vec<&str> = list["result"]["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["w-in"]);

    let recs = state.audit.recent(&AuditQuery {
        action_prefix: Some("fleet.exec".into()),
        ..Default::default()
    });
    assert_eq!(
        recs.iter()
            .filter(|r| r.outcome == AuditOutcome::Denied)
            .count(),
        2,
        "{recs:?}"
    );
    assert_eq!(
        recs.iter()
            .filter(|r| r.outcome == AuditOutcome::Ok)
            .count(),
        1
    );
    let prompt_recs = state.audit.recent(&AuditQuery {
        action_prefix: Some("fleet.prompt".into()),
        ..Default::default()
    });
    assert_eq!(prompt_recs.len(), 1, "no prompt.start for denied action");
    assert_eq!(prompt_recs[0].outcome, AuditOutcome::Denied);

    ctl.handle.abort();
    for h in [hw1, hw2] {
        h.abort();
    }
    ws1.abort();
    ws2.abort();
}

#[tokio::test]
async fn fleet_tool_shell_requires_exec_and_tool_allowlist_is_enforced() {
    use crate::fleet::audit::{AuditOutcome, AuditQuery};
    use crate::fleet::tokens::{CreateTokenOpts, TokenScope};
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw, ws) = spawn_test_worker(&state, "w-1", "web", 50301).await;
    let mk = |name: &str, actions: &[&str], tools: &[&str]| {
        state
            .tokens
            .create_with(
                name,
                Role::Ctl,
                CreateTokenOpts {
                    scope: Some(TokenScope {
                        actions: actions.iter().map(|s| s.to_string()).collect(),
                        tools: tools.iter().map(|s| s.to_string()).collect(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap()
    };
    let shell = json!({ "selector": "w-1", "name": "shell", "arguments": { "command": "id" } });
    let read = json!({ "selector": "w-1", "name": "read", "arguments": { "path": "a" } });
    let edit = json!({ "selector": "w-1", "name": "edit", "arguments": {} });

    // actions [list, tool] without exec: shell is denied, read is allowed.
    let no_exec = mk("no-exec", &["list", "tool"], &[]);
    let mut ctl = TestCtl::connect(&state, &no_exec.secret, 50302).await;
    let r = ctl.call("fleet/tool", shell.clone()).await;
    assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
    assert!(r["error"]["message"].as_str().unwrap().contains("exec"));
    let mixed_case = json!({ "selector": "w-1", "name": " Shell ", "arguments": {} });
    let r = ctl.call("fleet/tool", mixed_case).await;
    assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
    let r = ctl.call("fleet/tool", read.clone()).await;
    assert_eq!(r["result"]["ok"], 1, "{r}");
    ctl.handle.abort();

    // actions [tool, exec]: shell allowed.
    let with_exec = mk("with-exec", &["tool", "exec"], &[]);
    let mut ctl = TestCtl::connect(&state, &with_exec.secret, 50303).await;
    let r = ctl.call("fleet/tool", shell.clone()).await;
    assert_eq!(r["result"]["ok"], 1, "{r}");
    ctl.handle.abort();

    // tools allowlist [read, ls]: read ok; edit and shell denied even with exec.
    let allow = mk("allow", &["tool", "exec"], &["read", "ls"]);
    let mut ctl = TestCtl::connect(&state, &allow.secret, 50304).await;
    let r = ctl.call("fleet/tool", read.clone()).await;
    assert_eq!(r["result"]["ok"], 1, "{r}");
    for denied in [edit.clone(), shell.clone()] {
        let r = ctl.call("fleet/tool", denied).await;
        assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
        assert!(r["error"]["message"].as_str().unwrap().contains("tool"));
    }
    ctl.handle.abort();

    let recs = state.audit.recent(&AuditQuery {
        action_prefix: Some("fleet.tool".into()),
        outcome: Some(AuditOutcome::Denied),
        ..Default::default()
    });
    assert_eq!(recs.len(), 4, "{recs:?}");

    // Unknown tool names are rejected when the scope is created.
    let bad = TokenScope {
        tools: vec!["rm".into()],
        ..Default::default()
    };
    assert!(bad.normalized().is_err());
    hw.abort();
    ws.abort();
}

#[tokio::test]
async fn denied_prompt_records_no_start_but_allowed_one_does() {
    use crate::fleet::audit::{AuditOutcome, AuditQuery};
    use crate::fleet::tokens::{CreateTokenOpts, TokenScope};
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw1, ws1) = spawn_test_worker(&state, "w-in", "web", 50311).await;
    let (hw2, ws2) = spawn_test_worker(&state, "w-out", "db", 50312).await;
    let scoped = state
        .tokens
        .create_with(
            "prompter",
            Role::Ctl,
            CreateTokenOpts {
                scope: Some(TokenScope {
                    workers: vec!["tag:web".into()],
                    actions: vec!["prompt".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let mut ctl = TestCtl::connect(&state, &scoped.secret, 50313).await;
    let r = ctl
        .call(
            "fleet/prompt",
            json!({ "selector": "w-out", "prompt": "hello" }),
        )
        .await;
    assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
    let recs = state.audit.recent(&AuditQuery {
        action_prefix: Some("fleet.prompt".into()),
        ..Default::default()
    });
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].action, "fleet.prompt");
    assert_eq!(recs[0].outcome, AuditOutcome::Denied);

    // In scope: the start record appears (the test worker then refuses prompts, which is
    // fine -- the start record is written once the worker is selected and in scope).
    let _ = ctl
        .call(
            "fleet/prompt",
            json!({ "selector": "w-in", "prompt": "hello" }),
        )
        .await;
    let starts = state.audit.recent(&AuditQuery {
        action_prefix: Some("fleet.prompt.start".into()),
        ..Default::default()
    });
    assert_eq!(starts.len(), 1, "{starts:?}");
    assert_eq!(starts[0].detail["workers"], json!(["w-in"]));
    ctl.handle.abort();
    for h in [hw1, hw2] {
        h.abort();
    }
    ws1.abort();
    ws2.abort();
}

#[tokio::test]
async fn sweep_kicks_expired_token_connections_and_audits_once() {
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::tokens::CreateTokenOpts;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let t0 = now_unix_secs();
    let created = state
        .tokens
        .create_with_at(
            "short",
            Role::Ctl,
            CreateTokenOpts {
                ttl_secs: Some(60),
                scope: None,
                ..Default::default()
            },
            t0,
        )
        .unwrap();
    let ctl = TestCtl::connect(&state, &created.secret, 50201).await;
    assert!(core.sweep_expired_tokens(t0 + 59).is_empty());
    assert_eq!(state.registry.list().len(), 1);

    let swept = core.sweep_expired_tokens(t0 + 61);
    assert_eq!(swept, vec![(created.view.id.clone(), 1)]);
    tokio::time::timeout(Duration::from_secs(5), ctl.handle)
        .await
        .expect("ctl connection should be kicked")
        .unwrap()
        .unwrap();
    // Second sweep: already reported and nothing left to kick.
    assert!(core.sweep_expired_tokens(t0 + 90).is_empty());
    let recs = state.audit.recent(&AuditQuery {
        action_prefix: Some("token.expired".into()),
        ..Default::default()
    });
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].target.as_deref(), Some(created.view.id.as_str()));
    assert_eq!(recs[0].detail["kicked"], 1);
    assert_eq!(recs[0].actor.role.as_deref(), Some("system"));
}

#[tokio::test]
async fn ctl_exec_fanout_records_one_task_with_per_worker_results() {
    use crate::fleet::task_history::{TaskKind, TaskQuery};
    let dir = tempfile::tempdir().unwrap();
    let cfg = FleetServerConfig {
        token_store_path: Some(dir.path().join("tokens.json")),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(cfg, None).unwrap());
    let (hw1, ws1) = spawn_test_worker(&state, "w-a", "web", 50401).await;
    let (hw2, ws2) = spawn_test_worker(&state, "w-b", "web", 50402).await;

    let created = state.tokens.create("ops-ctl", Role::Ctl).unwrap();
    let mut ctl = TestCtl::connect(&state, &created.secret, 50403).await;
    let res = ctl
        .call(
            "fleet/exec",
            json!({ "selector": "tag:web", "command": "echo hi", "cwd": "/tmp" }),
        )
        .await;
    assert_eq!(res["result"]["total"], 2, "{res}");
    assert_eq!(res["result"]["ok"], 2, "{res}");

    let recs = state.history.query(&TaskQuery {
        kind: Some(TaskKind::Exec),
        ..Default::default()
    });
    assert_eq!(recs.len(), 1, "{recs:?}");
    let rec = &recs[0];
    assert!(rec.id.starts_with("f-"), "{}", rec.id);
    assert_eq!(rec.status, "ok");
    assert_eq!(rec.exit_code, Some(0));
    assert_eq!(rec.selector, "tag:web");
    assert_eq!(rec.text, "echo hi");
    assert_eq!(rec.params["cwd"], "/tmp");
    assert_eq!(rec.workers, vec!["w-a", "w-b"]);
    assert_eq!(rec.actor.channel, "ctl");
    assert_eq!(rec.actor.token_name.as_deref(), Some("ops-ctl"));
    assert_eq!(rec.results.len(), 2);
    assert_eq!(rec.results[0].worker, "w-a");
    assert_eq!(rec.results[0].status, "ok");
    assert_eq!(rec.results[0].exit_code, Some(0));
    assert_eq!(rec.results[1].worker, "w-b");

    let out = String::from_utf8(state.history.read_output(&rec.id).unwrap()).unwrap();
    assert!(out.contains("=== w-a (ok, exit 0) ===\nhi\n"), "{out}");
    assert!(out.contains("=== w-b (ok, exit 0) ===\nhi\n"), "{out}");

    ctl.handle.abort();
    hw1.abort();
    hw2.abort();
    ws1.abort();
    ws2.abort();
}

#[test]
fn reopen_aborts_running_tasks_and_writes_audit_record() {
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::task_history::{TaskKind, default_task_history_path_for};
    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("tokens.json");
    let audit_path = dir.path().join("audit.jsonl");

    {
        let h = TaskHistory::open(default_task_history_path_for(&token_path)).unwrap();
        h.insert(TaskRecord::start(
            "t-stale",
            TaskKind::Prompt,
            TaskActor {
                channel: "admin".to_string(),
                ..Default::default()
            },
            "w1",
            "still running",
            json!({}),
        ));
    }

    let state = FleetState::try_new(
        FleetServerConfig {
            token_store_path: Some(token_path),
            audit_log_path: Some(audit_path),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let t = state.history.get("t-stale").unwrap();
    assert_eq!(t.status, "aborted");
    let recs = state.audit.recent(&AuditQuery {
        action_prefix: Some("task.aborted_on_restart".into()),
        ..Default::default()
    });
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].detail["count"], 1);
    assert_eq!(recs[0].actor.role.as_deref(), Some("system"));
}

#[tokio::test]
async fn pong_health_parsing_and_inventory_view() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw, ws) = spawn_test_worker(&state, "w-health", "gpu", 50410).await;

    let handle = state
        .workers
        .lock()
        .expect("workers lock poisoned")
        .get("w-health")
        .cloned()
        .unwrap();

    // Missing or malformed health in pong is ignored cleanly.
    handle.update_health_from_pong(&json!({ "pong": 1 }), 1_000_000);
    assert!(handle.health_snapshot().is_none());
    handle.update_health_from_pong(&json!({ "pong": 2, "health": "bad" }), 1_001_000);
    assert!(handle.health_snapshot().is_none());

    let sample = WorkerHealth {
        load: Some([3.0, 1.5, 1.0]),
        cpus: Some(2),
        mem_total_bytes: Some(100 << 30),
        mem_available_bytes: Some(50 << 30),
        disk_free_bytes: Some(80 << 30),
        disk_total_bytes: Some(200 << 30),
        uptime_secs: Some(3600),
        worker_uptime_secs: Some(42),
        acp_tasks: Some(1),
        execs: Some(2),
    };
    handle.update_health_from_pong(&json!({ "pong": 3, "health": sample }), 1_000_000);

    let rec = state.inventory.get("w-health").unwrap();
    let online_view = build_inventory_view(&rec, Some(&handle), 1005);
    assert_eq!(online_view.health, Some(sample.clone()));
    assert_eq!(online_view.health_level.as_deref(), Some("warn"));
    assert_eq!(online_view.health_age_secs, Some(5));

    let offline_view = build_inventory_view(&rec, None, 1005);
    assert!(offline_view.health.is_none());
    assert!(offline_view.health_level.is_none());
    assert!(offline_view.health_age_secs.is_none());

    let list_res = handle_ctl_list(&json!({ "selector": "all" }), &state, None).unwrap();
    let views: Vec<WorkerView> = serde_json::from_value(list_res["workers"].clone()).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].health, Some(sample));

    hw.abort();
    ws.abort();
}

#[tokio::test]
async fn pending_approval_flow_blocks_until_approved_and_coalesces_audit() {
    use crate::fleet::audit::AuditQuery;

    let state = Arc::new(FleetState::new(
        FleetServerConfig {
            require_worker_approval: true,
            ..Default::default()
        },
        None,
    ));
    let core = state.admin_core();
    let peer: SocketAddr = "127.0.0.1:50420".parse().unwrap();

    // First connection from unknown worker -> pending_approval.
    for attempt in 0..2 {
        let (srv, cli) = duplex(8192);
        let (r, w) = tokio::io::split(srv);
        let (cli_r, _cli_w) = tokio::io::split(cli);
        let mut lines = BufReader::new(cli_r).lines();

        let h = tokio::spawn(handle_worker(
            r,
            w,
            peer,
            Arc::clone(&state),
            test_worker_hello("w-pend", "n-pend", None),
        ));
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(!welcome.ok, "attempt {attempt}");
        assert_eq!(welcome.error.as_deref(), Some("pending_approval"));
        assert_eq!(
            welcome.message.as_deref(),
            Some("worker is waiting for admin approval")
        );
        h.await.unwrap().unwrap();
    }

    // Appears in inventory with approved=false, status="pending".
    let listed = core.list_workers();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "w-pend");
    assert_eq!(listed[0].status, "pending");
    assert!(!listed[0].approved);
    assert!(listed[0].pending_since.is_some());

    // worker.pending audit was coalesced to 1 record within 10 minutes.
    let pending_audits = state.audit.recent(&AuditQuery {
        action_prefix: Some("worker.pending".into()),
        ..Default::default()
    });
    assert_eq!(pending_audits.len(), 1);

    // Approve and reconnect -> succeeds.
    let approved_view = core.approve_worker("w-pend").unwrap();
    assert!(approved_view.approved);
    assert_eq!(approved_view.pending_since, None);

    let (srv, cli) = duplex(8192);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r).lines();
    let h = tokio::spawn(handle_worker(
        r,
        w,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-pend", "n-pend", None),
    ));
    let welcome: Welcome =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok, "{welcome:?}");
    assert!(core.list_workers()[0].approved);

    drop(cli_w);
    drop(lines);
    h.await.unwrap().unwrap();

    // Another unknown worker can be rejected (forgotten from pending queue).
    let (srv2, cli2) = duplex(8192);
    let (r2, w2) = tokio::io::split(srv2);
    let (cli_r2, _cli_w2) = tokio::io::split(cli2);
    let mut lines2 = BufReader::new(cli_r2).lines();
    let h2 = tokio::spawn(handle_worker(
        r2,
        w2,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-rej", "n-rej", None),
    ));
    let w2_welcome: Welcome =
        serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(w2_welcome.error.as_deref(), Some("pending_approval"));
    h2.await.unwrap().unwrap();

    core.reject_worker("w-rej").unwrap();
    assert!(!core.list_workers().iter().any(|w| w.id == "w-rej"));
}

#[tokio::test]
async fn enrollment_token_binds_auto_approves_and_rejects_other_worker_id() {
    use crate::fleet::audit::{AuditOutcome, AuditQuery};

    let state = Arc::new(FleetState::new(
        FleetServerConfig {
            require_worker_approval: true,
            ..Default::default()
        },
        None,
    ));
    let core = state.admin_core();
    let peer: SocketAddr = "127.0.0.1:50421".parse().unwrap();

    let enr = core
        .create_token_with(
            "enroll-w1",
            Role::Worker,
            CreateTokenOpts {
                ttl_secs: Some(900),
                enroll: true,
                ..Default::default()
            },
        )
        .unwrap();

    // First worker connects with enrollment token: auto-approved and bound.
    let (srv1, cli1) = duplex(8192);
    let (r1, w1) = tokio::io::split(srv1);
    let (cli_r1, cli_w1) = tokio::io::split(cli1);
    let mut lines1 = BufReader::new(cli_r1).lines();
    let h1 = tokio::spawn(handle_worker(
        r1,
        w1,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-enrolled", "n-1", Some(&enr.secret)),
    ));
    let welcome1: Welcome =
        serde_json::from_str(&lines1.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome1.ok, "{welcome1:?}");

    let tok_view = core
        .list_tokens()
        .into_iter()
        .find(|t| t.id == enr.view.id)
        .unwrap();
    assert!(tok_view.enroll);
    assert_eq!(tok_view.bound_worker.as_deref(), Some("w-enrolled"));
    assert_eq!(tok_view.expires_at, None);

    let inv_w = core
        .list_workers()
        .into_iter()
        .find(|w| w.id == "w-enrolled")
        .unwrap();
    assert!(inv_w.approved);

    let enrolled_audits = state.audit.recent(&AuditQuery {
        action_prefix: Some("worker.enrolled".into()),
        ..Default::default()
    });
    assert_eq!(enrolled_audits.len(), 1);
    assert_eq!(enrolled_audits[0].outcome, AuditOutcome::Ok);
    assert_eq!(enrolled_audits[0].detail["token_id"], enr.view.id);
    assert_eq!(enrolled_audits[0].detail["worker"], "w-enrolled");

    // A different worker id using the same bound token is rejected as unauthorized.
    let (srv2, cli2) = duplex(8192);
    let (r2, w2) = tokio::io::split(srv2);
    let (cli_r2, _cli_w2) = tokio::io::split(cli2);
    let mut lines2 = BufReader::new(cli_r2).lines();
    let h2 = tokio::spawn(handle_worker(
        r2,
        w2,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-impostor", "n-2", Some(&enr.secret)),
    ));
    let welcome2: Welcome =
        serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
    assert!(!welcome2.ok);
    assert_eq!(welcome2.error.as_deref(), Some("unauthorized"));
    h2.await.unwrap().unwrap();

    let denied = state.audit.recent(&AuditQuery {
        action_prefix: Some("auth.worker".into()),
        outcome: Some(AuditOutcome::Denied),
        ..Default::default()
    });
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].error.as_deref(), Some("enroll_token_bound"));

    // Disconnect w-enrolled and reconnect with the same id -> succeeds.
    drop(cli_w1);
    drop(lines1);
    h1.await.unwrap().unwrap();

    let (srv3, cli3) = duplex(8192);
    let (r3, w3) = tokio::io::split(srv3);
    let (cli_r3, cli_w3) = tokio::io::split(cli3);
    let mut lines3 = BufReader::new(cli_r3).lines();
    let h3 = tokio::spawn(handle_worker(
        r3,
        w3,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-enrolled", "n-1", Some(&enr.secret)),
    ));
    let welcome3: Welcome =
        serde_json::from_str(&lines3.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome3.ok, "{welcome3:?}");

    // Second connect did NOT emit a duplicate worker.enrolled audit.
    let enrolled_audits_after = state.audit.recent(&AuditQuery {
        action_prefix: Some("worker.enrolled".into()),
        ..Default::default()
    });
    assert_eq!(enrolled_audits_after.len(), 1);

    drop(cli_w3);
    drop(lines3);
    h3.await.unwrap().unwrap();
}

#[tokio::test]
async fn open_shell_denied_without_cap_and_routing_checks_conn() {
    use crate::fleet::proto::b64_encode;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let peer: SocketAddr = "127.0.0.1:50500".parse().unwrap();

    // 1. Worker without caps.shell_pty is denied.
    let (srv_no, cli_no) = duplex(8192);
    let (r_no, w_no) = tokio::io::split(srv_no);
    let (cli_r_no, cli_w_no) = tokio::io::split(cli_no);
    let mut lines_no = BufReader::new(cli_r_no).lines();
    let h_no = tokio::spawn(handle_worker(
        r_no,
        w_no,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-noshell", "n-no", None),
    ));
    let w_no_welcome: Welcome =
        serde_json::from_str(&lines_no.next_line().await.unwrap().unwrap()).unwrap();
    assert!(w_no_welcome.ok);
    let no_handle = state.worker("w-noshell").unwrap();
    let err = state
        .open_shell(&no_handle, 80, 24, "tok-a", "admin-a")
        .await
        .err()
        .unwrap();
    assert_eq!(err.0, ERR_DENIED);
    drop(cli_w_no);
    drop(lines_no);
    h_no.await.unwrap().unwrap();

    // 2. Two workers with caps.shell_pty=true: w2 cannot inject output/exit into w1's shell.
    let mut h1_hello = test_worker_hello("w-shell-1", "n-s1", None);
    h1_hello.caps.shell_pty = true;
    let (srv1, cli1) = duplex(16 * 1024);
    let (r1, w1) = tokio::io::split(srv1);
    let (cli_r1, mut cli_w1) = tokio::io::split(cli1);
    let mut lines1 = BufReader::new(cli_r1).lines();
    let h1 = tokio::spawn(handle_worker(r1, w1, peer, Arc::clone(&state), h1_hello));
    let welcome1: Welcome =
        serde_json::from_str(&lines1.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome1.ok);

    let mut h2_hello = test_worker_hello("w-shell-2", "n-s2", None);
    h2_hello.caps.shell_pty = true;
    let (srv2, cli2) = duplex(16 * 1024);
    let (r2, w2) = tokio::io::split(srv2);
    let (cli_r2, mut cli_w2) = tokio::io::split(cli2);
    let mut lines2 = BufReader::new(cli_r2).lines();
    let h2 = tokio::spawn(handle_worker(r2, w2, peer, Arc::clone(&state), h2_hello));
    let welcome2: Welcome =
        serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome2.ok);

    // Spawn responder for w1's shell/open RPC request.
    let responder1 = tokio::spawn(async move {
        let line = lines1.next_line().await.unwrap().unwrap();
        let req: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(req["method"], "shell/open");
        let sid = req["params"]["shell_id"].as_str().unwrap().to_string();
        let resp = json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "result": { "shell_id": sid, "sandbox": "off", "pid": 4242 }
        });
        let mut out = serde_json::to_string(&resp).unwrap();
        out.push('\n');
        cli_w1.write_all(out.as_bytes()).await.unwrap();
        cli_w1.flush().await.unwrap();
        (lines1, cli_w1)
    });

    let w1_handle = state.worker("w-shell-1").unwrap();
    let mut shell = state
        .open_shell(&w1_handle, 80, 24, "tok-a", "admin-a")
        .await
        .ok()
        .unwrap();
    assert_eq!(shell.sandbox, "off");
    assert_eq!(shell.pid, Some(4242));
    let (lines1, mut cli_w1) = responder1.await.unwrap();

    // Spoofed output and exit from w2 must be ignored.
    for notif in [
        json!({
            "jsonrpc": "2.0",
            "method": "shell/output",
            "params": { "shell_id": shell.shell_id, "b64": b64_encode(b"spoofed") }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "shell/exit",
            "params": { "shell_id": shell.shell_id, "code": 0, "reason": "spoofed" }
        }),
    ] {
        let mut s = serde_json::to_string(&notif).unwrap();
        s.push('\n');
        cli_w2.write_all(s.as_bytes()).await.unwrap();
    }
    cli_w2.flush().await.unwrap();

    // Legitimate output from w1 arrives intact.
    let legit = json!({
        "jsonrpc": "2.0",
        "method": "shell/output",
        "params": { "shell_id": shell.shell_id, "b64": b64_encode(b"legit") }
    });
    let mut s = serde_json::to_string(&legit).unwrap();
    s.push('\n');
    cli_w1.write_all(s.as_bytes()).await.unwrap();
    cli_w1.flush().await.unwrap();

    let ev = tokio::time::timeout(Duration::from_secs(3), shell.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ev, ShellEvent::Output(b"legit".to_vec()));

    // Worker disconnect cleanup emits Exit { code: None, reason: "worker disconnected" }.
    drop(cli_w1);
    drop(lines1);
    h1.await.unwrap().unwrap();
    let exit_ev = tokio::time::timeout(Duration::from_secs(3), shell.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        exit_ev,
        ShellEvent::Exit {
            code: None,
            reason: "worker disconnected".to_string(),
        }
    );

    drop(cli_w2);
    drop(lines2);
    h2.await.unwrap().unwrap();
}

#[tokio::test]
async fn shell_detach_reattach_ownership_and_shadow_viewers() {
    use crate::fleet::proto::b64_encode;
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let peer: SocketAddr = "127.0.0.1:50501".parse().unwrap();

    let mut hello = test_worker_hello("w-reattach", "n-reattach", None);
    hello.caps.shell_pty = true;
    hello.caps.shell_reattach = true;
    let (srv, cli) = duplex(32 * 1024);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, mut cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r).lines();
    let wh = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), hello));
    let welcome: Welcome =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok);

    let closed_seen = Arc::new(AtomicBool::new(false));
    let detach_seen = Arc::new(AtomicBool::new(false));
    let closed_c = Arc::clone(&closed_seen);
    let detach_c = Arc::clone(&detach_seen);
    let (attach_seen_tx, mut attach_seen_rx) = mpsc::channel::<String>(4);

    let worker_task = tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            match msg.get("method").and_then(Value::as_str) {
                Some("shell/open") => {
                    let sid = msg["params"]["shell_id"].as_str().unwrap().to_string();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "shell_id": sid, "sandbox": "bwrap", "pid": 777 }
                    });
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    cli_w.write_all(out.as_bytes()).await.unwrap();
                    cli_w.flush().await.unwrap();
                }
                Some("shell/detach") => {
                    detach_c.store(true, Ordering::SeqCst);
                }
                Some("shell/attach") => {
                    let sid = msg["params"]["shell_id"].as_str().unwrap().to_string();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "replay_bytes": 0 }
                    });
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    cli_w.write_all(out.as_bytes()).await.unwrap();
                    cli_w.flush().await.unwrap();
                    let _ = attach_seen_tx.send(sid).await;
                }
                Some("shell/close") => {
                    closed_c.store(true, Ordering::SeqCst);
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "closed": true }
                    });
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    cli_w.write_all(out.as_bytes()).await.unwrap();
                    cli_w.flush().await.unwrap();
                }
                _ => {}
            }
        }
        cli_w
    });

    let w_handle = state.worker("w-reattach").unwrap();
    let shell = state
        .open_shell(&w_handle, 80, 24, "tok-owner", "owner-admin")
        .await
        .unwrap();
    let sid = shell.shell_id.clone();

    // Register two shadow viewers; fill the second one to verify slow viewers are dropped without closing the shell.
    let (v1_id, mut v1_rx) = state.shadow_shell("w-reattach", &sid).unwrap();
    let (v2_id, v2_rx) = state.shadow_shell("w-reattach", &sid).unwrap();
    let listed = state.list_shells("w-reattach");
    assert_eq!(listed.len(), 1);
    assert!(listed[0].attached);
    assert_eq!(listed[0].viewers, 2);

    // Detach the shell; worker receives shell/detach, never shell/close.
    assert!(state.detach_shell(&sid));
    drop(shell);

    tokio::time::timeout(Duration::from_secs(2), async {
        while !detach_seen.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!closed_seen.load(Ordering::SeqCst));
    let listed_det = state.list_shells("w-reattach");
    assert_eq!(listed_det.len(), 1);
    assert!(!listed_det[0].attached);
    assert!(listed_det[0].detached_since_ms.is_some());

    // Output arriving while detached is dropped silently for primary (shell stays alive),
    // while healthy shadow viewer still receives it.
    state.route_shell_output(
        "w-reattach",
        w_handle.conn_id,
        &json!({ "shell_id": sid, "b64": b64_encode(b"while-detached") }),
    );
    let v1_ev = tokio::time::timeout(Duration::from_secs(1), v1_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v1_ev, ShellEvent::Output(b"while-detached".to_vec()));
    assert!(!closed_seen.load(Ordering::SeqCst));
    assert_eq!(state.list_shells("w-reattach").len(), 1);

    // Overflow viewer 2 (> 1024 msgs without draining) -> dropped silently without closing the shell.
    for _ in 0..(SHELL_VIEWER_BOUND + 5) {
        state.route_shell_output(
            "w-reattach",
            w_handle.conn_id,
            &json!({ "shell_id": sid, "b64": b64_encode(b"x") }),
        );
        let _ = v1_rx.try_recv();
    }
    assert_eq!(state.list_shells("w-reattach")[0].viewers, 1);
    assert!(!closed_seen.load(Ordering::SeqCst));
    drop(v2_rx);
    let _ = v2_id;

    // Attach by another token id is denied.
    let denied = state
        .attach_shell(&w_handle, &sid, "tok-other", 100, 30)
        .await
        .err()
        .unwrap();
    assert_eq!(denied.0, ERR_DENIED);

    // Attach by owner succeeds.
    let mut reattached = state
        .attach_shell(&w_handle, &sid, "tok-owner", 100, 30)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), attach_seen_rx.recv())
            .await
            .unwrap()
            .as_deref(),
        Some(sid.as_str())
    );

    // Second attach while attached -> ERR_WORKER_BUSY.
    let busy = state
        .attach_shell(&w_handle, &sid, "tok-owner", 80, 24)
        .await
        .err()
        .unwrap();
    assert_eq!(busy.0, ERR_WORKER_BUSY);

    // Output sent after attach is delivered on both the new handle and shadow viewer 1.
    state.route_shell_output(
        "w-reattach",
        w_handle.conn_id,
        &json!({ "shell_id": sid, "b64": b64_encode(b"after-attach") }),
    );
    let pri_ev = tokio::time::timeout(Duration::from_secs(1), reattached.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pri_ev, ShellEvent::Output(b"after-attach".to_vec()));
    let shd_ev = tokio::time::timeout(Duration::from_secs(1), v1_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shd_ev, ShellEvent::Output(b"after-attach".to_vec()));

    state.remove_shell_viewer(&sid, v1_id);
    assert_eq!(state.list_shells("w-reattach")[0].viewers, 0);

    state.close_shell(&sid).await;
    assert!(closed_seen.load(Ordering::SeqCst));
    assert!(state.list_shells("w-reattach").is_empty());

    worker_task.abort();
    wh.abort();
}

#[tokio::test]
async fn remote_approval_flow_ownership_queue_and_task_finish() {
    use crate::fleet::audit::AuditQuery;

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let peer: SocketAddr = "127.0.0.1:50510".parse().unwrap();

    // Connect fake worker w1.
    let mut h1 = test_worker_hello("w-ap-1", "n-ap-1", None);
    h1.caps.remote_approval = true;
    let (srv1, cli1) = duplex(64 * 1024);
    let (r1, w1) = tokio::io::split(srv1);
    let (cli_r1, mut cli_w1) = tokio::io::split(cli1);
    let mut lines1 = BufReader::new(cli_r1).lines();
    let wh1 = tokio::spawn(handle_worker(r1, w1, peer, Arc::clone(&state), h1));
    let welcome1: Welcome =
        serde_json::from_str(&lines1.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome1.ok);

    // Connect second fake worker w2 (for cross-worker task check).
    let (srv2, cli2) = duplex(16 * 1024);
    let (r2, w2) = tokio::io::split(srv2);
    let (cli_r2, mut cli_w2) = tokio::io::split(cli2);
    let mut lines2 = BufReader::new(cli_r2).lines();
    let wh2 = tokio::spawn(handle_worker(
        r2,
        w2,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-ap-2", "n-ap-2", None),
    ));
    let welcome2: Welcome =
        serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome2.ok);

    // Ack `fleet/run_task` on w1.
    let run_ack = tokio::spawn(async move {
        loop {
            let line = lines1.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("fleet/run_task") {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "accepted": true }
                });
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                cli_w1.write_all(out.as_bytes()).await.unwrap();
                cli_w1.flush().await.unwrap();
                return (lines1, cli_w1);
            }
        }
    });

    let req = PromptRequest {
        selector: "w-ap-1".to_string(),
        prompt: "do something".to_string(),
        backend: None,
        model: None,
        reasoning: None,
        timeout_secs: 60,
        queue_secs: 5,
        show_thoughts: false,
        advisor: None,
        resume_session: None,
    };
    let mut task = state
        .start_prompt(&req, TaskOwner::Admin(1), None, None)
        .await
        .ok()
        .unwrap();
    let (mut lines1, mut cli_w1) = run_ack.await.unwrap();
    let mut task_events = task.take_events();
    let task_id = task.task_id.clone();

    // 1. w1 sends `fleet/permission_request`; test reads event, checks authority, resolves allow, checks replay.
    let perm_req = json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "fleet/permission_request",
        "params": {
            "task_id": task_id,
            "title": "Run shell command",
            "kind": "execute",
            "summary": "ls -la",
            "timeout_secs": 30
        }
    });
    let mut s = serde_json::to_string(&perm_req).unwrap();
    s.push('\n');
    cli_w1.write_all(s.as_bytes()).await.unwrap();
    cli_w1.flush().await.unwrap();

    let ev = tokio::time::timeout(Duration::from_secs(3), task_events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ev["type"], "permission_request");
    assert_eq!(ev["title"], "Run shell command");
    assert_eq!(ev["tool_kind"], "execute");
    assert_eq!(ev["summary"], "ls -la");
    assert_eq!(ev["timeout_secs"], 30);
    let ap_id = ev["approval_id"].as_str().unwrap().to_string();
    assert!(ap_id.starts_with("ap-"));
    assert_eq!(state.approval_worker(&ap_id).as_deref(), Some("w-ap-1"));
    assert_eq!(state.list_approvals().len(), 1);

    // (a) Ctl(99) denied without removing entry.
    let err = state
        .resolve_approval(
            &ap_id,
            true,
            ApprovalAuthority::Ctl(99),
            AuditActor::new("ctl"),
        )
        .unwrap_err();
    assert_eq!(err.0, ERR_DENIED);
    assert_eq!(state.list_approvals().len(), 1);

    // (b) AdminOperator resolves allow -> Ok(true) and w1 receives {"decision":"allow"}.
    let ok = state
        .resolve_approval(
            &ap_id,
            true,
            ApprovalAuthority::AdminOperator,
            AuditActor::new("admin_web").token("tk_1", "op-alice"),
        )
        .unwrap();
    assert!(ok);

    let w1_resp_line = loop {
        let line = tokio::time::timeout(Duration::from_secs(3), lines1.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(101)) {
            break v;
        }
    };
    assert_eq!(w1_resp_line["result"]["decision"], "allow");
    assert_eq!(w1_resp_line["result"]["approval_id"], ap_id);

    let resolved_ev = tokio::time::timeout(Duration::from_secs(3), task_events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved_ev["type"], "permission_resolved");
    assert_eq!(resolved_ev["approval_id"], ap_id);
    assert_eq!(resolved_ev["decision"], "allow");
    assert_eq!(resolved_ev["by"], "op-alice");

    // (c) Replay of same approval_id -> Ok(false).
    assert!(
        !state
            .resolve_approval(
                &ap_id,
                true,
                ApprovalAuthority::AdminFull,
                AuditActor::new("admin_web"),
            )
            .unwrap()
    );

    // 2. Request for unknown task and for task belonging to another worker -> deny "unknown task".
    for (req_id, tid, w) in [
        (201, "t-nonexistent", &mut cli_w1),
        (202, task_id.as_str(), &mut cli_w2),
    ] {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "fleet/permission_request",
            "params": {
                "task_id": tid,
                "title": "Read file",
                "summary": "secret"
            }
        });
        let mut out = serde_json::to_string(&msg).unwrap();
        out.push('\n');
        w.write_all(out.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
    }

    let r201: Value = loop {
        let line = lines1.next_line().await.unwrap().unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(201)) {
            break v;
        }
    };
    assert_eq!(r201["result"]["decision"], "deny");
    assert_eq!(r201["result"]["reason"], "unknown task");

    let r202: Value = loop {
        let line = lines2.next_line().await.unwrap().unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(202)) {
            break v;
        }
    };
    assert_eq!(r202["result"]["decision"], "deny");
    assert_eq!(r202["result"]["reason"], "unknown task");

    // 3. Queue full: 4 pending requests succeed in queuing, 5th returns "approval queue full".
    for i in 1..=APPROVAL_MAX_PENDING_PER_TASK {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": 300 + i,
            "method": "fleet/permission_request",
            "params": {
                "task_id": task_id,
                "title": format!("Queued {i}"),
                "summary": "payload"
            }
        });
        let mut out = serde_json::to_string(&msg).unwrap();
        out.push('\n');
        cli_w1.write_all(out.as_bytes()).await.unwrap();
    }
    cli_w1.flush().await.unwrap();

    for _ in 0..APPROVAL_MAX_PENDING_PER_TASK {
        let ev = tokio::time::timeout(Duration::from_secs(3), task_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev["type"], "permission_request");
    }
    assert_eq!(state.list_approvals().len(), APPROVAL_MAX_PENDING_PER_TASK);

    let msg_5th = json!({
        "jsonrpc": "2.0",
        "id": 399,
        "method": "fleet/permission_request",
        "params": {
            "task_id": task_id,
            "title": "Overflow",
            "summary": "payload"
        }
    });
    let mut out = serde_json::to_string(&msg_5th).unwrap();
    out.push('\n');
    cli_w1.write_all(out.as_bytes()).await.unwrap();
    cli_w1.flush().await.unwrap();

    let r399: Value = loop {
        let line = tokio::time::timeout(Duration::from_secs(3), lines1.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(399)) {
            break v;
        }
    };
    assert_eq!(r399["result"]["decision"], "deny");
    assert_eq!(r399["result"]["reason"], "approval queue full");

    // Ensure summary was never logged to the audit log.
    let req_audits = state.audit.recent(&AuditQuery {
        action_prefix: Some("fleet.approval.request".into()),
        ..Default::default()
    });
    assert!(!req_audits.is_empty());
    for rec in &req_audits {
        assert!(rec.detail.get("summary").is_none());
    }

    // 4. Task finished -> pending requests return deny "task finished".
    drop(task);
    let mut finished_ids = std::collections::HashSet::new();
    while finished_ids.len() < APPROVAL_MAX_PENDING_PER_TASK {
        let line = tokio::time::timeout(Duration::from_secs(3), lines1.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = v.get("id").and_then(Value::as_u64)
            && (301..=304).contains(&(id as usize))
        {
            assert_eq!(v["result"]["decision"], "deny");
            assert_eq!(v["result"]["reason"], "task finished");
            finished_ids.insert(id);
        }
    }
    assert!(state.list_approvals().is_empty());

    drop(cli_w1);
    drop(lines1);
    drop(cli_w2);
    drop(lines2);
    wh1.await.unwrap().unwrap();
    wh2.await.unwrap().unwrap();
}

#[tokio::test]
async fn remote_approval_clamps_timeout_to_min_and_times_out() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (rpc, _req_rx, _notif_rx) = {
        let (a, b) = duplex(4096);
        let (ar, aw) = tokio::io::split(a);
        let (_br, _bw) = tokio::io::split(b);
        RpcClient::spawn_with_limit(ar, aw, 64 * 1024)
    };
    let mut hello = test_worker_hello("w-to", "n-to", None);
    hello.caps.remote_approval = true;
    let worker = Arc::new(WorkerHandle {
        info: WorkerInfo::from_hello(&hello, "127.0.0.1:50511"),
        nonce: hello.nonce,
        conn_id: 42,
        token_id: "tk_w".to_string(),
        token_name: "w".to_string(),
        rpc,
        inflight: Arc::new(Semaphore::new(1)),
        active_tasks: AtomicUsize::new(0),
        missed_pings: AtomicU32::new(0),
        rtt_ms: AtomicU32::new(RTT_UNSET),
        connected_at: Instant::now(),
        kill: watch::channel(false).0,
        tags: std::sync::RwLock::new(vec![]),
        caps: std::sync::RwLock::new(hello.caps.clone()),
        draining: AtomicBool::new(false),
        disc_reason: std::sync::Mutex::new(None),
        health: std::sync::Mutex::new(None),
    });
    let (events_tx, mut events_rx) = mpsc::channel(8);
    let (done_tx, _done_rx) = oneshot::channel();
    state.tasks.lock().unwrap().insert(
        "t-to".to_string(),
        TaskEntry {
            worker_id: "w-to".to_string(),
            worker_conn_id: 42,
            token_id: "tk_w".to_string(),
            token_name: "w".to_string(),
            ticket: "tick".to_string(),
            owner: TaskOwner::Admin(1),
            first_slot: None,
            acp_count: Arc::new(AtomicUsize::new(0)),
            slot_freed: Arc::new(Notify::new()),
            acp_kills: vec![],
            events: events_tx,
            done: Some(done_tx),
            dropped: Arc::new(AtomicU64::new(0)),
            project_id: None,
            agents: None,
        },
    );

    let st = Arc::clone(&state);
    let wk = Arc::clone(&worker);
    let fut = tokio::spawn(async move {
        st.handle_permission_request(
            &wk,
            json!({
                "task_id": "t-to",
                "title": "Slow op",
                "summary": "details",
                "timeout_secs": 1
            }),
        )
        .await
    });

    let req_ev = events_rx.recv().await.unwrap();
    assert_eq!(req_ev["type"], "permission_request");
    assert_eq!(req_ev["timeout_secs"], APPROVAL_MIN_TIMEOUT_SECS);

    let resp = fut.await.unwrap();
    assert_eq!(resp["decision"], "deny");
    assert_eq!(resp["reason"], "timeout");
    assert!(state.list_approvals().is_empty());

    let res_ev = events_rx.recv().await.unwrap();
    assert_eq!(res_ev["type"], "permission_resolved");
    assert_eq!(res_ev["decision"], "deny");
    assert_eq!(res_ev["reason"], "timeout");
    assert!(res_ev["by"].is_null());
}

#[tokio::test]
async fn worker_sessions_inventory_cap_and_resume_gate() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();

    // Connect w-no-sess (sessions=false) and w-sess (sessions=true).
    let mut h1 = test_worker_hello("w-no-sess", "n1", None);
    h1.caps.sessions = false;
    let (srv1, _cli1) = duplex(4096);
    let (r1, w1) = tokio::io::split(srv1);
    let t1 = tokio::spawn(handle_worker(
        r1,
        w1,
        "127.0.0.1:50520".parse().unwrap(),
        Arc::clone(&state),
        h1,
    ));

    let mut h2 = test_worker_hello("w-sess", "n2", None);
    h2.caps.sessions = true;
    let (srv2, cli2) = duplex(8192);
    let (r2, w2) = tokio::io::split(srv2);
    let (cli2_r, mut cli2_w) = tokio::io::split(cli2);
    let t2 = tokio::spawn(handle_worker(
        r2,
        w2,
        "127.0.0.1:50521".parse().unwrap(),
        Arc::clone(&state),
        h2,
    ));

    tokio::time::timeout(Duration::from_secs(2), async {
        while state.worker("w-no-sess").is_none() || state.worker("w-sess").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let workers = core.list_workers();
    let no_sess_view = workers.iter().find(|w| w.id == "w-no-sess").unwrap();
    let sess_view = workers.iter().find(|w| w.id == "w-sess").unwrap();
    assert!(!no_sess_view.sessions);
    assert!(sess_view.sessions);

    // Unsupported worker -> 409 on worker_sessions and worker_session_history.
    let (status, _) = core.worker_sessions("w-no-sess", None).await.unwrap_err();
    assert_eq!(status, 409);
    let (status, _) = core
        .worker_session_history("w-no-sess", "abc", None)
        .await
        .unwrap_err();
    assert_eq!(status, 409);

    // PromptRequest::from_params validates resume_session.
    assert!(
        PromptRequest::from_params(&json!({
            "selector": "w-sess",
            "prompt": "hi",
            "resume_session": "../evil"
        }))
        .is_err()
    );
    let req = PromptRequest::from_params(&json!({
        "selector": "w-no-sess",
        "prompt": "hi",
        "resume_session": "sess-1"
    }))
    .unwrap();
    assert_eq!(req.resume_session.as_deref(), Some("sess-1"));

    // start_prompt rejects resume on worker without caps.sessions with ERR_WORKER_BUSY (409).
    let (code, msg) = state
        .start_prompt(&req, TaskOwner::Admin(1), None, None)
        .await
        .err()
        .unwrap();
    assert_eq!(code, ERR_WORKER_BUSY);
    assert_eq!(msg, "worker does not support session resume");

    // Supported worker forwards sessions/list and returns 200.
    let responder = tokio::spawn(async move {
        let mut lines = BufReader::new(cli2_r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("sessions/list") {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "sessions": [{ "session_id": "s-1" }] }
                });
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                cli2_w.write_all(out.as_bytes()).await.unwrap();
                cli2_w.flush().await.unwrap();
                break;
            }
        }
    });

    let listed = core.worker_sessions("w-sess", Some(10)).await.unwrap();
    assert_eq!(listed["sessions"][0]["session_id"], "s-1");
    responder.await.unwrap();

    t1.abort();
    t2.abort();
}

#[tokio::test]
async fn interrupted_task_report_marks_history_aborted() {
    let state = FleetState::new(FleetServerConfig::default(), None);
    let actor = AuditActor::new("ctl");
    let mut rec = TaskRecord::start(
        "t-int",
        TaskKind::Prompt,
        TaskActor::from_audit("ctl", &actor),
        "w-int",
        "do work",
        json!({}),
    );
    rec.workers = vec!["w-int".to_string()];
    state.history.insert(rec);

    // A report from another worker must not touch this task.
    assert_eq!(
        state.mark_interrupted_tasks(
            "other",
            1,
            &json!({ "tasks": [{ "id": "t-int", "tail": "x" }] })
        ),
        0
    );
    assert_eq!(state.history.get("t-int").unwrap().status, "running");

    assert_eq!(
        state.mark_interrupted_tasks(
            "w-int",
            1,
            &json!({ "reason": "restart", "tasks": [{ "id": "t-int", "tail": "last line" }] })
        ),
        1
    );
    let rec = state.history.get("t-int").unwrap();
    assert_eq!(rec.status, "aborted");
    assert_eq!(rec.stop_reason.as_deref(), Some("interrupted"));
    assert!(rec.error.unwrap().contains("restarted"));
    assert!(rec.summary.contains("last line"));
}

#[tokio::test]
async fn worker_to_worker_copy_relays_chunks_and_splits_authorization() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));

    let mut src_hello = test_worker_hello("w-src", "n-src", None);
    src_hello.caps.files = true;
    let (src_srv, src_cli) = duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(src_srv);
    let (src_r, mut src_w) = tokio::io::split(src_cli);
    let src_task = tokio::spawn(handle_worker(
        sr,
        sw,
        "127.0.0.1:50600".parse().unwrap(),
        Arc::clone(&state),
        src_hello,
    ));
    let src_side = tokio::spawn(async move {
        let mut lines = BufReader::new(src_r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let id = msg["id"].clone();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = match method {
                "files/stat" => json!({
                    "path": "a.txt",
                    "kind": "file",
                    "size": 5,
                    "mtime_secs": 1,
                    "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello")),
                }),
                "files/read" => {
                    let offset = msg["params"]["offset"].as_u64().unwrap_or(0);
                    if offset == 0 {
                        json!({ "b64": b64_encode(b"he"), "offset": 0, "len": 2, "eof": false, "size": 5 })
                    } else {
                        json!({ "b64": b64_encode(b"llo"), "offset": 2, "len": 3, "eof": true, "size": 5 })
                    }
                }
                _ => json!({}),
            };
            let mut out =
                serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                    .unwrap();
            out.push('\n');
            let _ = src_w.write_all(out.as_bytes()).await;
            let _ = src_w.flush().await;
        }
    });

    let mut dst_hello = test_worker_hello("w-dst", "n-dst", None);
    dst_hello.caps.files = true;
    dst_hello.caps.upload = true;
    let (dst_srv, dst_cli) = duplex(64 * 1024);
    let (dr, dw) = tokio::io::split(dst_srv);
    let (dst_r, mut dst_w) = tokio::io::split(dst_cli);
    let dst_task = tokio::spawn(handle_worker(
        dr,
        dw,
        "127.0.0.1:50601".parse().unwrap(),
        Arc::clone(&state),
        dst_hello,
    ));
    let writes = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let writes_side = Arc::clone(&writes);
    let dst_side = tokio::spawn(async move {
        let mut lines = BufReader::new(dst_r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let id = msg["id"].clone();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = if method == "files/write" {
                let params = msg["params"].clone();
                writes_side.lock().unwrap().push(params.clone());
                json!({
                    "path": "b.txt",
                    "size": params["total_size"],
                    "sha256": params["sha256"],
                })
            } else {
                json!({})
            };
            let mut out =
                serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                    .unwrap();
            out.push('\n');
            let _ = dst_w.write_all(out.as_bytes()).await;
            let _ = dst_w.flush().await;
        }
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while state.worker("w-src").is_none() || state.worker("w-dst").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let core = state.admin_core();
    let res = core
        .copy_worker_file("w-src", "a.txt", "w-dst", "b.txt", true, true)
        .await
        .unwrap();
    assert_eq!(res["bytes"], 5);
    assert_eq!(
        res["sha256"],
        digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
    );
    let writes = writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0]["offset"], 0);
    assert_eq!(writes[0]["final_chunk"], false);
    assert_eq!(writes[1]["offset"], 2);
    assert_eq!(writes[1]["final_chunk"], true);
    assert_eq!(writes[1]["total_size"], 5);
    assert_eq!(
        writes[1]["sha256"],
        digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
    );

    // Read-only token: the source read check passes, the destination write check denies.
    let read_only = TokenScope {
        workers: Vec::new(),
        actions: vec!["files".to_string()],
        tools: Vec::new(),
    };
    let actor = AuditActor::new("ctl");
    let err = handle_ctl_files_copy(
        &json!({
            "src_worker": "w-src",
            "src_path": "a.txt",
            "dst_worker": "w-dst",
            "dst_path": "b.txt"
        }),
        &state,
        Some(&read_only),
        &actor,
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, ERR_DENIED);
    assert!(err.1.contains("files.write"), "{}", err.1);

    src_task.abort();
    dst_task.abort();
    src_side.abort();
    dst_side.abort();
}

#[tokio::test]
async fn worker_files_caps_chunked_download_and_mismatch() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();

    // Worker without files cap -> 409.
    let h1 = test_worker_hello("w-nofiles", "n1", None);
    let (srv1, _cli1) = duplex(4096);
    let (r1, w1) = tokio::io::split(srv1);
    let t1 = tokio::spawn(handle_worker(
        r1,
        w1,
        "127.0.0.1:50530".parse().unwrap(),
        Arc::clone(&state),
        h1,
    ));

    // Worker with files=true, upload=false.
    let mut h2 = test_worker_hello("w-files", "n2", None);
    h2.caps.files = true;
    h2.caps.upload = false;
    let (srv2, cli2) = duplex(64 * 1024);
    let (r2, w2) = tokio::io::split(srv2);
    let (cli2_r, mut cli2_w) = tokio::io::split(cli2);
    let t2 = tokio::spawn(handle_worker(
        r2,
        w2,
        "127.0.0.1:50531".parse().unwrap(),
        Arc::clone(&state),
        h2,
    ));

    tokio::time::timeout(Duration::from_secs(2), async {
        while state.worker("w-nofiles").is_none() || state.worker("w-files").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let workers = core.list_workers();
    let v1 = workers.iter().find(|w| w.id == "w-nofiles").unwrap();
    let v2 = workers.iter().find(|w| w.id == "w-files").unwrap();
    assert!(!v1.files && !v1.upload);
    assert!(v2.files && !v2.upload);

    let (st_no, _) = core.worker_file_list("w-nofiles", "").await.unwrap_err();
    assert_eq!(st_no, 409);
    let (st_up, _) = core
        .worker_file_write(
            "w-files",
            FileWriteParams {
                upload_id: "u1".into(),
                path: "a.txt".into(),
                offset: 0,
                b64: String::new(),
                final_chunk: true,
                sha256: None,
                total_size: Some(0),
                overwrite: false,
                mkdir: false,
                mode: None,
                subdir: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(st_up, 409);

    let responder = tokio::spawn(async move {
        let mut lines = BufReader::new(cli2_r).lines();
        let mut read_count = 0usize;
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let id = msg["id"].clone();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = match method {
                "files/stat" => {
                    let p = msg["params"]["path"].as_str().unwrap_or("");
                    if p == "dir" {
                        json!({ "path": "dir", "kind": "dir" })
                    } else if p == "huge" {
                        json!({
                            "path": "huge",
                            "kind": "file",
                            "size": FILE_DOWNLOAD_MAX_BYTES + 1,
                            "mtime_secs": 1,
                            "sha256": "0".repeat(64)
                        })
                    } else if p == "changed" {
                        json!({
                            "path": "changed",
                            "kind": "file",
                            "size": 5,
                            "mtime_secs": 1,
                            "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
                        })
                    } else {
                        json!({
                            "path": "sub/hi.txt",
                            "kind": "file",
                            "size": 5,
                            "mtime_secs": 1,
                            "sha256": digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
                        })
                    }
                }
                "files/read" => {
                    let p = msg["params"]["path"].as_str().unwrap_or("");
                    if p == "changed" {
                        json!({ "b64": b64_encode(b"world"), "offset": 0, "len": 5, "eof": true, "size": 5 })
                    } else {
                        read_count += 1;
                        if read_count == 1 {
                            json!({ "b64": b64_encode(b"he"), "offset": 0, "len": 2, "eof": false, "size": 5 })
                        } else {
                            json!({ "b64": b64_encode(b"llo"), "offset": 2, "len": 3, "eof": true, "size": 5 })
                        }
                    }
                }
                _ => json!({}),
            };
            let mut out = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }))
            .unwrap();
            out.push('\n');
            cli2_w.write_all(out.as_bytes()).await.unwrap();
            cli2_w.flush().await.unwrap();
        }
    });

    let (st_dir, _) = core
        .download_worker_file("w-files", "dir")
        .await
        .unwrap_err();
    assert_eq!(st_dir, 400);
    let (st_huge, _) = core
        .download_worker_file("w-files", "huge")
        .await
        .unwrap_err();
    assert_eq!(st_huge, 413);
    let (st_chg, _) = core
        .download_worker_file("w-files", "changed")
        .await
        .unwrap_err();
    assert_eq!(st_chg, 409);

    let (bytes, sha, name) = core
        .download_worker_file("w-files", "sub/hi.txt")
        .await
        .unwrap();
    assert_eq!(bytes, b"hello");
    assert_eq!(name, "hi.txt");
    assert_eq!(
        sha,
        digest_hex(&ring::digest::digest(&ring::digest::SHA256, b"hello"))
    );

    responder.abort();
    t1.abort();
    t2.abort();
}

async fn run_ed25519_handshake(
    state: Arc<FleetState>,
    peer: SocketAddr,
    hello: WorkerHello,
    sign_worker_id_override: Option<&str>,
    pkcs8_b64: &str,
    bad_signature: bool,
) -> (
    Welcome,
    Option<(
        tokio::task::JoinHandle<Result<()>>,
        BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    )>,
) {
    let nonce = hello.nonce.clone();
    let new_pk = hello.new_pubkey.clone();
    let sign_id = sign_worker_id_override
        .map(ToString::to_string)
        .unwrap_or_else(|| hello.id.clone());
    let (srv, cli) = duplex(16 * 1024);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, mut cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r);
    let h = tokio::spawn(handle_worker(r, w, peer, state, hello));

    let first = read_line_capped(&mut lines, 16 * 1024)
        .await
        .unwrap()
        .unwrap();
    let first_parsed: crate::fleet::proto::FirstLine = serde_json::from_str(first.trim()).unwrap();
    if first_parsed.msg_type == "welcome" {
        let welcome: Welcome = serde_json::from_str(first.trim()).unwrap();
        let _ = h.await;
        return (welcome, None);
    }
    assert_eq!(first_parsed.msg_type, "auth_challenge");
    let chal: AuthChallenge = serde_json::from_str(first.trim()).unwrap();
    let mut sig = identity::sign_auth_challenge(
        pkcs8_b64,
        &sign_id,
        &chal.challenge,
        &nonce,
        new_pk.as_deref(),
    )
    .unwrap();
    if bad_signature {
        let mut raw = b64_decode(&sig).unwrap();
        raw[0] ^= 0xff;
        sig = b64_encode(&raw);
    }
    let mut resp_line = serde_json::to_string(&AuthResponse {
        msg_type: "auth_response".to_string(),
        signature: sig,
    })
    .unwrap();
    resp_line.push('\n');
    cli_w.write_all(resp_line.as_bytes()).await.unwrap();
    cli_w.flush().await.unwrap();

    let wline = read_line_capped(&mut lines, 16 * 1024)
        .await
        .unwrap()
        .unwrap();
    let welcome: Welcome = serde_json::from_str(wline.trim()).unwrap();
    if welcome.ok {
        (welcome, Some((h, lines, cli_w)))
    } else {
        let _ = h.await;
        (welcome, None)
    }
}

#[tokio::test]
async fn g13_activation_ed25519_antihijack_and_tag_pinning() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let peer: SocketAddr = "127.0.0.1:50601".parse().unwrap();

    let act = core
        .create_activation_token(
            "edge-box",
            ActivationTokenOpts {
                ttl_secs: Some(600),
                max_uses: Some(1),
                allowed_tags: vec!["edge".into()],
                ..Default::default()
            },
        )
        .unwrap();

    let (pkcs8, pubkey) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_b64 = b64_encode(&pkcs8);
    let pub_b64 = b64_encode(&pubkey);

    let mut hello = test_worker_hello("temp", "n-act", Some(&act.secret));
    hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
    hello.pubkey = Some(pub_b64.clone());
    hello.worker_name = Some("Edge Worker".to_string());
    hello.hostname = "Build_PC.local".to_string();
    hello.tags = vec!["edge".into(), "unapproved-admin".into()];

    let (welcome, conn) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        hello,
        Some("__activate__"),
        &pkcs8_b64,
        false,
    )
    .await;
    assert!(welcome.ok, "{welcome:?}");
    let assigned_id = welcome.worker_id.clone().unwrap();
    assert!(
        assigned_id.starts_with("edge-worker-build-pc-local-"),
        "unexpected assigned_id: {assigned_id}"
    );

    // Unapproved hello tag stripped; only approved tag kept.
    let view = core
        .list_workers()
        .into_iter()
        .find(|w| w.id == assigned_id)
        .unwrap();
    assert!(view.has_identity);
    assert_eq!(view.identity_status, IdentityStatus::Active);
    assert_eq!(view.tags, vec!["edge".to_string()]);
    assert_eq!(view.approved_tags, Some(vec!["edge".to_string()]));

    // Activation token is now exhausted (single-use).
    let mut exhaust_hello = test_worker_hello("temp2", "n-act2", Some(&act.secret));
    exhaust_hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
    exhaust_hello.pubkey = Some(pub_b64.clone());
    let (exhaust_welcome, _) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        exhaust_hello,
        Some("__activate__"),
        &pkcs8_b64,
        false,
    )
    .await;
    assert!(!exhaust_welcome.ok);
    assert_eq!(exhaust_welcome.error.as_deref(), Some("token_exhausted"));

    // Disconnect and reconnect via Ed25519 challenge-response.
    let (h, lines, cli_w) = conn.unwrap();
    drop(cli_w);
    drop(lines);
    h.await.unwrap().unwrap();

    // Wrong signature rejected.
    let mut bad_sig_hello = test_worker_hello(&assigned_id, "n-ed-bad", None);
    bad_sig_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
    bad_sig_hello.pubkey = Some(pub_b64.clone());
    let (bad_welcome, _) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        bad_sig_hello,
        None,
        &pkcs8_b64,
        true,
    )
    .await;
    assert!(!bad_welcome.ok);
    assert_eq!(bad_welcome.error.as_deref(), Some("unauthorized"));

    // Legacy static token hijack attempt for `assigned_id` rejected!
    let legacy_tok = core
        .create_token_with(
            "legacy-wk",
            Role::Worker,
            CreateTokenOpts {
                ttl_secs: Some(600),
                ..Default::default()
            },
        )
        .unwrap();
    let (srv_hijack, cli_hijack) = duplex(8192);
    let (r_h, w_h) = tokio::io::split(srv_hijack);
    let (cli_r_h, _cli_w_h) = tokio::io::split(cli_hijack);
    let mut lines_h = BufReader::new(cli_r_h);
    let hj_task = tokio::spawn(handle_worker(
        r_h,
        w_h,
        peer,
        Arc::clone(&state),
        test_worker_hello(&assigned_id, "n-hj", Some(&legacy_tok.secret)),
    ));
    let hj_line = read_line_capped(&mut lines_h, 16 * 1024)
        .await
        .unwrap()
        .unwrap();
    let hj_welcome: Welcome = serde_json::from_str(hj_line.trim()).unwrap();
    assert!(!hj_welcome.ok);
    assert_eq!(hj_welcome.error.as_deref(), Some("unauthorized"));
    hj_task.await.unwrap().unwrap();

    // Valid Ed25519 reconnect succeeds even if worker tries to inject extra tags.
    let mut ed_hello = test_worker_hello(&assigned_id, "n-ed-ok", None);
    ed_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
    ed_hello.pubkey = Some(pub_b64.clone());
    ed_hello.tags = vec!["edge".into(), "evil".into()];
    let (ed_welcome, conn2) =
        run_ed25519_handshake(Arc::clone(&state), peer, ed_hello, None, &pkcs8_b64, false).await;
    assert!(ed_welcome.ok, "{ed_welcome:?}");
    let view2 = core
        .list_workers()
        .into_iter()
        .find(|w| w.id == assigned_id)
        .unwrap();
    assert_eq!(view2.tags, vec!["edge".to_string()]);

    let (h2, lines2, cli_w2) = conn2.unwrap();
    drop(cli_w2);
    drop(lines2);
    h2.await.unwrap().unwrap();
}

#[tokio::test]
async fn g13_freeze_unfreeze_revoke_reactivate_and_rotate() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let peer: SocketAddr = "127.0.0.1:50602".parse().unwrap();

    let act = core
        .create_activation_token(
            "worker-a",
            ActivationTokenOpts {
                ttl_secs: Some(600),
                max_uses: Some(1),
                allowed_tags: vec!["prod".into()],
                ..Default::default()
            },
        )
        .unwrap();
    let (pkcs8_1, pub_1) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_1_b64 = b64_encode(&pkcs8_1);
    let pub_1_b64 = b64_encode(&pub_1);

    let mut act_hello = test_worker_hello("temp", "n-1", Some(&act.secret));
    act_hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
    act_hello.pubkey = Some(pub_1_b64.clone());
    act_hello.tags = vec!["prod".into()];
    let (w_act, conn1) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        act_hello,
        Some("__activate__"),
        &pkcs8_1_b64,
        false,
    )
    .await;
    assert!(w_act.ok);
    let wid = w_act.worker_id.unwrap();
    let (h1, _l1, _cw1) = conn1.unwrap();

    core.patch_worker(&wid, None, None, Some("keep-note"))
        .unwrap()
        .unwrap();

    // Freeze kicks live worker and rejects reconnect with worker_frozen.
    let (frozen_rec, kicked) = core.freeze_worker_identity(&wid).unwrap().unwrap();
    assert_eq!(frozen_rec.identity_status, IdentityStatus::Frozen);
    assert_eq!(kicked, 1);
    h1.await.unwrap().unwrap();

    let mut frozen_hello = test_worker_hello(&wid, "n-2", None);
    frozen_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
    frozen_hello.pubkey = Some(pub_1_b64.clone());
    let (w_frozen, _) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        frozen_hello,
        None,
        &pkcs8_1_b64,
        false,
    )
    .await;
    assert!(!w_frozen.ok);
    assert_eq!(w_frozen.error.as_deref(), Some("worker_frozen"));

    // Unfreeze lets it reconnect.
    let unfrozen = core.unfreeze_worker_identity(&wid).unwrap().unwrap();
    assert_eq!(unfrozen.identity_status, IdentityStatus::Active);
    let mut unfr_hello = test_worker_hello(&wid, "n-3", None);
    unfr_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
    unfr_hello.pubkey = Some(pub_1_b64.clone());
    let (w_unfr, conn2) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        unfr_hello,
        None,
        &pkcs8_1_b64,
        false,
    )
    .await;
    assert!(w_unfr.ok);
    let (h2, _l2, _cw2) = conn2.unwrap();

    // Key rotation: rotate from key1 -> key2; old key1 rejected, new key2 accepted.
    drop(_cw2);
    drop(_l2);
    h2.await.unwrap().unwrap();

    let (pkcs8_2, pub_2) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_2_b64 = b64_encode(&pkcs8_2);
    let pub_2_b64 = b64_encode(&pub_2);
    let mut rot_hello = test_worker_hello(&wid, "n-rot", None);
    rot_hello.auth_mode = Some(WORKER_AUTH_ROTATE.to_string());
    rot_hello.pubkey = Some(pub_1_b64.clone());
    rot_hello.new_pubkey = Some(pub_2_b64.clone());
    let (w_rot, conn_rot) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        rot_hello,
        None,
        &pkcs8_1_b64,
        false,
    )
    .await;
    assert!(w_rot.ok, "{w_rot:?}");
    let (h_rot, _lr, _cwr) = conn_rot.unwrap();
    drop(_cwr);
    drop(_lr);
    h_rot.await.unwrap().unwrap();

    let mut old_key_hello = test_worker_hello(&wid, "n-old", None);
    old_key_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
    old_key_hello.pubkey = Some(pub_1_b64.clone());
    let (w_old, _) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        old_key_hello,
        None,
        &pkcs8_1_b64,
        false,
    )
    .await;
    assert!(!w_old.ok);
    assert_eq!(w_old.error.as_deref(), Some("unauthorized"));

    let mut new_key_hello = test_worker_hello(&wid, "n-new", None);
    new_key_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
    new_key_hello.pubkey = Some(pub_2_b64.clone());
    let (w_new, conn_new) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        new_key_hello,
        None,
        &pkcs8_2_b64,
        false,
    )
    .await;
    assert!(w_new.ok);
    let (h_new, _ln, _cwn) = conn_new.unwrap();

    // Revoke kicks live worker and rejects reconnect with unauthorized.
    let (rev_rec, rev_kicked) = core.revoke_worker_identity(&wid).unwrap().unwrap();
    assert_eq!(rev_rec.identity_status, IdentityStatus::Revoked);
    assert_eq!(rev_kicked, 1);
    h_new.await.unwrap().unwrap();

    let mut rev_hello = test_worker_hello(&wid, "n-rev", None);
    rev_hello.auth_mode = Some(WORKER_AUTH_ED25519.to_string());
    rev_hello.pubkey = Some(pub_2_b64.clone());
    let (w_rev, _) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        rev_hello,
        None,
        &pkcs8_2_b64,
        false,
    )
    .await;
    assert!(!w_rev.ok);
    assert_eq!(w_rev.error.as_deref(), Some("unauthorized"));

    // Reactivate with key3: preserves notes & approved_tags!
    let react = core.create_reactivation_token(&wid, 300).unwrap().unwrap();
    let (pkcs8_3, pub_3) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_3_b64 = b64_encode(&pkcs8_3);
    let pub_3_b64 = b64_encode(&pub_3);
    let mut react_hello = test_worker_hello("temp", "n-react", Some(&react.secret));
    react_hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
    react_hello.pubkey = Some(pub_3_b64.clone());
    let (w_react, conn_react) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        react_hello,
        Some("__activate__"),
        &pkcs8_3_b64,
        false,
    )
    .await;
    assert!(w_react.ok, "{w_react:?}");
    assert_eq!(w_react.worker_id.as_deref(), Some(wid.as_str()));
    let rec_after = core
        .list_workers()
        .into_iter()
        .find(|w| w.id == wid)
        .unwrap();
    assert_eq!(rec_after.notes, "keep-note");
    assert_eq!(rec_after.approved_tags, Some(vec!["prod".to_string()]));
    assert_eq!(rec_after.identity_status, IdentityStatus::Active);

    let (h_react, lr3, cwr3) = conn_react.unwrap();
    drop(cwr3);
    drop(lr3);
    h_react.await.unwrap().unwrap();
}

#[tokio::test]
async fn disable_legacy_worker_token_rejects_legacy_handshake() {
    let state = Arc::new(FleetState::new(
        FleetServerConfig {
            disable_legacy_worker_token: true,
            ..Default::default()
        },
        None,
    ));
    let core = state.admin_core();
    let peer: SocketAddr = "127.0.0.1:50603".parse().unwrap();

    let tok = core
        .create_token_with(
            "legacy-only",
            Role::Worker,
            CreateTokenOpts {
                ttl_secs: Some(600),
                ..Default::default()
            },
        )
        .unwrap();

    let (srv, cli) = duplex(8192);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, _cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r);
    let h = tokio::spawn(handle_worker(
        r,
        w,
        peer,
        Arc::clone(&state),
        test_worker_hello("w-legacy", "n-leg", Some(&tok.secret)),
    ));
    let line = read_line_capped(&mut lines, 16 * 1024)
        .await
        .unwrap()
        .unwrap();
    let welcome: Welcome = serde_json::from_str(line.trim()).unwrap();
    assert!(!welcome.ok);
    assert_eq!(welcome.error.as_deref(), Some("unauthorized"));
    h.await.unwrap().unwrap();
}

#[tokio::test]
async fn g13_rotate_while_pending_keeps_key_and_returns_pending_approval() {
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let core = state.admin_core();
    let peer: SocketAddr = "127.0.0.1:50611".parse().unwrap();
    let act = core
        .create_activation_token(
            "pend-box",
            ActivationTokenOpts {
                ttl_secs: Some(600),
                max_uses: Some(1),
                require_approval: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    let (pkcs8, pubkey) = identity::generate_ed25519_keypair().unwrap();
    let pkcs8_b64 = b64_encode(&pkcs8);
    let pub_b64 = b64_encode(&pubkey);
    let mut hello = test_worker_hello("temp", "n-pa", Some(&act.secret));
    hello.auth_mode = Some(WORKER_AUTH_ACTIVATE.to_string());
    hello.pubkey = Some(pub_b64.clone());
    let (w0, _) = run_ed25519_handshake(
        Arc::clone(&state),
        peer,
        hello,
        Some("__activate__"),
        &pkcs8_b64,
        false,
    )
    .await;
    assert!(!w0.ok);
    assert_eq!(w0.error.as_deref(), Some("pending_approval"));
    let wid = core.list_workers().pop().unwrap().id;
    assert!(!state.inventory.get(&wid).unwrap().approved);

    let (_pkcs8_2, pub_2) = identity::generate_ed25519_keypair().unwrap();
    let mut rot = test_worker_hello(&wid, "n-pr", None);
    rot.auth_mode = Some(WORKER_AUTH_ROTATE.to_string());
    rot.pubkey = Some(pub_b64.clone());
    rot.new_pubkey = Some(b64_encode(&pub_2));
    let (w_rot, _) =
        run_ed25519_handshake(Arc::clone(&state), peer, rot, None, &pkcs8_b64, false).await;
    assert!(!w_rot.ok);
    assert_eq!(w_rot.error.as_deref(), Some("pending_approval"));
    assert_eq!(
        state
            .inventory
            .get(&wid)
            .unwrap()
            .identity_pubkey
            .as_deref(),
        Some(pub_b64.as_str())
    );
}

#[tokio::test]
async fn prompt_request_and_task_handle_timeout_zero_is_unlimited_and_positive_times_out() {
    // 1. PromptRequest::from_params parses 0, positive, and default (1800).
    let zero_req = PromptRequest::from_params(&json!({
        "selector": "w-to",
        "prompt": "long task",
        "timeout_secs": 0
    }))
    .unwrap();
    assert_eq!(zero_req.timeout_secs, 0);

    let pos_req = PromptRequest::from_params(&json!({
        "selector": "w-to",
        "prompt": "short task",
        "timeout_secs": 1
    }))
    .unwrap();
    assert_eq!(pos_req.timeout_secs, 1);

    let def_req = PromptRequest::from_params(&json!({
        "selector": "w-to",
        "prompt": "default task"
    }))
    .unwrap();
    assert_eq!(def_req.timeout_secs, 1800);

    // 2. End-to-end TaskHandle::wait_with_grace over duplex RPC.
    let cfg = FleetServerConfig {
        heartbeat: Duration::from_secs(86_400),
        ping_timeout: Duration::from_secs(86_400),
        ..FleetServerConfig::default()
    };
    let state = Arc::new(FleetState::new(cfg, None));
    let mut hello = test_worker_hello("w-to", "node-to", None);
    hello.caps.prompt = true;
    hello.caps.max_tasks = 2;
    let (srv, cli) = duplex(16 * 1024);
    let (srv_r, srv_w) = tokio::io::split(srv);
    let (cli_r, mut cli_w) = tokio::io::split(cli);
    let worker_task = tokio::spawn(handle_worker(
        srv_r,
        srv_w,
        "127.0.0.1:50620".parse().unwrap(),
        Arc::clone(&state),
        hello,
    ));

    // Read the initial welcome line from server.
    let mut cli_lines = BufReader::new(cli_r);
    let mut welcome_line = String::new();
    cli_lines.read_line(&mut welcome_line).await.unwrap();
    assert!(welcome_line.contains("\"ok\":true"));

    let (finish_zero_tx, finish_zero_rx) = tokio::sync::oneshot::channel::<()>();
    let (seen_zero_tx, seen_zero_rx) = tokio::sync::oneshot::channel::<Option<u64>>();
    let (seen_cancel_tx, seen_cancel_rx) = tokio::sync::oneshot::channel::<String>();
    let mock_worker = tokio::spawn(async move {
        let mut finish_zero_rx = Some(finish_zero_rx);
        let mut seen_zero_tx = Some(seen_zero_tx);
        let mut seen_cancel_tx = Some(seen_cancel_tx);
        let mut line = String::new();
        loop {
            line.clear();
            let n = cli_lines.read_line(&mut line).await.unwrap();
            if n == 0 {
                break;
            }
            let msg: Value = serde_json::from_str(line.trim()).unwrap();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "fleet/run_task" {
                let id = msg["id"].clone();
                let params: RunTaskParams = serde_json::from_value(msg["params"].clone()).unwrap();
                let ack = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "accepted": true }
                });
                let mut out = serde_json::to_string(&ack).unwrap();
                out.push('\n');
                cli_w.write_all(out.as_bytes()).await.unwrap();
                cli_w.flush().await.unwrap();

                if params.timeout_secs == Some(0) {
                    if let Some(tx) = seen_zero_tx.take() {
                        let _ = tx.send(params.timeout_secs);
                    }
                    if let Some(rx) = finish_zero_rx.take() {
                        let _ = rx.await;
                    }
                    let done = json!({
                        "jsonrpc": "2.0",
                        "method": "fleet/task_done",
                        "params": {
                            "task_id": params.task_id,
                            "stop_reason": "end_turn",
                            "error": null,
                            "duration_ms": 100
                        }
                    });
                    let mut out = serde_json::to_string(&done).unwrap();
                    out.push('\n');
                    cli_w.write_all(out.as_bytes()).await.unwrap();
                    cli_w.flush().await.unwrap();
                }
            } else if method == "fleet/cancel" {
                let tid = msg["params"]["task_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if let Some(tx) = seen_cancel_tx.take() {
                    let _ = tx.send(tid);
                }
                let ack = json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {}
                });
                let mut out = serde_json::to_string(&ack).unwrap();
                out.push('\n');
                cli_w.write_all(out.as_bytes()).await.unwrap();
                cli_w.flush().await.unwrap();
                break;
            }
        }
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while state.worker("w-to").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // timeout_secs == 0: worker receives Some(0) and wait_with_grace(ZERO) does NOT time out.
    let handle_zero = state
        .start_prompt(&zero_req, TaskOwner::Admin(1), None, None)
        .await
        .unwrap();
    assert_eq!(seen_zero_rx.await.unwrap(), Some(0));
    let mut wait_zero = tokio::spawn(handle_zero.wait_with_grace(Duration::ZERO));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        !wait_zero.is_finished(),
        "timeout_secs=0 task must not time out even with zero grace"
    );
    let _ = finish_zero_tx.send(());
    let done_val = (&mut wait_zero).await.unwrap().unwrap();
    assert_eq!(done_val["stop_reason"], "end_turn");

    // timeout_secs == 1: wait_with_grace(ZERO) DOES time out after ~1s and cancels on worker.
    let handle_pos = state
        .start_prompt(&pos_req, TaskOwner::Admin(2), None, None)
        .await
        .unwrap();
    let expected_tid = handle_pos.task_id.clone();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        handle_pos.wait_with_grace(Duration::ZERO),
    )
    .await
    .expect("positive timeout must fire")
    .unwrap_err();
    assert_eq!(err.0, ERR_TIMEOUT);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), seen_cancel_rx)
            .await
            .unwrap()
            .unwrap(),
        expected_tid
    );

    let _ = mock_worker.await;
    worker_task.abort();
}

/// Inserts a pending approval raised by `(worker_id, worker_conn_id)` that expires at
/// `expires_ms`. The reply sender stays in the map, as it does for a live request.
fn insert_grace_test_approval(
    state: &FleetState,
    approval_id: &str,
    worker_id: &str,
    worker_conn_id: u64,
    expires_ms: u64,
) {
    let (reply, _reply_rx) = oneshot::channel();
    state.approvals.lock().unwrap().insert(
        approval_id.to_string(),
        ApprovalEntry {
            approval_id: approval_id.to_string(),
            task_id: "task-grace".to_string(),
            worker_id: worker_id.to_string(),
            worker_conn_id,
            owner: TaskOwner::Ctl(1),
            title: "grace test".to_string(),
            kind: None,
            summary: "grace test".to_string(),
            created_ms: now_ms(),
            expires_ms,
            reply,
            scope: None,
            recommendation: None,
        },
    );
}

#[test]
fn pending_approval_remaining_matches_worker_connection() {
    let state = FleetState::new(FleetServerConfig::default(), None);
    assert_eq!(state.pending_approval_remaining("w1", 7), None);

    insert_grace_test_approval(&state, "ap-1", "w1", 7, now_ms() + 60_000);
    let rem = state
        .pending_approval_remaining("w1", 7)
        .expect("pending approval on w1/conn 7");
    assert!(
        rem > Duration::from_secs(50) && rem <= Duration::from_secs(60),
        "remaining should be ~60s, got {rem:?}"
    );
    // The maximum over all matching entries wins: a shorter one must not shrink it.
    insert_grace_test_approval(&state, "ap-2", "w1", 7, now_ms() + 10_000);
    let rem = state.pending_approval_remaining("w1", 7).unwrap();
    assert!(
        rem > Duration::from_secs(50),
        "max must be kept, got {rem:?}"
    );

    // Other connection of the same worker, and other worker with the same conn id: no match.
    assert_eq!(state.pending_approval_remaining("w1", 8), None);
    assert_eq!(state.pending_approval_remaining("w2", 7), None);

    // An already-expired (not yet removed) entry never extends a wait.
    insert_grace_test_approval(&state, "ap-3", "w3", 1, now_ms().saturating_sub(1_000));
    assert_eq!(state.pending_approval_remaining("w3", 1), None);
}

#[tokio::test]
async fn approval_grace_ignores_stale_expired_entry() {
    // A stale entry whose waiter is gone must not keep a call alive forever.
    let state = FleetState::new(FleetServerConfig::default(), None);
    insert_grace_test_approval(&state, "ap-stale", "w1", 1, now_ms().saturating_sub(1_000));
    let started = std::time::Instant::now();
    let res = state
        .await_with_approval_grace(
            "w1",
            1,
            Duration::from_millis(100),
            std::future::pending::<()>(),
        )
        .await;
    assert!(res.is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn approval_grace_does_not_time_out_while_human_decides() {
    let state = FleetState::new(FleetServerConfig::default(), None);
    let call_timeout = Duration::from_millis(100);
    // The approval outlives the call timeout by a wide margin.
    insert_grace_test_approval(&state, "ap-human", "w1", 1, now_ms() + 5_000);

    // The human decides after the call timeout has already fired: the entry is removed on
    // resolution and the underlying call then completes.
    let fut = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        state.approvals.lock().unwrap().remove("ap-human");
        42u32
    };
    let out = state
        .await_with_approval_grace("w1", 1, call_timeout, fut)
        .await;
    assert_eq!(
        out.expect("a pending approval must extend the call deadline"),
        42
    );
    assert_eq!(state.pending_approval_remaining("w1", 1), None);
}

#[tokio::test]
async fn approval_grace_times_out_without_pending_approval() {
    let state = FleetState::new(FleetServerConfig::default(), None);
    let started = std::time::Instant::now();
    let out = state
        .await_with_approval_grace(
            "w1",
            1,
            Duration::from_millis(100),
            std::future::pending::<()>(),
        )
        .await;
    assert!(out.is_err(), "no pending approval: the call must time out");
    assert!(started.elapsed() < Duration::from_secs(2));

    // An approval on a different connection of the same worker must not extend this call.
    insert_grace_test_approval(&state, "ap-other-conn", "w1", 2, now_ms() + 5_000);
    let out = state
        .await_with_approval_grace(
            "w1",
            1,
            Duration::from_millis(100),
            std::future::pending::<()>(),
        )
        .await;
    assert!(out.is_err(), "approval on conn 2 must not extend conn 1");
}

#[tokio::test]
async fn approval_grace_is_bounded_by_approval_expiry() {
    let state = FleetState::new(FleetServerConfig::default(), None);
    let call_timeout = Duration::from_millis(100);
    // The approval expires in ~300ms. The expiry path (mirrored here) removes the entry at
    // expiry; the worker never answers the call itself.
    insert_grace_test_approval(&state, "ap-expiring", "w1", 1, now_ms() + 300);
    let fut = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        state.approvals.lock().unwrap().remove("ap-expiring");
        std::future::pending::<()>().await;
    };
    let started = std::time::Instant::now();
    let out = state
        .await_with_approval_grace("w1", 1, call_timeout, fut)
        .await;
    assert!(out.is_err(), "grace must end once the approval has expired");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "grace must be bounded by expiry, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn full_auto_worker_approvals_allow_only_main_agent_and_handoff_origins() {
    use crate::admin::agent::AdminAgentConfig;
    use crate::admin::auth::AdminPrincipal;
    use crate::config::BackendPreset;
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::registry::{ConnEntry, ConnKind};
    use crate::fleet::tokens::AdminLevel;
    use crate::main_agent::{MainAgentHub, MainAgentOptions, MainApprovalMode};
    use crate::project_gate::GateHolder;

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));

    let (kill_tx1, _) = watch::channel(false);
    let _g_main = state.registry.register(ConnEntry {
        conn_id: 701,
        kind: ConnKind::AdminAgent,
        peer: "127.0.0.1:40701".parse().unwrap(),
        token_id: INTERNAL_MAIN_AGENT_TOKEN_ID.to_string(),
        token_name: "Main Agent".to_string(),
        connected_at: Instant::now(),
        kill: kill_tx1,
    });
    let (kill_tx2, _) = watch::channel(false);
    let _g_cli = state.registry.register(ConnEntry {
        conn_id: 702,
        kind: ConnKind::Ctl {
            client: "cli".to_string(),
        },
        peer: "127.0.0.1:40702".parse().unwrap(),
        token_id: "tk_cli".to_string(),
        token_name: "cli-ctl".to_string(),
        connected_at: Instant::now(),
        kill: kill_tx2,
    });
    let (kill_tx3, _) = watch::channel(false);
    let _g_web_agent = state.registry.register(ConnEntry {
        conn_id: 703,
        kind: ConnKind::AdminAgent,
        peer: "127.0.0.1:40703".parse().unwrap(),
        token_id: crate::fleet::tokens::INTERNAL_ADMIN_AGENT_TOKEN_ID.to_string(),
        token_name: "Admin Agent".to_string(),
        connected_at: Instant::now(),
        kill: kill_tx3,
    });

    let peer: SocketAddr = "127.0.0.1:50520".parse().unwrap();
    let mut h1 = test_worker_hello("w-fa", "n-fa", None);
    h1.caps.remote_approval = true;
    h1.caps.subdir = true;
    h1.caps.scope = true;
    h1.caps.max_tasks = 8;
    let (srv1, cli1) = duplex(64 * 1024);
    let (r1, w1) = tokio::io::split(srv1);
    let (cli_r1, mut cli_w1) = tokio::io::split(cli1);
    let mut lines1 = BufReader::new(cli_r1).lines();
    let wh1 = tokio::spawn(handle_worker(r1, w1, peer, Arc::clone(&state), h1));
    let welcome: Welcome =
        serde_json::from_str(&lines1.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok);

    let recorded_scope_grants: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
    let scope_grants_ref = Arc::clone(&recorded_scope_grants);
    let responder = tokio::spawn(async move {
        while let Ok(Some(line)) = lines1.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let method = msg.get("method").and_then(Value::as_str);
            let result = match method {
                Some("fleet/run_task") => json!({ "accepted": true }),
                Some("scope/grant") => {
                    scope_grants_ref.lock().unwrap().push(msg["params"].clone());
                    json!({ "ok": true })
                }
                _ => json!({}),
            };
            if let Some(id) = msg.get("id").filter(|v| !v.is_null()) {
                let mut out = serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }))
                .unwrap();
                out.push('\n');
                if cli_w1.write_all(out.as_bytes()).await.is_err() {
                    break;
                }
                let _ = cli_w1.flush().await;
            }
        }
    });

    let worker = state.worker("w-fa").unwrap();
    let mut events = state.subscribe_fleet_events();
    let mk_req = || PromptRequest {
        selector: "w-fa".to_string(),
        prompt: "work".to_string(),
        backend: None,
        model: None,
        reasoning: None,
        timeout_secs: 60,
        queue_secs: 5,
        show_thoughts: false,
        advisor: None,
        resume_session: None,
    };

    // 1. Under Ask, a Main-Agent-origin task still posts a pending approval.
    let task_ask = state
        .start_prompt(&mk_req(), TaskOwner::Ctl(701), None, None)
        .await
        .ok()
        .unwrap();
    let ask_tid = task_ask.task_id.clone();
    let st = Arc::clone(&state);
    let wk = Arc::clone(&worker);
    let ask_call = tokio::spawn(async move {
        st.handle_permission_request(
            &wk,
            json!({
                "task_id": ask_tid,
                "title": "Ask command",
                "kind": "execute",
                "summary": "SECRET_ASK_SUMMARY",
                "timeout_secs": 30
            }),
        )
        .await
    });
    let ap_ask = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                events.recv().await.unwrap()
            {
                return approval_id;
            }
        }
    })
    .await
    .unwrap();
    assert!(
        state
            .resolve_approval(
                &ap_ask,
                false,
                ApprovalAuthority::AdminFull,
                AuditActor::new("admin_web").token("tk_adm", "alice-admin"),
            )
            .unwrap()
    );
    assert_eq!(ask_call.await.unwrap()["decision"], "deny");

    // 2. Under AutoAll, a Main-Agent-origin worker approval ALSO stays pending;
    //    switching to FullAuto resolves that pending approval immediately.
    main.set_approval_mode(MainApprovalMode::AutoAll).unwrap();
    let st = Arc::clone(&state);
    let wk = Arc::clone(&worker);
    let ask_tid2 = task_ask.task_id.clone();
    let autoall_call = tokio::spawn(async move {
        st.handle_permission_request(
            &wk,
            json!({
                "task_id": ask_tid2,
                "title": "Pending before full-auto",
                "kind": "execute",
                "summary": "ls",
                "timeout_secs": 30
            }),
        )
        .await
    });
    let ap_autoall = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                events.recv().await.unwrap()
            {
                return approval_id;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(state.list_approvals().len(), 1);

    let admin = AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "tk_adm".to_string(),
        token_name: "alice-admin".to_string(),
    };
    main.set_approval_mode_by(MainApprovalMode::FullAuto, Some(admin))
        .unwrap();
    let resolved_resp = tokio::time::timeout(Duration::from_secs(3), autoall_call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved_resp["decision"], "allow");
    assert_eq!(resolved_resp["approval_id"], ap_autoall);
    assert!(state.list_approvals().is_empty());
    drop(task_ask);
    while events.try_recv().is_ok() {}

    // 3. Under FullAuto, Main Agent (`internal:main-agent`) tasks auto-allow WITHOUT posting a card.
    let task_main = state
        .start_prompt(&mk_req(), TaskOwner::Ctl(701), None, None)
        .await
        .ok()
        .unwrap();
    let main_resp = state
        .handle_permission_request(
            &worker,
            json!({
                "task_id": task_main.task_id,
                "title": "Main agent command",
                "kind": "execute",
                "summary": "SECRET_MAIN_SUMMARY",
                "timeout_secs": 30
            }),
        )
        .await;
    assert_eq!(main_resp["decision"], "allow");
    assert!(state.list_approvals().is_empty());
    let mut saw_req = false;
    let mut saw_res = false;
    while let Ok(ev) = events.try_recv() {
        match ev {
            FleetEvent::WorkerApprovalRequested { .. } => saw_req = true,
            FleetEvent::WorkerApprovalResolved {
                allowed,
                by,
                source,
                ..
            } => {
                assert!(allowed);
                assert_eq!(by, "auto:full-auto");
                assert_eq!(source, "full-auto");
                saw_res = true;
            }
            _ => {}
        }
    }
    assert!(!saw_req, "auto-allowed request must not post a card");
    assert!(saw_res, "auto-allow must emit WorkerApprovalResolved");

    // 4. Under FullAuto, Middle Manager handoff tasks (`GateHolder::MainHandoff`) auto-allow
    //    both normal approvals and `scope` requests.
    let gate_guard = state
        .project_gate
        .acquire(
            "proj-fa",
            GateHolder::MainHandoff {
                turn_id: "h-fa-1".to_string(),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let task_handoff = state
        .start_prompt_with(
            &mk_req(),
            TaskOwner::Admin(0),
            None,
            None,
            Some(TaskProject {
                project_id: "proj-fa".to_string(),
                subdir: "app".to_string(),
                permission: PermissionMode::Ask,
                net_policy: harness_core::net_policy::NetPolicy::default(),
                podman_policy: harness_core::net_policy::PodmanPolicy::default(),
                git_policy: harness_core::net_policy::GitPolicy::default(),
                podman_limits: harness_core::net_policy::PodmanLimits::default(),
            }),
        )
        .await
        .ok()
        .unwrap();
    let handoff_resp = state
        .handle_permission_request(
            &worker,
            json!({
                "task_id": task_handoff.task_id,
                "title": "Handoff write",
                "kind": "edit",
                "summary": "app/main.rs",
                "timeout_secs": 30
            }),
        )
        .await;
    assert_eq!(handoff_resp["decision"], "allow");
    let scope_resp = state
        .handle_permission_request(
            &worker,
            json!({
                "task_id": task_handoff.task_id,
                "title": "Scope read",
                "kind": "scope",
                "summary": "",
                "path_canon": "/work/shared/extra",
                "access": "read",
                "ttl_secs": 60,
                "reason": "shared fixtures",
                "timeout_secs": 30
            }),
        )
        .await;
    assert_eq!(scope_resp["decision"], "allow");
    {
        let grants = recorded_scope_grants.lock().unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0]["grant"]["path"], "/work/shared/extra");
        assert_eq!(grants[0]["grant"]["origin"], "human");
    }
    drop(task_handoff);
    drop(gate_guard);
    while events.try_recv().is_ok() {}

    // 5. Server-issued Main-Agent exec (`exec:tool-1`) auto-allows ONLY for that exact id on
    //    that exact worker connection; spoofed `exec:forged` while in flight, wrong connection id,
    //    or completed/dropped ids MUST NOT auto-allow.
    let main_exec_guard = state.register_main_tool_exec("tool-1", "w-fa", worker.conn_id);
    let exec_resp = state
        .handle_permission_request(
            &worker,
            json!({
                "task_id": "exec:tool-1",
                "title": "Main fleet exec",
                "kind": "execute",
                "summary": "uptime",
                "timeout_secs": 30
            }),
        )
        .await;
    assert_eq!(exec_resp["decision"], "allow");

    // Spoofed `exec:forged` while `tool-1` is STILL in flight on `w-fa` -> MUST ask.
    while events.try_recv().is_ok() {}
    let st = Arc::clone(&state);
    let wk = Arc::clone(&worker);
    let spoof_call = tokio::spawn(async move {
        st.handle_permission_request(
            &wk,
            json!({
                "task_id": "exec:forged",
                "title": "Spoofed exec",
                "kind": "execute",
                "summary": "id",
                "timeout_secs": 30
            }),
        )
        .await
    });
    let ap_spoof = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                events.recv().await.unwrap()
            {
                return approval_id;
            }
        }
    })
    .await
    .expect("spoofed exec:forged must request human approval even while Main exec is in flight");
    state
        .resolve_approval(
            &ap_spoof,
            false,
            ApprovalAuthority::AdminFull,
            AuditActor::new("admin_web").token("tk_adm", "alice-admin"),
        )
        .unwrap();
    assert_eq!(spoof_call.await.unwrap()["decision"], "deny");

    // An exec_id registered for a different worker connection is rejected for this worker.
    let other_conn_guard =
        state.register_main_tool_exec("tool-other-conn", "w-fa", worker.conn_id + 999);
    let wrong_conn_resp = state
        .handle_permission_request(
            &worker,
            json!({
                "task_id": "exec:tool-other-conn",
                "title": "Wrong conn exec",
                "kind": "execute",
                "summary": "id",
                "timeout_secs": 30
            }),
        )
        .await;
    assert_eq!(wrong_conn_resp["decision"], "deny");
    assert_eq!(wrong_conn_resp["reason"], "unknown exec");
    drop(other_conn_guard);

    // Once the Main exec finishes/drops, its id is no longer treated as Main.
    drop(main_exec_guard);
    while events.try_recv().is_ok() {}
    let st = Arc::clone(&state);
    let wk = Arc::clone(&worker);
    let stale_call = tokio::spawn(async move {
        st.handle_permission_request(
            &wk,
            json!({
                "task_id": "exec:tool-1",
                "title": "Stale main exec",
                "kind": "execute",
                "summary": "uptime",
                "timeout_secs": 30
            }),
        )
        .await
    });
    let ap_stale = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                events.recv().await.unwrap()
            {
                return approval_id;
            }
        }
    })
    .await
    .expect("completed/removed exec id must ask");
    state
        .resolve_approval(
            &ap_stale,
            false,
            ApprovalAuthority::AdminFull,
            AuditActor::new("admin_web").token("tk_adm", "alice-admin"),
        )
        .unwrap();
    assert_eq!(stale_call.await.unwrap()["decision"], "deny");

    // 6. Streamed Main-origin exec (`exec:x-main-stream`) auto-allows, while non-Main-Agent
    //    origins (CLI ctl, web Admin, Web/Telegram AdminAgent `internal:admin-agent`, non-main
    //    streamed exec) MUST keep asking under FullAuto.
    let (main_ex_tx, _main_ex_rx) = mpsc::channel(4);
    state.execs.lock().unwrap().insert(
        "x-main-stream".to_string(),
        ExecEntry {
            worker_id: "w-fa".to_string(),
            worker_conn_id: worker.conn_id,
            is_main_origin: true,
            tx: main_ex_tx,
            pending_gap: Arc::new(AtomicU64::new(0)),
            received: Arc::new(AtomicU64::new(0)),
        },
    );
    let main_stream_resp = state
        .handle_permission_request(
            &worker,
            json!({
                "task_id": "exec:x-main-stream",
                "title": "Main streamed exec",
                "kind": "execute",
                "summary": "hostname",
                "timeout_secs": 30
            }),
        )
        .await;
    assert_eq!(main_stream_resp["decision"], "allow");

    let task_cli = state
        .start_prompt(&mk_req(), TaskOwner::Ctl(702), None, None)
        .await
        .ok()
        .unwrap();
    let task_web_agent = state
        .start_prompt(&mk_req(), TaskOwner::Ctl(703), None, None)
        .await
        .ok()
        .unwrap();
    let task_web = state
        .start_prompt(&mk_req(), TaskOwner::Admin(1), None, None)
        .await
        .ok()
        .unwrap();
    let (ex_tx, _ex_rx) = mpsc::channel(4);
    state.execs.lock().unwrap().insert(
        "x-streamed".to_string(),
        ExecEntry {
            worker_id: "w-fa".to_string(),
            worker_conn_id: worker.conn_id,
            is_main_origin: false,
            tx: ex_tx,
            pending_gap: Arc::new(AtomicU64::new(0)),
            received: Arc::new(AtomicU64::new(0)),
        },
    );

    for (tid, label) in [
        (task_cli.task_id.as_str(), "cli ctl"),
        (task_web_agent.task_id.as_str(), "web/tg admin-agent"),
        (task_web.task_id.as_str(), "web admin"),
        ("exec:x-streamed", "streamed exec"),
    ] {
        while events.try_recv().is_ok() {}
        let st = Arc::clone(&state);
        let wk = Arc::clone(&worker);
        let tid_owned = tid.to_string();
        let call = tokio::spawn(async move {
            st.handle_permission_request(
                &wk,
                json!({
                    "task_id": tid_owned,
                    "title": "Non-main task",
                    "kind": "execute",
                    "summary": "whoami",
                    "timeout_secs": 30
                }),
            )
            .await
        });
        let ap_id = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                    events.recv().await.unwrap()
                {
                    return approval_id;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{label} must request human approval even in FullAuto"));
        state
            .resolve_approval(
                &ap_id,
                false,
                ApprovalAuthority::AdminFull,
                AuditActor::new("admin_web").token("tk_adm", "alice-admin"),
            )
            .unwrap();
        assert_eq!(call.await.unwrap()["decision"], "deny");
    }

    // 7. Audit check: full-auto resolutions record `by: "auto:full-auto"` and `mode_enabled_by`,
    //    and summaries never enter audit records.
    let resolves = state.audit.recent(&AuditQuery {
        limit: 100,
        action_prefix: Some("fleet.approval.resolve".to_string()),
        ..Default::default()
    });
    assert!(resolves.iter().any(|r| {
        r.detail["decision"] == "allow"
            && r.detail["by"] == "auto:full-auto"
            && r.detail["mode_enabled_by"] == "alice-admin"
    }));
    let all_ap = state.audit.recent(&AuditQuery {
        limit: 200,
        action_prefix: Some("fleet.approval.".to_string()),
        ..Default::default()
    });
    for rec in &all_ap {
        let s = rec.detail.to_string();
        assert!(rec.detail.get("summary").is_none());
        assert!(!s.contains("SECRET_MAIN_SUMMARY"));
        assert!(!s.contains("SECRET_ASK_SUMMARY"));
    }

    drop(task_main);
    drop(task_cli);
    drop(task_web_agent);
    drop(task_web);
    responder.abort();
    wh1.abort();
}

#[tokio::test]
async fn full_auto_ctl_exec_binds_server_exec_id_isolates_web_admin_and_expires_on_timeout() {
    use crate::admin::agent::AdminAgentConfig;
    use crate::admin::auth::AdminPrincipal;
    use crate::fleet::tokens::AdminLevel;
    use crate::main_agent::{MainAgentHub, MainAgentOptions, MainApprovalMode};
    use tokio::io::AsyncReadExt;

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));
    let admin = AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "tk_adm".to_string(),
        token_name: "alice-admin".to_string(),
    };
    main.set_approval_mode_by(MainApprovalMode::FullAuto, Some(admin))
        .unwrap();

    // Connect a mock worker capable of sending `fleet/permission_request` back over the same RPC.
    let peer: SocketAddr = "127.0.0.1:50530".parse().unwrap();
    let mut h = test_worker_hello("w-ctl-fa", "n-ctl-fa", None);
    h.caps.remote_approval = true;
    h.caps.max_tasks = 4;
    let (srv_w, cli_w) = duplex(64 * 1024);
    let (wr, ww) = tokio::io::split(srv_w);
    let (mut cli_wr, cli_ww) = tokio::io::split(cli_w);
    let wh = tokio::spawn(handle_worker(wr, ww, peer, Arc::clone(&state), h));

    let mut welcome_bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        cli_wr.read_exact(&mut byte).await.unwrap();
        if byte[0] == b'\n' {
            break;
        }
        welcome_bytes.push(byte[0]);
    }
    let welcome: Welcome = serde_json::from_slice(&welcome_bytes).unwrap();
    assert!(welcome.ok);

    let (worker_rpc, mut worker_reqs, _worker_notifs) =
        RpcClient::spawn_with_limit(cli_wr, cli_ww, 64 * 1024);

    let seen_exec_ids: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let seen_ref = Arc::clone(&seen_exec_ids);
    let stall_next: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
    let stall_ref = Arc::clone(&stall_next);
    let send_spoof_during_main: Arc<AtomicBool> = Arc::new(AtomicBool::new(true));
    let spoof_ref = Arc::clone(&send_spoof_during_main);

    let rpc_for_worker = worker_rpc.clone();
    let worker_task = tokio::spawn(async move {
        while let Some(req) = worker_reqs.recv().await {
            // `fleet/exec` is admitted as the descriptor-backed `shell` tool, so it arrives over
            // the scoped `METHOD_TOOL_CALL_V1`; the legacy method stays accepted for old workers.
            if req.method != "harness/tool_call" && req.method != METHOD_TOOL_CALL_V1 {
                let _ = req.responder.ok(json!({})).await;
                continue;
            }
            let exec_id = req.params["exec_id"].as_str().unwrap_or("").to_string();
            assert!(
                !exec_id.is_empty(),
                "server must pass exec_id: {:?}",
                req.params
            );
            seen_ref.lock().unwrap().push(exec_id.clone());

            if stall_ref.swap(false, Ordering::SeqCst) {
                // Simulate a worker that times out before answering the scoped tool call.
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    drop(req);
                });
                continue;
            }

            let rpc_clone = rpc_for_worker.clone();
            let do_spoof = spoof_ref.swap(false, Ordering::SeqCst);
            tokio::spawn(async move {
                if do_spoof {
                    // Concurrent spoofed id while Main exec is in flight must NOT auto-allow.
                    let spoof_resp = rpc_clone
                        .request(
                            "fleet/permission_request",
                            json!({
                                "task_id": "exec:forged",
                                "title": "Spoofed during Main exec",
                                "kind": "exec",
                                "summary": "id",
                                "timeout_secs": 30
                            }),
                        )
                        .await
                        .unwrap();
                    assert_eq!(spoof_resp["decision"], "deny");
                }
                let perm_resp = rpc_clone
                    .request(
                        "fleet/permission_request",
                        json!({
                            "task_id": format!("exec:{exec_id}"),
                            "title": "Exec command",
                            "kind": "exec",
                            "summary": "echo ok",
                            "timeout_secs": 30
                        }),
                    )
                    .await
                    .unwrap();
                let allowed = perm_resp["decision"] == "allow";
                let _ = req
                    .responder
                    .ok(json!({
                        "output": if allowed { "ok\n" } else { "denied" },
                        "isError": !allowed,
                        "exitCode": if allowed { 0 } else { 1 }
                    }))
                    .await;
            });
        }
    });

    while state.worker("w-ctl-fa").is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let main_tok = state.tokens.register_internal_main_ctl_token().unwrap();
    let web_tok = state.tokens.register_internal_ctl_token().unwrap();
    let mut main_ctl = TestCtl::connect(&state, &main_tok, 50531).await;
    let mut web_ctl = TestCtl::connect(&state, &web_tok, 50532).await;

    let mut events = state.subscribe_fleet_events();
    let st_events = Arc::clone(&state);
    // Any human approval prompt raised during Main exec (the spoofed `exec:forged`) is denied;
    // the real Main `exec:<exec_id>` must auto-allow without posting a card.
    let main_exec_fut = main_ctl.call(
        "fleet/exec",
        json!({ "selector": "w-ctl-fa", "command": "echo ok" }),
    );
    let deny_spoof = tokio::spawn(async move {
        loop {
            if let Ok(FleetEvent::WorkerApprovalRequested {
                approval_id,
                task_id,
                ..
            }) = events.recv().await
            {
                assert_eq!(task_id.as_deref(), Some("exec:forged"));
                st_events
                    .resolve_approval(
                        &approval_id,
                        false,
                        ApprovalAuthority::AdminFull,
                        AuditActor::new("admin_web").token("tk_adm", "alice-admin"),
                    )
                    .unwrap();
                break events;
            }
        }
    });
    let main_res = tokio::time::timeout(Duration::from_secs(5), main_exec_fut)
        .await
        .unwrap();
    assert_eq!(main_res["result"]["ok"], 1, "{main_res}");
    let mut events = deny_spoof.await.unwrap();
    while events.try_recv().is_ok() {}

    // 2. Web Admin Agent (`internal:admin-agent`) exec under FullAuto MUST ask a human.
    let web_exec_fut = web_ctl.call(
        "fleet/exec",
        json!({ "selector": "w-ctl-fa", "command": "echo web" }),
    );
    let st_events2 = Arc::clone(&state);
    let deny_web = tokio::spawn(async move {
        loop {
            if let Ok(FleetEvent::WorkerApprovalRequested {
                approval_id,
                task_id,
                ..
            }) = events.recv().await
            {
                let tid = task_id.unwrap();
                assert!(tid.starts_with("exec:tc-"), "{tid}");
                st_events2
                    .resolve_approval(
                        &approval_id,
                        false,
                        ApprovalAuthority::AdminFull,
                        AuditActor::new("admin_web").token("tk_adm", "alice-admin"),
                    )
                    .unwrap();
                break events;
            }
        }
    });
    let web_res = tokio::time::timeout(Duration::from_secs(5), web_exec_fut)
        .await
        .unwrap();
    // The mock worker reports a human denial as a failed exec; what matters is that it asked.
    assert_eq!(web_res["result"]["ok"], 0, "{web_res}");
    let mut events = deny_web.await.unwrap();
    while events.try_recv().is_ok() {}

    // 3. Timed-out Main `harness/tool_call_v1` removes its `exec_id` on timeout; late permission
    //    requests reusing that id MUST ask and are never treated as Main.
    stall_next.store(true, Ordering::SeqCst);
    let timeout_res = tokio::time::timeout(
        Duration::from_secs(10),
        main_ctl.call(
            "fleet/exec",
            json!({ "selector": "w-ctl-fa", "command": "sleep 10", "timeout_ms": 50 }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(timeout_res["result"]["timeout"], 1, "{timeout_res}");

    let timed_out_exec_id = seen_exec_ids.lock().unwrap().last().unwrap().clone();
    let late_req = tokio::spawn({
        let rpc = worker_rpc.clone();
        let tid = format!("exec:{timed_out_exec_id}");
        async move {
            rpc.request(
                "fleet/permission_request",
                json!({
                    "task_id": tid,
                    "title": "Late timed-out exec",
                    "kind": "exec",
                    "summary": "sleep 10",
                    "timeout_secs": 30
                }),
            )
            .await
            .unwrap()
        }
    });
    let ap_late = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalRequested {
                approval_id,
                task_id,
                ..
            } = events.recv().await.unwrap()
            {
                assert_eq!(
                    task_id.as_deref(),
                    Some(format!("exec:{timed_out_exec_id}").as_str())
                );
                return approval_id;
            }
        }
    })
    .await
    .expect("timed-out Main exec_id must ask instead of auto-allowing");
    state
        .resolve_approval(
            &ap_late,
            false,
            ApprovalAuthority::AdminFull,
            AuditActor::new("admin_web").token("tk_adm", "alice-admin"),
        )
        .unwrap();
    assert_eq!(late_req.await.unwrap()["decision"], "deny");

    drop(main_ctl);
    drop(web_ctl);
    worker_task.abort();
    wh.abort();
}

#[tokio::test]
async fn full_auto_pending_scope_grant_audits_only_after_apply_scope() {
    use crate::admin::agent::AdminAgentConfig;
    use crate::admin::auth::AdminPrincipal;
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::tokens::AdminLevel;
    use crate::main_agent::{MainAgentHub, MainAgentOptions, MainApprovalMode};

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));

    let (kill_tx, _) = watch::channel(false);
    let _g_main = state.registry.register(ConnEntry {
        conn_id: 751,
        kind: ConnKind::AdminAgent,
        peer: "127.0.0.1:40751".parse().unwrap(),
        token_id: INTERNAL_MAIN_AGENT_TOKEN_ID.to_string(),
        token_name: "Main Agent".to_string(),
        connected_at: Instant::now(),
        kill: kill_tx,
    });

    let peer: SocketAddr = "127.0.0.1:50540".parse().unwrap();
    let mut h = test_worker_hello("w-scope-fa", "n-scope-fa", None);
    h.caps.remote_approval = true;
    h.caps.subdir = true;
    h.caps.scope = true;
    h.caps.max_tasks = 4;
    let (srv, cli) = duplex(64 * 1024);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, mut cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r).lines();
    let wh = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), h));
    let welcome: Welcome =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok);

    let fail_grant = Arc::new(AtomicBool::new(true));
    let fail_ref = Arc::clone(&fail_grant);
    let responder = tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let method = msg.get("method").and_then(Value::as_str);
            let payload = match method {
                Some("fleet/run_task") => json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "accepted": true },
                }),
                Some("scope/grant") => {
                    if fail_ref.load(Ordering::SeqCst) {
                        json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "error": { "code": -32000, "message": "worker refused grant" },
                        })
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": { "ok": true },
                        })
                    }
                }
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {},
                }),
            };
            if msg.get("id").is_some_and(|v| !v.is_null()) {
                let mut out = serde_json::to_string(&payload).unwrap();
                out.push('\n');
                if cli_w.write_all(out.as_bytes()).await.is_err() {
                    break;
                }
                let _ = cli_w.flush().await;
            }
        }
    });

    while state.worker("w-scope-fa").is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let worker = state.worker("w-scope-fa").unwrap();
    let project = TaskProject {
        project_id: "proj-scope-fa".to_string(),
        subdir: "app".to_string(),
        permission: PermissionMode::Ask,
        net_policy: harness_core::net_policy::NetPolicy::default(),
        podman_policy: harness_core::net_policy::PodmanPolicy::default(),
        git_policy: harness_core::net_policy::GitPolicy::default(),
        podman_limits: harness_core::net_policy::PodmanLimits::default(),
    };
    let task = state
        .start_prompt_with(
            &PromptRequest {
                selector: "w-scope-fa".to_string(),
                prompt: "work".to_string(),
                backend: None,
                model: None,
                reasoning: None,
                timeout_secs: 60,
                queue_secs: 5,
                show_thoughts: false,
                advisor: None,
                resume_session: None,
            },
            TaskOwner::Ctl(751),
            None,
            None,
            Some(project),
        )
        .await
        .ok()
        .unwrap();

    let mut events = state.subscribe_fleet_events();
    let admin = AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "tk_adm".to_string(),
        token_name: "alice-admin".to_string(),
    };

    // 1. Pending scope grant whose `apply_scope` fails: MUST record deny, NOT allow.
    let st = Arc::clone(&state);
    let wk = Arc::clone(&worker);
    let tid = task.task_id.clone();
    let fail_call = tokio::spawn(async move {
        st.handle_permission_request(
            &wk,
            json!({
                "task_id": tid,
                "title": "Scope read fail",
                "kind": "scope",
                "summary": "",
                "path_canon": "/work/shared/extra1",
                "access": "read",
                "ttl_secs": 60,
                "reason": "shared fixtures",
                "timeout_secs": 30
            }),
        )
        .await
    });
    let ap_fail = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                events.recv().await.unwrap()
            {
                return approval_id;
            }
        }
    })
    .await
    .unwrap();

    main.set_approval_mode_by(MainApprovalMode::FullAuto, Some(admin.clone()))
        .unwrap();
    let fail_resp = tokio::time::timeout(Duration::from_secs(3), fail_call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fail_resp["decision"], "deny");

    let resolved_fail_ev = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalResolved {
                approval_id,
                allowed,
                by,
                ..
            } = events.recv().await.unwrap()
                && approval_id == ap_fail
            {
                return (allowed, by);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(resolved_fail_ev, (false, "auto:full-auto".to_string()));

    let fail_audits: Vec<_> = state
        .audit
        .recent(&AuditQuery {
            limit: 50,
            action_prefix: Some("fleet.approval.resolve".to_string()),
            ..Default::default()
        })
        .into_iter()
        .filter(|r| r.detail["approval_id"] == ap_fail)
        .collect();
    assert_eq!(fail_audits.len(), 1, "{fail_audits:?}");
    assert_eq!(
        fail_audits[0].outcome,
        crate::fleet::audit::AuditOutcome::Denied
    );
    assert_eq!(fail_audits[0].detail["decision"], "deny");

    // 2. Pending scope grant whose `apply_scope` succeeds: records allow after `apply_scope`.
    main.set_approval_mode(MainApprovalMode::Ask).unwrap();
    fail_grant.store(false, Ordering::SeqCst);
    let st = Arc::clone(&state);
    let wk = Arc::clone(&worker);
    let tid = task.task_id.clone();
    let ok_call = tokio::spawn(async move {
        st.handle_permission_request(
            &wk,
            json!({
                "task_id": tid,
                "title": "Scope read ok",
                "kind": "scope",
                "summary": "",
                "path_canon": "/work/shared/extra2",
                "access": "read",
                "ttl_secs": 60,
                "reason": "shared fixtures",
                "timeout_secs": 30
            }),
        )
        .await
    });
    let ap_ok = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalRequested { approval_id, .. } =
                events.recv().await.unwrap()
            {
                return approval_id;
            }
        }
    })
    .await
    .unwrap();

    main.set_approval_mode_by(MainApprovalMode::FullAuto, Some(admin))
        .unwrap();
    let ok_resp = tokio::time::timeout(Duration::from_secs(3), ok_call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ok_resp["decision"], "allow");

    let resolved_ok_ev = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let FleetEvent::WorkerApprovalResolved {
                approval_id,
                allowed,
                by,
                ..
            } = events.recv().await.unwrap()
                && approval_id == ap_ok
            {
                return (allowed, by);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(resolved_ok_ev, (true, "auto:full-auto".to_string()));

    let ok_audits: Vec<_> = state
        .audit
        .recent(&AuditQuery {
            limit: 50,
            action_prefix: Some("fleet.approval.resolve".to_string()),
            ..Default::default()
        })
        .into_iter()
        .filter(|r| r.detail["approval_id"] == ap_ok)
        .collect();
    assert_eq!(ok_audits.len(), 1, "{ok_audits:?}");
    assert_eq!(ok_audits[0].outcome, crate::fleet::audit::AuditOutcome::Ok);
    assert_eq!(ok_audits[0].detail["decision"], "allow");

    drop(task);
    responder.abort();
    wh.abort();
}

#[tokio::test]
async fn worker_knowledge_call_rpc_derives_project_from_task_and_enforces_isolation() {
    use crate::admin::agent::AdminAgentConfig;
    use crate::main_agent::{MainAgentHub, MainAgentOptions};
    use crate::projects::ProjectSpec;
    use harness_core::fleet::proto::{
        KNOWLEDGE_CALL, KnowledgeCallOutcome, KnowledgeCallParams, KnowledgeCallResult,
    };

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));

    // Seed a confidential page in `proj-b` via Main Agent.
    main.call_tool(
        "knowledge",
        &json!({
            "action": "upsert",
            "project_id": "proj-b",
            "slug": "secret-arch",
            "kind": "architecture",
            "title": "Project B Architecture",
            "body": "CONFIDENTIAL_PROJ_B_BODY",
        }),
        None,
    )
    .await
    .unwrap();

    // Connect two workers: `w-a` (running a task for `proj-a`) and `w-b` (non-project task).
    let spawn_mock_worker = |id: &'static str, peer_port: u16, state: Arc<FleetState>| async move {
        let peer: SocketAddr = format!("127.0.0.1:{peer_port}").parse().unwrap();
        let mut h = test_worker_hello(id, &format!("n-{id}"), None);
        h.caps.subdir = true;
        h.caps.knowledge_relay = true;
        h.caps.max_tasks = 4;
        let (srv, cli) = duplex(64 * 1024);
        let (r, w) = tokio::io::split(srv);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let mut lines = BufReader::new(cli_r).lines();
        let wh = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), h));
        let welcome: Welcome =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(welcome.ok);
        while state.worker(id).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let handle = state.worker(id).unwrap();
        (handle, lines, cli_w, wh)
    };

    let (worker_a, mut lines_a, mut cli_w_a, wh_a) =
        spawn_mock_worker("w-kb-a", 50620, Arc::clone(&state)).await;
    let (worker_b, mut lines_b, mut cli_w_b, wh_b) =
        spawn_mock_worker("w-kb-b", 50621, Arc::clone(&state)).await;

    // Capture `RunTaskParams` (ticket + knowledge_enabled) sent to each worker.
    let (tx_a, rx_a) = tokio::sync::oneshot::channel::<RunTaskParams>();
    let resp_a = tokio::spawn(async move {
        let mut tx_a = Some(tx_a);
        while let Ok(Some(line)) = lines_a.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("fleet/run_task") {
                if let Some(tx) = tx_a.take() {
                    let params: RunTaskParams =
                        serde_json::from_value(msg["params"].clone()).unwrap();
                    let _ = tx.send(params);
                }
                let mut out = serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "accepted": true },
                }))
                .unwrap();
                out.push('\n');
                let _ = cli_w_a.write_all(out.as_bytes()).await;
                let _ = cli_w_a.flush().await;
            }
        }
    });
    let (tx_b, rx_b) = tokio::sync::oneshot::channel::<RunTaskParams>();
    let resp_b = tokio::spawn(async move {
        let mut tx_b = Some(tx_b);
        while let Ok(Some(line)) = lines_b.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("fleet/run_task") {
                if let Some(tx) = tx_b.take() {
                    let params: RunTaskParams =
                        serde_json::from_value(msg["params"].clone()).unwrap();
                    let _ = tx.send(params);
                }
                let mut out = serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "accepted": true },
                }))
                .unwrap();
                out.push('\n');
                let _ = cli_w_b.write_all(out.as_bytes()).await;
                let _ = cli_w_b.flush().await;
            }
        }
    });

    state
        .projects
        .create(
            ProjectSpec {
                id: "proj-a".to_string(),
                name: "Project A".to_string(),
                worker_id: "w-kb-a".to_string(),
                subdir: "proj-a".to_string(),
                ..ProjectSpec::default()
            },
            "test",
        )
        .unwrap();

    let task_a = state
        .start_prompt_with(
            &PromptRequest {
                selector: "w-kb-a".to_string(),
                prompt: "work".to_string(),
                backend: None,
                model: None,
                reasoning: None,
                timeout_secs: 60,
                queue_secs: 5,
                show_thoughts: false,
                advisor: None,
                resume_session: None,
            },
            TaskOwner::Admin(0),
            None,
            None,
            Some(TaskProject {
                project_id: "proj-a".to_string(),
                subdir: "proj-a".to_string(),
                permission: PermissionMode::Ask,
                net_policy: Default::default(),
                podman_policy: Default::default(),
                git_policy: harness_core::net_policy::GitPolicy::Off,
                podman_limits: Default::default(),
            }),
        )
        .await
        .ok()
        .unwrap();
    let run_a = rx_a.await.unwrap();
    assert!(
        run_a.knowledge_enabled,
        "project task should enable knowledge"
    );

    let task_b = state
        .start_prompt_with(
            &PromptRequest {
                selector: "w-kb-b".to_string(),
                prompt: "work".to_string(),
                backend: None,
                model: None,
                reasoning: None,
                timeout_secs: 60,
                queue_secs: 5,
                show_thoughts: false,
                advisor: None,
                resume_session: None,
            },
            TaskOwner::Admin(0),
            None,
            None,
            None,
        )
        .await
        .ok()
        .unwrap();
    let run_b = rx_b.await.unwrap();
    assert!(
        !run_b.knowledge_enabled,
        "non-project task must NOT enable knowledge"
    );

    // 1. Worker A upserts without `project_id` -> server derives `proj-a` and AuthorRole::Manager.
    let res_val = state
        .handle_knowledge_call(
            &worker_a,
            serde_json::to_value(KnowledgeCallParams {
                req_id: 1,
                task_id: run_a.task_id.clone(),
                ticket: run_a.ticket.clone(),
                args: json!({
                    "action": "upsert",
                    "slug": "notes/a",
                    "kind": "note",
                    "title": "A Note",
                    "body": "Owned by proj-a",
                }),
            })
            .unwrap(),
        )
        .await;
    let parsed: KnowledgeCallResult = serde_json::from_value(res_val).unwrap();
    let ok_text = match parsed.outcome {
        KnowledgeCallOutcome::Ok { text } => text,
        KnowledgeCallOutcome::Err { message } => panic!("expected Ok, got Err: {message}"),
    };
    let meta: Value = serde_json::from_str(&ok_text).unwrap();
    assert_eq!(meta["project_id"], "proj-a");
    assert_eq!(meta["author_role"], "manager");

    // 2. Worker A reads its own project without specifying `project_id`.
    let get_val = state
        .handle_knowledge_call(
            &worker_a,
            serde_json::to_value(KnowledgeCallParams {
                req_id: 2,
                task_id: run_a.task_id.clone(),
                ticket: run_a.ticket.clone(),
                args: json!({ "action": "get", "slug": "notes/a" }),
            })
            .unwrap(),
        )
        .await;
    let get_res: KnowledgeCallResult = serde_json::from_value(get_val).unwrap();
    match get_res.outcome {
        KnowledgeCallOutcome::Ok { text } => assert!(text.contains("Owned by proj-a"), "{text}"),
        KnowledgeCallOutcome::Err { message } => panic!("expected Ok, got Err: {message}"),
    }

    // 3. Project-id isolation: Worker A CANNOT read, search, index, mutate, or cross-link `proj-b`.
    for (req_id, args) in [
        (
            3,
            json!({ "action": "get", "project_id": "proj-b", "slug": "secret-arch" }),
        ),
        (
            4,
            json!({ "action": "search", "project_id": "proj-b", "query": "CONFIDENTIAL" }),
        ),
        (5, json!({ "action": "index", "project_id": "proj-b" })),
        (
            6,
            json!({ "action": "upsert", "project_id": "proj-b", "slug": "pwn", "kind": "note", "title": "Pwn", "body": "x" }),
        ),
        (
            7,
            json!({ "action": "delete", "project_id": "proj-b", "slug": "secret-arch" }),
        ),
        (
            8,
            json!({ "action": "link", "slug": "notes/a", "link_kind": "page", "relation": "related", "target_project_id": "proj-b", "target_slug": "secret-arch" }),
        ),
    ] {
        let val = state
            .handle_knowledge_call(
                &worker_a,
                serde_json::to_value(KnowledgeCallParams {
                    req_id,
                    task_id: run_a.task_id.clone(),
                    ticket: run_a.ticket.clone(),
                    args,
                })
                .unwrap(),
            )
            .await;
        let res: KnowledgeCallResult = serde_json::from_value(val).unwrap();
        assert!(
            matches!(res.outcome, KnowledgeCallOutcome::Err { .. }),
            "req {req_id} targeting proj-b should be denied, got {res:?}"
        );
    }

    // 4. Forged ticket, cross-worker task hijack, and non-project task are all denied.
    let bad_ticket = state
        .handle_knowledge_call(
            &worker_a,
            serde_json::to_value(KnowledgeCallParams {
                req_id: 9,
                task_id: run_a.task_id.clone(),
                ticket: "wrong-ticket".to_string(),
                args: json!({ "action": "index" }),
            })
            .unwrap(),
        )
        .await;
    assert!(matches!(
        serde_json::from_value::<KnowledgeCallResult>(bad_ticket)
            .unwrap()
            .outcome,
        KnowledgeCallOutcome::Err { .. }
    ));

    let hijack = state
        .handle_knowledge_call(
            &worker_b,
            serde_json::to_value(KnowledgeCallParams {
                req_id: 10,
                task_id: run_a.task_id.clone(),
                ticket: run_a.ticket.clone(),
                args: json!({ "action": "index" }),
            })
            .unwrap(),
        )
        .await;
    assert!(matches!(
        serde_json::from_value::<KnowledgeCallResult>(hijack)
            .unwrap()
            .outcome,
        KnowledgeCallOutcome::Err { .. }
    ));

    let non_project = state
        .handle_knowledge_call(
            &worker_b,
            serde_json::to_value(KnowledgeCallParams {
                req_id: 11,
                task_id: run_b.task_id.clone(),
                ticket: run_b.ticket.clone(),
                args: json!({ "action": "index" }),
            })
            .unwrap(),
        )
        .await;
    assert!(matches!(
        serde_json::from_value::<KnowledgeCallResult>(non_project)
            .unwrap()
            .outcome,
        KnowledgeCallOutcome::Err { .. }
    ));

    // 5. Once the project is confined, its own previously readable page is refused too.
    let project = state.projects.get("proj-a").unwrap();
    let mut spec = ProjectSpec::confined(
        "proj-a",
        &project.name,
        &project.worker_id,
        &project.subdir,
        "claude",
    );
    spec.permission = project.permission;
    state.projects.update("proj-a", spec).unwrap();
    let confined = state
        .handle_knowledge_call(
            &worker_a,
            serde_json::to_value(KnowledgeCallParams {
                req_id: 12,
                task_id: run_a.task_id.clone(),
                ticket: run_a.ticket.clone(),
                args: json!({ "action": "get", "slug": "notes/a" }),
            })
            .unwrap(),
        )
        .await;
    match serde_json::from_value::<KnowledgeCallResult>(confined)
        .unwrap()
        .outcome
    {
        KnowledgeCallOutcome::Err { message } => assert!(message.contains("confined"), "{message}"),
        other => panic!("confined project must be refused, got {other:?}"),
    }

    // Constant sanity check.
    assert_eq!(KNOWLEDGE_CALL, "fleet/knowledge_call");

    drop(task_a);
    drop(task_b);
    resp_a.abort();
    resp_b.abort();
    wh_a.abort();
    wh_b.abort();
}

#[tokio::test]
async fn knowledge_refresh_fetches_docs_from_remote_worker_via_files_rpc() {
    use crate::admin::agent::AdminAgentConfig;
    use crate::main_agent::{MainAgentHub, MainAgentOptions};
    use crate::projects::ProjectSpec;

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));

    let peer: SocketAddr = "127.0.0.1:50630".parse().unwrap();
    let mut h = test_worker_hello("w-kb-remote", "n-kb-remote", None);
    h.cwd = "/nonexistent-remote-host/workspace".to_string();
    h.caps.files = true;
    let (srv, cli) = duplex(64 * 1024);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, mut cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r).lines();
    let wh = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), h));
    let welcome: Welcome =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok);

    let root_md = b"# Remote Root Architecture\n\nServed over files/read.\n";
    let legacy_md = b"# Alpha Legacy\n\nRemote legacy doc.\n";
    let overview_md = b"# Alpha Overview\n\nRemote crate overview.\n";
    let api_md = b"# Alpha API\n\nRemote API contract.\n";
    let module_md = b"# Alpha Module\n\nRemote module architecture.\n";
    let responder = tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let id = msg["id"].clone();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let path = msg["params"]["path"].as_str().unwrap_or("");
            let result = match (method, path) {
                ("files/list", "app") => json!({
                    "path": "app",
                    "entries": [
                        { "name": "crates", "kind": "dir", "size": 0, "mtime_secs": 1 },
                        { "name": "architecture.md", "kind": "file", "size": root_md.len(), "mtime_secs": 1 },
                    ],
                    "truncated": false,
                }),
                ("files/list", "app/crates") => json!({
                    "path": "app/crates",
                    "entries": [
                        { "name": "alpha", "kind": "dir", "size": 0, "mtime_secs": 1 },
                        { "name": "evil", "kind": "symlink", "size": 0, "mtime_secs": 1 },
                        { "name": "huge", "kind": "dir", "size": 0, "mtime_secs": 1 },
                    ],
                    "truncated": false,
                }),
                ("files/list", "app/crates/alpha") => json!({
                    "path": "app/crates/alpha",
                    "entries": [
                        { "name": "src", "kind": "dir", "size": 0, "mtime_secs": 1 },
                        { "name": "architecture.md", "kind": "file", "size": legacy_md.len(), "mtime_secs": 1 },
                        { "name": "ARCHITECTURE.md", "kind": "file", "size": overview_md.len(), "mtime_secs": 1 },
                        { "name": "API.md", "kind": "file", "size": api_md.len(), "mtime_secs": 1 },
                    ],
                    "truncated": false,
                }),
                ("files/list", "app/crates/alpha/src") => json!({
                    "path": "app/crates/alpha/src",
                    "entries": [
                        { "name": "fleet", "kind": "dir", "size": 0, "mtime_secs": 1 },
                        { "name": "linked", "kind": "symlink", "size": 0, "mtime_secs": 1 },
                    ],
                    "truncated": false,
                }),
                ("files/list", "app/crates/alpha/src/fleet") => json!({
                    "path": "app/crates/alpha/src/fleet",
                    "entries": [
                        { "name": "ARCH.md", "kind": "symlink", "size": 0, "mtime_secs": 1 },
                        { "name": "server", "kind": "dir", "size": 0, "mtime_secs": 1 },
                    ],
                    "truncated": false,
                }),
                ("files/list", "app/crates/alpha/src/fleet/server") => json!({
                    "path": "app/crates/alpha/src/fleet/server",
                    "entries": [
                        { "name": "ARCH.md", "kind": "file", "size": module_md.len(), "mtime_secs": 1 },
                    ],
                    "truncated": false,
                }),
                ("files/list", "app/crates/huge") => json!({
                    "path": "app/crates/huge",
                    "entries": [
                        { "name": "API.md", "kind": "file", "size": 999_999, "mtime_secs": 1 },
                    ],
                    "truncated": false,
                }),
                ("files/read", path) => {
                    let body: &[u8] = match path {
                        "app/architecture.md" => root_md,
                        "app/crates/alpha/architecture.md" => legacy_md,
                        "app/crates/alpha/ARCHITECTURE.md" => overview_md,
                        "app/crates/alpha/API.md" => api_md,
                        "app/crates/alpha/src/fleet/server/ARCH.md" => module_md,
                        _ => b"# Unexpected read\n",
                    };
                    json!({
                        "b64": b64_encode(body),
                        "offset": 0,
                        "len": body.len(),
                        "eof": true,
                        "size": body.len(),
                    })
                }
                _ => json!({ "entries": [] }),
            };
            let mut out = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }))
            .unwrap();
            out.push('\n');
            let _ = cli_w.write_all(out.as_bytes()).await;
            let _ = cli_w.flush().await;
        }
    });

    while state.worker("w-kb-remote").is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    state
        .projects
        .create(
            ProjectSpec {
                id: "proj-remote".to_string(),
                name: "Remote Project".to_string(),
                worker_id: "w-kb-remote".to_string(),
                subdir: "app".to_string(),
                ..ProjectSpec::default()
            },
            "test",
        )
        .unwrap();

    // First pass ingests the docs and rejects symlinks and the oversized API.
    let first_raw = main
        .call_tool(
            "knowledge",
            &json!({ "action": "refresh", "project_id": "proj-remote" }),
            None,
        )
        .await
        .unwrap();
    let first: Value = serde_json::from_str(&first_raw).unwrap();
    assert_eq!(first["scanned"], 7, "{first}");
    assert_eq!(first["ingested"], 5, "{first}");
    assert_eq!(first["unchanged"], 0, "{first}");
    assert_eq!(first["rejected_count"], 4, "{first}");

    for (slug, expected) in [
        ("architecture", "Served over files/read."),
        ("crates/alpha/architecture", "Remote legacy doc."),
        (
            "crates/alpha/architecture-overview",
            "Remote crate overview.",
        ),
        ("crates/alpha/api", "Remote API contract."),
        (
            "crates/alpha/src/fleet/server/arch",
            "Remote module architecture.",
        ),
    ] {
        let page = main
            .call_tool(
                "knowledge",
                &json!({ "action": "get", "project_id": "proj-remote", "slug": slug }),
                None,
            )
            .await
            .unwrap();
        assert!(page.contains(expected), "{slug}: {page}");
    }

    // Second pass sees identical SHA-256 hashes -> unchanged.
    let second_raw = main
        .call_tool(
            "knowledge",
            &json!({ "action": "refresh", "project_id": "proj-remote" }),
            None,
        )
        .await
        .unwrap();
    let second: Value = serde_json::from_str(&second_raw).unwrap();
    assert_eq!(second["ingested"], 0, "{second}");
    assert_eq!(second["unchanged"], 5, "{second}");

    responder.abort();
    wh.abort();
}

// ---------------------------------------------------------------------------
// S5 Slice B — worker target resolution, bound dispatch & ctl admission tests
// ---------------------------------------------------------------------------

async fn s5_spawn_recording_worker(
    state: &Arc<FleetState>,
    id: &str,
    tag: &str,
    port: u16,
    scoped_tool_call: bool,
    response_mode: &'static str,
) -> (
    tokio::task::JoinHandle<Result<()>>,
    tokio::task::JoinHandle<()>,
    Arc<std::sync::Mutex<Vec<(String, Value)>>>,
) {
    let peer: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let (srv_w, cli_w) = duplex(65536);
    let (wr, ww) = tokio::io::split(srv_w);
    let (cli_wr, mut cli_ww) = tokio::io::split(cli_w);
    let mut hello = test_worker_hello(id, &format!("n-{id}"), None);
    hello.tags = vec![tag.to_string()];
    hello.caps.scoped_tool_call = scoped_tool_call;
    let hw = tokio::spawn(handle_worker(wr, ww, peer, Arc::clone(state), hello));
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded);
    let side = tokio::spawn(async move {
        let mut lines = BufReader::new(cli_wr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                continue;
            };
            if method == "ping" {
                let mut s = serde_json::to_string(
                    &json!({"jsonrpc": "2.0", "id": msg["id"], "result": { "ok": true }}),
                )
                .unwrap();
                s.push('\n');
                let _ = cli_ww.write_all(s.as_bytes()).await;
                let _ = cli_ww.flush().await;
                continue;
            }
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            recorded_clone
                .lock()
                .unwrap()
                .push((method.to_string(), params));
            let result = match (method, response_mode) {
                (METHOD_TOOL_PREFLIGHT_V1, "preflight_deny") => {
                    json!({ "output": "denied mht_0123456789abcdef", "isError": true })
                }
                (METHOD_TOOL_PREFLIGHT_V1, "preflight_malformed") => json!({ "output": "" }),
                (METHOD_TOOL_PREFLIGHT_V1, _) => json!({ "output": "", "isError": false }),
                (METHOD_TOOL_CALL_V1, "call_error") => {
                    json!({ "output": "boom mht_0123456789abcdef", "isError": true })
                }
                (METHOD_TOOL_CALL_V1, "call_malformed") => json!({ "output": "missing flag" }),
                (METHOD_TOOL_CALL_V1, "call_secret") => {
                    json!({ "output": "ok mht_0123456789abcdef", "isError": false })
                }
                (METHOD_TOOL_CALL_V1, _) | ("harness/tool_call", _) => {
                    json!({ "output": "ok", "isError": false })
                }
                _ => continue,
            };
            let mut s = serde_json::to_string(
                &json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
            )
            .unwrap();
            s.push('\n');
            let _ = cli_ww.write_all(s.as_bytes()).await;
            let _ = cli_ww.flush().await;
        }
    });
    for _ in 0..100 {
        if state.workers.lock().unwrap().contains_key(id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (hw, side, recorded)
}

#[test]
fn s5_admit_ctl_tool_and_scope_check_action_rules() {
    use crate::fleet::tokens::AdminLevel;

    let read = admit_ctl_tool("read").unwrap();
    assert_eq!(read.canonical_name(), "read");
    assert_eq!(read.required_action(), "tool");
    assert_eq!(read.remote_spec().unwrap().proxy_name, "worker_read");

    let proxy = admit_ctl_tool("worker_read").unwrap();
    assert_eq!(proxy.canonical_name(), "read");
    assert!(proxy.remote_spec().is_some());

    let mixed = admit_ctl_tool(" Read ").unwrap();
    assert_eq!(mixed.canonical_name(), "read");

    // All five workspace tools are descriptor-backed `Remote` tools, reachable by both the
    // canonical inner name and the `worker_` proxy name.
    let expected = [
        ("ls", "worker_ls", "tool", AdminLevel::Viewer, true),
        ("read", "worker_read", "tool", AdminLevel::Viewer, true),
        ("edit", "worker_edit", "edit", AdminLevel::Operator, false),
        ("shell", "worker_shell", "exec", AdminLevel::Operator, false),
        ("search", "worker_search", "tool", AdminLevel::Viewer, true),
    ];
    for (inner, proxy_name, action, level, read_only) in expected {
        for name in [inner, proxy_name] {
            let admitted = admit_ctl_tool(name).unwrap();
            assert!(matches!(admitted, AdmittedTool::Remote(_)), "{name}");
            assert_eq!(admitted.canonical_name(), inner, "{name}");
            assert_eq!(
                admitted.remote_spec().unwrap().proxy_name,
                proxy_name,
                "{name}"
            );
            assert_eq!(admitted.required_action(), action, "{name}");
            assert_eq!(admitted.required_admin_level(), level, "{name}");
            assert_eq!(admitted.is_read_only(), read_only, "{name}");
            assert!(admitted.required_lease_capability().is_some(), "{name}");
        }
    }

    // Only `subagent` stays on the legacy route until S6 part 2.
    let subagent = admit_ctl_tool("subagent").unwrap();
    assert!(matches!(subagent, AdmittedTool::Legacy { .. }));
    assert!(subagent.remote_spec().is_none());
    assert_eq!(subagent.canonical_name(), "subagent");
    assert_eq!(subagent.required_action(), "subagent");
    assert_eq!(subagent.required_admin_level(), AdminLevel::Operator);
    assert!(!subagent.is_read_only());
    assert!(subagent.required_lease_capability().is_none());

    for rejected in [
        "",
        "   ",
        "fleet",
        "worker_subagent",
        "worker_unknown",
        "mystery",
        "read_upper",
        "worker_read_upper",
    ] {
        assert!(admit_ctl_tool(rejected).is_err(), "{rejected} must fail");
    }

    // Unrestricted and `None` scopes still reject unknown and recursive tools.
    let unrestricted = TokenScope::default();
    for bad in ["mystery", "fleet", "worker_subagent", "worker_unknown"] {
        assert_eq!(
            scope_check_action(Some(&unrestricted), "fleet/tool", &json!({ "name": bad }))
                .unwrap()
                .0,
            ERR_DENIED
        );
        assert_eq!(
            scope_check_action(None, "fleet/tool", &json!({ "name": bad }))
                .unwrap()
                .0,
            ERR_DENIED
        );
    }

    // Proxy name resolves to canonical inner name for tool allowlists.
    let read_only = TokenScope {
        actions: vec!["tool".into()],
        tools: vec!["read".into()],
        ..Default::default()
    };
    assert!(
        scope_check_action(
            Some(&read_only),
            "fleet/tool",
            &json!({ "name": "worker_read" })
        )
        .is_none()
    );
    // A `tool`-scoped token reaches only the read-only proxies, never `worker_edit`/`worker_shell`.
    let tool_only = TokenScope {
        actions: vec!["tool".into()],
        ..Default::default()
    };
    for name in ["worker_ls", "worker_read", "worker_search"] {
        let req = json!({ "name": name });
        assert!(
            scope_check_action(Some(&tool_only), "fleet/tool", &req).is_none(),
            "{name}"
        );
    }
    for name in ["worker_edit", "worker_shell"] {
        let req = json!({ "name": name });
        let denied = scope_check_action(Some(&tool_only), "fleet/tool", &req);
        assert_eq!(denied.map(|d| d.0), Some(ERR_DENIED), "{name}");
    }
    // Scoped ctl tokens can never invoke `fleet/tool_bound`.
    assert_eq!(
        scope_check_action(
            Some(&read_only),
            "fleet/tool_bound",
            &json!({ "dispatch_id": "bd_x" })
        )
        .unwrap()
        .0,
        ERR_DENIED
    );
}

/// Display text of an expected refusal (`allowed` when the call went through).
fn s5_refusal<T, E: std::fmt::Display>(res: std::result::Result<T, E>) -> String {
    match res {
        Ok(_) => "allowed".to_string(),
        Err(err) => err.to_string(),
    }
}

#[tokio::test]
async fn s5_worker_target_authority_project_pinning_and_recheck() {
    use crate::admin::auth::AdminPrincipal;
    use crate::admin::groups::GroupBinding;
    use crate::fleet::tokens::{AdminLevel, CreateTokenOpts, TokenStatus};
    use crate::projects::{ProjectPermission, ProjectSpec, ProjectStatus};
    use harness_core::net_policy::NetPolicy;
    use harness_core::permission::PermissionMode;
    use harness_core::tools::remote_workspace_tool;

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw1, ws1) = spawn_test_worker(&state, "w-a", "web", 54101).await;
    let (hw2, ws2) = spawn_test_worker(&state, "w-b", "db", 54102).await;
    let spec = remote_workspace_tool("read").unwrap();

    state
        .projects
        .create(
            ProjectSpec {
                id: "proj-a".into(),
                name: "Proj A".into(),
                worker_id: "w-a".into(),
                subdir: "app".into(),
                ..ProjectSpec::default()
            },
            "test",
        )
        .unwrap();
    state
        .projects
        .create(
            ProjectSpec {
                id: "proj-b".into(),
                name: "Proj B".into(),
                worker_id: "w-b".into(),
                subdir: "svc".into(),
                ..ProjectSpec::default()
            },
            "test",
        )
        .unwrap();

    let ctl_tok = state
        .tokens
        .create_with(
            "ctl-read-web",
            Role::Ctl,
            CreateTokenOpts {
                scope: Some(TokenScope {
                    workers: vec!["tag:web".into()],
                    actions: vec!["tool".into()],
                    tools: vec!["read".into()],
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let principal = AdminPrincipal {
        level: AdminLevel::Operator,
        token_id: ctl_tok.view.id.clone(),
        token_name: ctl_tok.view.name.clone(),
    };
    let auth = InvocationAuthority::new(principal.clone());
    let prepared = prepare_worker_call(
        &state,
        &auth,
        spec,
        TargetSelector::Project("proj-a".into()),
        json!({ "path": "src/lib.rs" }),
    )
    .unwrap();
    assert_eq!(prepared.tool_name(), "read");
    assert_eq!(prepared.targets().len(), 1);
    assert_eq!(
        prepared.targets()[0]
            .as_worker()
            .project()
            .unwrap()
            .subdir(),
        "app"
    );
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    // Narrower `ctl_scope` intersects with live token scope (same call succeeded above).
    let narrower = auth.clone().with_ctl_scope(Some(TokenScope {
        tools: vec!["ls".into()],
        ..Default::default()
    }));
    assert_eq!(
        s5_refusal(prepare_worker_call(
            &state,
            &narrower,
            spec,
            TargetSelector::Project("proj-a".into()),
            json!({ "path": "src/lib.rs" }),
        )),
        "token scope does not permit tool `read`"
    );

    // An unrestricted worker-wide admin is the control for the rules below.
    let admin_auth = InvocationAuthority::new(AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "cli:admin".into(),
        token_name: "admin".into(),
    });
    let admin_wide = admin_auth.clone().with_allow_worker_wide(true);
    let try_read = |authority: &InvocationAuthority, selector: TargetSelector| {
        prepare_worker_call(&state, authority, spec, selector, json!({ "path": "a" }))
    };

    // Out-of-scope worker is rejected.
    assert_eq!(
        s5_refusal(try_read(&auth, TargetSelector::Project("proj-b".into()))),
        "token scope does not cover worker `w-b`"
    );
    try_read(&admin_auth, TargetSelector::Project("proj-b".into())).unwrap();

    // Project-bound authority rejects other projects, bare workers, and selector fanout.
    let proj_bound = admin_wide.clone().with_bound_project("proj-a");
    try_read(&proj_bound, TargetSelector::Project("proj-a".into())).unwrap();
    for (bad, reason) in [
        (
            TargetSelector::Project("proj-b".into()),
            "project-bound authority for `proj-a` cannot target project `proj-b`",
        ),
        (
            TargetSelector::Worker("w-a".into()),
            "project-bound authority cannot select a worker root",
        ),
        (
            TargetSelector::Fanout("all".into()),
            "project-bound authority cannot select a worker root",
        ),
    ] {
        try_read(&admin_wide, bad.clone()).unwrap();
        assert_eq!(s5_refusal(try_read(&proj_bound, bad)), reason);
    }

    // Bare worker requires explicit worker-wide authority and rejects selector syntax.
    assert_eq!(
        s5_refusal(try_read(&auth, TargetSelector::Worker("w-a".into()))),
        "worker-wide authority is required to target a bare worker"
    );
    let wide = auth.clone().with_allow_worker_wide(true);
    try_read(&wide, TargetSelector::Worker("w-a".into())).unwrap();
    for sel_syntax in ["*", "all", "tag:web", "w-a,w-b"] {
        let reason = s5_refusal(try_read(&wide, TargetSelector::Worker(sel_syntax.into())));
        assert!(
            reason.starts_with("invalid worker_id: "),
            "{sel_syntax}: {reason}"
        );
    }

    // The only remaining legacy tool (`subagent`) cannot run with project confinement. An
    // unrestricted admin isolates the confinement rule from token-scope denials.
    let legacy_err = prepare_admitted_worker_call(
        &state,
        &admin_auth,
        "subagent",
        TargetSelector::Project("proj-a".into()),
        json!({}),
    )
    .unwrap_err();
    assert!(
        legacy_err.to_string().contains("project confinement"),
        "{legacy_err}"
    );

    // Every workspace tool is descriptor-backed, so `ls`/`search` (and the mutating tools) DO
    // prepare under project confinement once the worker advertises them.
    let w_a_ws = state.worker("w-a").unwrap();
    let ws_orig_caps = w_a_ws.caps();
    let mut ws_caps = ws_orig_caps.clone();
    ws_caps.tools = vec![
        "ls".into(),
        "read".into(),
        "edit".into(),
        "shell".into(),
        "search".into(),
    ];
    w_a_ws.set_caps(ws_caps);
    let project_calls = [
        ("ls", json!({})),
        ("search", json!({ "query": "main" })),
        (
            "edit",
            json!({ "path": "a.rs", "old_text": "a", "new_text": "b" }),
        ),
        ("shell", json!({ "command": "id" })),
    ];
    for (name, args) in &project_calls {
        let prepared_ws = prepare_admitted_worker_call(
            &state,
            &admin_auth,
            name,
            TargetSelector::Project("proj-a".into()),
            args.clone(),
        )
        .unwrap_or_else(|e| panic!("{name} must prepare under confinement: {e}"));
        assert_eq!(prepared_ws.tool_name(), *name);
        assert!(prepared_ws.spec().is_some(), "{name}");
    }

    // A `Plan`-mode project still admits the read-only tools but denies `edit` and `shell`.
    let plan_orig_perm = state.projects.get("proj-a").unwrap().permission;
    state
        .projects
        .set_permission(
            "proj-a",
            ProjectPermission {
                mode: PermissionMode::Plan,
                unattended_until: None,
            },
        )
        .unwrap();
    for (name, args) in &project_calls {
        let res = prepare_admitted_worker_call(
            &state,
            &admin_auth,
            name,
            TargetSelector::Project("proj-a".into()),
            args.clone(),
        );
        match *name {
            "edit" | "shell" => {
                let err = res.unwrap_err().to_string();
                assert!(err.contains("plan mode"), "{name}: {err}");
            }
            _ => {
                res.unwrap_or_else(|e| panic!("{name} must stay allowed in plan mode: {e}"));
            }
        }
    }
    state
        .projects
        .set_permission("proj-a", plan_orig_perm)
        .unwrap();
    w_a_ws.set_caps(ws_orig_caps);

    // Stale project binding: pause, permission change, and escape-policy change invalidate recheck.
    state
        .projects
        .set_status("proj-a", ProjectStatus::Paused)
        .unwrap();
    assert_eq!(
        s5_refusal(recheck_prepared_call(&state, &prepared)),
        "project `proj-a` is not active"
    );
    state
        .projects
        .set_status("proj-a", ProjectStatus::Active)
        .unwrap();
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    let orig_perm = state.projects.get("proj-a").unwrap().permission;
    state
        .projects
        .set_permission(
            "proj-a",
            ProjectPermission {
                mode: PermissionMode::Plan,
                unattended_until: None,
            },
        )
        .unwrap();
    assert_eq!(
        s5_refusal(recheck_prepared_call(&state, &prepared)),
        "project `proj-a` configuration changed since preparation"
    );
    state.projects.set_permission("proj-a", orig_perm).unwrap();
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    let (_, prev_net) = state
        .projects
        .set_net_policy("proj-a", NetPolicy::On)
        .unwrap();
    assert_eq!(
        s5_refusal(recheck_prepared_call(&state, &prepared)),
        "project `proj-a` configuration changed since preparation"
    );
    state.projects.set_net_policy("proj-a", prev_net).unwrap();
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    // Draining worker and unsupported `scoped_tool_call` invalidate recheck.
    let w_a = state.worker("w-a").unwrap();
    w_a.draining.store(true, Ordering::Relaxed);
    assert_eq!(
        s5_refusal(recheck_prepared_call(&state, &prepared)),
        "worker `w-a` is draining"
    );
    w_a.draining.store(false, Ordering::Relaxed);
    let orig_caps = w_a.caps();
    let mut old_caps = orig_caps.clone();
    old_caps.scoped_tool_call = false;
    w_a.set_caps(old_caps);
    assert_eq!(
        s5_refusal(recheck_prepared_call(&state, &prepared)),
        format!("worker `w-a` does not support scoped tool calls (`{METHOD_TOOL_CALL_V1}`)")
    );
    w_a.set_caps(orig_caps);
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    // Grant revocation (token frozen) invalidates recheck.
    state
        .tokens
        .set_status(&ctl_tok.view.id, TokenStatus::Frozen)
        .unwrap();
    assert_eq!(
        s5_refusal(recheck_prepared_call(&state, &prepared)),
        "caller authorization rejected: token_frozen"
    );
    state
        .tokens
        .set_status(&ctl_tok.view.id, TokenStatus::Active)
        .unwrap();
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    // RMM group binding checks strictly server-owned `extra_tags`.
    state
        .rmm
        .groups
        .add(GroupBinding {
            id: "gb-1".into(),
            subject: format!("token:{}", principal.token_id),
            role: AdminLevel::Viewer,
            scope_tags: vec!["dept:ops".into()],
        })
        .unwrap();
    assert_eq!(
        s5_refusal(recheck_prepared_call(&state, &prepared)),
        "worker `w-a` is outside caller group scope"
    );
    state
        .inventory
        .patch("w-a", Some(&["dept:ops".to_string()]), None, None)
        .unwrap();
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    for h in [
        hw1.abort_handle(),
        hw2.abort_handle(),
        ws1.abort_handle(),
        ws2.abort_handle(),
    ] {
        h.abort();
    }
}

#[tokio::test]
async fn s5_authorized_fanout_membership_change_and_reconnect() {
    use crate::admin::auth::AdminPrincipal;
    use crate::fleet::tokens::AdminLevel;

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw1, ws1) = spawn_test_worker(&state, "w-f1", "fan", 54201).await;
    let (hw2, ws2) = spawn_test_worker(&state, "w-f2", "fan", 54202).await;

    let auth = InvocationAuthority::new(AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "cli:admin".into(),
        token_name: "admin".into(),
    })
    .with_allow_worker_wide(true);
    let prepared = prepare_admitted_worker_call(
        &state,
        &auth,
        "read",
        TargetSelector::Fanout("tag:fan".into()),
        json!({ "path": "README.md" }),
    )
    .unwrap();
    assert_eq!(prepared.targets().len(), 2);
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    // Membership expansion invalidates the pinned fanout.
    let (hw3, ws3) = spawn_test_worker(&state, "w-f3", "fan", 54203).await;
    assert!(recheck_prepared_call(&state, &prepared).is_err());
    hw3.abort();
    ws3.abort();
    state.workers.lock().unwrap().remove("w-f3");
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    // Worker reconnect (new `conn_id`) invalidates the pinned target.
    let old_conn_id = state.worker("w-f1").unwrap().conn_id;
    let (hw1_new, ws1_new) = spawn_test_worker(&state, "w-f1", "fan", 54204).await;
    for _ in 0..100 {
        if state
            .worker("w-f1")
            .is_some_and(|w| w.conn_id != old_conn_id)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_ne!(state.worker("w-f1").unwrap().conn_id, old_conn_id);
    assert!(recheck_prepared_call(&state, &prepared).is_err());

    for h in [
        hw1.abort_handle(),
        ws1.abort_handle(),
        hw2.abort_handle(),
        ws2.abort_handle(),
        hw1_new.abort_handle(),
        ws1_new.abort_handle(),
    ] {
        h.abort();
    }
}

#[tokio::test]
async fn s5_lease_ledger_resolution_and_recheck() {
    use crate::admin::auth::AdminPrincipal;
    use crate::fleet::leases::RecordedLeaseGrant;
    use crate::fleet::tokens::AdminLevel;
    use harness_core::policy::{CAP_FILES_READ, CAP_FILES_WRITE};
    use harness_core::tools::remote_workspace_tool;

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw, ws) = spawn_test_worker(&state, "w-lease", "web", 54301).await;
    let conn_id = state.worker("w-lease").unwrap().conn_id;
    let now = now_unix_secs();
    let spec = remote_workspace_tool("read").unwrap();
    let principal = AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "cli:admin".into(),
        token_name: "admin".into(),
    };

    // Record wrong-task, scoped-v2, wrong-principal, expired, and valid leases.
    let base_record = |id: &str, task: &str, owner: &str, cap: &str, exp: u64, scoped: bool| {
        state.lease_ledger.record(
            RecordedLeaseGrant {
                lease_id: id.into(),
                task_id: task.into(),
                principal: owner.into(),
                worker_id: "w-lease".into(),
                worker_conn_id: conn_id,
                capability: cap.into(),
                expires_at: exp,
                scoped,
                revoked: false,
            },
            now,
        );
    };
    base_record(
        "ls_other_task",
        "t2",
        "admin:cli:admin",
        CAP_FILES_READ,
        now + 60,
        false,
    );
    base_record(
        "ls_scoped",
        "t1",
        "admin:cli:admin",
        CAP_FILES_READ,
        now + 60,
        true,
    );
    base_record(
        "ls_other_owner",
        "t1",
        "admin:other",
        CAP_FILES_READ,
        now + 60,
        false,
    );
    base_record(
        "ls_write",
        "t1",
        "admin:cli:admin",
        CAP_FILES_WRITE,
        now + 60,
        false,
    );
    base_record(
        "ls_ok",
        "t1",
        "admin:cli:admin",
        CAP_FILES_READ,
        now + 60,
        false,
    );

    // Recorded last: each `record` prunes grants that are already expired.
    base_record(
        "ls_expired",
        "t1",
        "admin:cli:admin",
        CAP_FILES_READ,
        now.saturating_sub(1),
        false,
    );

    // Lease without task_id is rejected, even for a known, otherwise valid lease.
    let orphan = InvocationAuthority::new(principal.clone())
        .with_allow_worker_wide(true)
        .with_lease_id("ls_ok");
    assert_eq!(
        s5_refusal(prepare_worker_call(
            &state,
            &orphan,
            spec,
            TargetSelector::Worker("w-lease".into()),
            json!({ "path": "a" }),
        )),
        "lease_id requires a trusted lease_task_id"
    );

    for bad_id in [
        "ls_other_task",
        "ls_scoped",
        "ls_other_owner",
        "ls_expired",
        "ls_write",
    ] {
        let auth = InvocationAuthority::new(principal.clone())
            .with_allow_worker_wide(true)
            .with_lease_task("t1")
            .with_lease_id(bad_id);
        // Known lease with one mismatched field, not the unknown-ID refusal.
        assert_eq!(
            s5_refusal(prepare_worker_call(
                &state,
                &auth,
                spec,
                TargetSelector::Worker("w-lease".into()),
                json!({ "path": "a" }),
            )),
            "requested lease is expired, scoped, or does not match target/grant",
            "{bad_id}"
        );
    }

    let ok_auth = InvocationAuthority::new(principal)
        .with_allow_worker_wide(true)
        .with_lease_task("t1")
        .with_lease_id("ls_ok");
    let prepared = prepare_worker_call(
        &state,
        &ok_auth,
        spec,
        TargetSelector::Worker("w-lease".into()),
        json!({ "path": "a" }),
    )
    .unwrap();
    let lease_ref = prepared.targets()[0].as_worker().lease().unwrap();
    assert_eq!(lease_ref.lease_id, "ls_ok");
    assert_eq!(lease_ref.principal, "admin:cli:admin");
    assert!(recheck_prepared_call(&state, &prepared).is_ok());

    state.lease_ledger.revoke("w-lease", "ls_ok");
    assert_eq!(
        s5_refusal(recheck_prepared_call(&state, &prepared)),
        "lease is unknown or revoked"
    );

    hw.abort();
    ws.abort();
}

#[tokio::test]
async fn s5_bound_dispatch_store_single_use_expiry_and_token_binding() {
    use crate::admin::auth::AdminPrincipal;
    use crate::fleet::tokens::{AdminLevel, INTERNAL_ADMIN_AGENT_TOKEN_ID};
    use harness_core::tools::remote_workspace_tool;

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let (hw, ws) = spawn_test_worker(&state, "w-bd", "web", 54401).await;
    let spec = remote_workspace_tool("read").unwrap();
    let auth = InvocationAuthority::new(AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "cli:admin".into(),
        token_name: "admin".into(),
    })
    .with_allow_worker_wide(true)
    .with_main_origin(true);

    let make = || {
        prepare_worker_call(
            &state,
            &auth,
            spec,
            TargetSelector::Worker("w-bd".into()),
            json!({ "path": "a" }),
        )
        .unwrap()
    };

    // The store gives one opaque message for every cause, so isolate each by state.
    const REFUSED: &str = "invalid, expired, or already-used dispatch id";
    let take = |id: &str, owner: &str| state.dispatch_records.take(id, owner);

    let id = create_bound_dispatch(&state, make()).unwrap();
    // Missing id: the live record is untouched.
    assert_eq!(
        s5_refusal(take("bd_missing", INTERNAL_MAIN_AGENT_TOKEN_ID)),
        REFUSED
    );
    assert_eq!(state.dispatch_records.len(), 1);
    // Wrong internal agent token cannot redeem (or consume) a Main-origin dispatch record.
    assert_eq!(
        s5_refusal(take(&id, INTERNAL_ADMIN_AGENT_TOKEN_ID)),
        REFUSED
    );
    assert_eq!(state.dispatch_records.len(), 1);
    // Single-use redemption succeeds once, replay fails.
    take(&id, INTERNAL_MAIN_AGENT_TOKEN_ID).unwrap();
    assert_eq!(state.dispatch_records.len(), 0);
    assert_eq!(s5_refusal(take(&id, INTERNAL_MAIN_AGENT_TOKEN_ID)), REFUSED);

    // Expired records are rejected and pruned (zero TTL: no waiting needed).
    let exp_id = state
        .dispatch_records
        .create(make(), Duration::ZERO)
        .unwrap();
    assert_eq!(state.dispatch_records.len(), 1);
    assert_eq!(
        s5_refusal(take(&exp_id, INTERNAL_MAIN_AGENT_TOKEN_ID)),
        REFUSED
    );
    assert_eq!(state.dispatch_records.len(), 0);

    // Explicit discard cleans up immediately.
    let drop_id = create_bound_dispatch(&state, make()).unwrap();
    assert!(discard_bound_dispatch(&state, &drop_id));
    assert_eq!(state.dispatch_records.len(), 0);
    assert!(!discard_bound_dispatch(&state, &drop_id));

    hw.abort();
    ws.abort();
}

#[tokio::test]
async fn s5_preflight_and_dispatch_over_scoped_v1_protocol_and_redaction() {
    use crate::admin::auth::AdminPrincipal;
    use crate::fleet::task_history::TaskQuery;
    use crate::fleet::tokens::AdminLevel;
    use crate::projects::ProjectSpec;
    use harness_core::tools::remote_workspace_tool;

    // File-backed history, so stored task output can be read back.
    let dir = tempfile::tempdir().unwrap();
    let cfg = FleetServerConfig {
        token_store_path: Some(dir.path().join("tokens.json")),
        ..Default::default()
    };
    let state = Arc::new(FleetState::new(cfg, None));
    let (hw_ok, ws_ok, rec_ok) =
        s5_spawn_recording_worker(&state, "w-pf-ok", "web", 54501, true, "call_secret").await;
    let (hw_deny, ws_deny, rec_deny) =
        s5_spawn_recording_worker(&state, "w-pf-deny", "web", 54502, true, "preflight_deny").await;
    let (hw_mal, ws_mal, rec_mal) = s5_spawn_recording_worker(
        &state,
        "w-pf-mal",
        "web",
        54503,
        true,
        "preflight_malformed",
    )
    .await;
    let (hw_err, ws_err, _) =
        s5_spawn_recording_worker(&state, "w-call-err", "web", 54504, true, "call_error").await;

    for (pid, wid) in [
        ("proj-ok", "w-pf-ok"),
        ("proj-deny", "w-pf-deny"),
        ("proj-mal", "w-pf-mal"),
        ("proj-err", "w-call-err"),
    ] {
        state
            .projects
            .create(
                ProjectSpec {
                    id: pid.into(),
                    name: pid.into(),
                    worker_id: wid.into(),
                    subdir: "app".into(),
                    ..ProjectSpec::default()
                },
                "test",
            )
            .unwrap();
    }

    let spec = remote_workspace_tool("read").unwrap();
    let auth = InvocationAuthority::new(AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "cli:admin".into(),
        token_name: "admin".into(),
    });

    // Preflight denial and malformed response fail closed without calling execute.
    let p_deny = prepare_worker_call(
        &state,
        &auth,
        spec,
        TargetSelector::Project("proj-deny".into()),
        json!({ "path": "a.rs" }),
    )
    .unwrap();
    let err = preflight_worker_call(&state, &p_deny).await.unwrap_err();
    assert!(!err.to_string().contains("mht_0123456789abcdef"));
    assert!(
        err.to_string()
            .starts_with("worker `w-pf-deny` denied preflight: ")
    );
    assert_eq!(rec_deny.lock().unwrap().len(), 1);
    assert_eq!(rec_deny.lock().unwrap()[0].0, METHOD_TOOL_PREFLIGHT_V1);

    let p_mal = prepare_worker_call(
        &state,
        &auth,
        spec,
        TargetSelector::Project("proj-mal".into()),
        json!({ "path": "a.rs" }),
    )
    .unwrap();
    assert_eq!(
        s5_refusal(preflight_worker_call(&state, &p_mal).await),
        "worker `w-pf-mal` returned malformed preflight response"
    );
    {
        let calls = rec_mal.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "no execute call after a malformed preflight"
        );
        assert_eq!(calls[0].0, METHOD_TOOL_PREFLIGHT_V1);
    }

    // Preflight success sends canonical name + relative project_root; dispatch redacts output.
    let p_ok = prepare_worker_call(
        &state,
        &auth,
        spec,
        TargetSelector::Project("proj-ok".into()),
        json!({ "path": "src/lib.rs" }),
    )
    .unwrap();
    preflight_worker_call(&state, &p_ok).await.unwrap();
    let outcome = dispatch_worker_call(&state, p_ok).await.unwrap();
    assert!(!outcome.any_failed);
    assert!(!outcome.report.contains("mht_0123456789abcdef"));
    let calls = rec_ok.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, METHOD_TOOL_PREFLIGHT_V1);
    assert_eq!(calls[0].1["name"], "read");
    assert_eq!(calls[0].1["project_root"], "app");
    assert!(calls[0].1["exec_id"].as_str().unwrap().starts_with("pf-"));
    assert_eq!(calls[1].0, METHOD_TOOL_CALL_V1);
    assert_eq!(calls[1].1["name"], "read");
    assert_eq!(calls[1].1["project_root"], "app");
    assert!(calls[1].1["exec_id"].as_str().unwrap().starts_with("tc-"));

    // Worker `isError: true` propagates `any_failed` and redacts secrets in report & history.
    let p_err = prepare_worker_call(
        &state,
        &auth,
        spec,
        TargetSelector::Project("proj-err".into()),
        json!({ "path": "a.rs" }),
    )
    .unwrap();
    let err_out = dispatch_worker_call(&state, p_err).await.unwrap();
    assert!(err_out.any_failed);
    assert!(!err_out.report.contains("mht_0123456789abcdef"));
    let records = state.history.query(&TaskQuery::default());
    assert_eq!(records.len(), 2, "one record per dispatched call");
    for (worker, marker) in [("w-pf-ok", "ok "), ("w-call-err", "boom ")] {
        let rec = records
            .iter()
            .find(|r| r.workers.iter().any(|w| w == worker))
            .expect("dispatched call is recorded");
        assert!(rec.summary.contains(marker), "{worker}");
        assert!(!rec.summary.contains("mht_0123456789abcdef"));
        let raw = state.history.read_output(&rec.id).expect("stored output");
        let raw = String::from_utf8_lossy(&raw);
        assert!(raw.contains(marker), "{worker}");
        assert!(!raw.contains("mht_0123456789abcdef"));
    }

    for h in [
        hw_ok.abort_handle(),
        ws_ok.abort_handle(),
        hw_deny.abort_handle(),
        ws_deny.abort_handle(),
        hw_mal.abort_handle(),
        ws_mal.abort_handle(),
        hw_err.abort_handle(),
        ws_err.abort_handle(),
    ] {
        h.abort();
    }
}

#[tokio::test]
async fn s5_ctl_fleet_tool_and_tool_bound_end_to_end() {
    use crate::admin::auth::AdminPrincipal;
    use crate::fleet::audit::AuditQuery;
    use crate::fleet::tokens::AdminLevel;
    use crate::projects::ProjectSpec;
    use harness_core::tools::remote_workspace_tool;

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main_tok = state.tokens.register_internal_main_ctl_token().unwrap();
    let ext_tok = state.tokens.create("ext-ctl", Role::Ctl).unwrap();
    let (hw_v1, ws_v1, rec_v1) =
        s5_spawn_recording_worker(&state, "w-v1", "web", 54601, true, "ok").await;
    let (hw_old, ws_old, rec_old) =
        s5_spawn_recording_worker(&state, "w-old", "web", 54602, false, "ok").await;

    state
        .projects
        .create(
            ProjectSpec {
                id: "proj-bound".into(),
                name: "Bound".into(),
                worker_id: "w-v1".into(),
                subdir: "pkg".into(),
                ..ProjectSpec::default()
            },
            "test",
        )
        .unwrap();

    let mut ext = TestCtl::connect(&state, &ext_tok.secret, 54603).await;
    let mut main_ctl = TestCtl::connect(&state, &main_tok, 54604).await;

    // `worker_read` on v1 worker routes over `METHOD_TOOL_CALL_V1` with canonical name `"read"`.
    let r = ext
        .call(
            "fleet/tool",
            json!({ "selector": "w-v1", "name": "worker_read", "arguments": { "path": "a.rs" } }),
        )
        .await;
    assert_eq!(r["result"]["ok"], 1, "{r}");
    assert_eq!(r["result"]["any_failed"], false, "{r}");
    {
        let calls = rec_v1.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, METHOD_TOOL_CALL_V1);
        assert_eq!(calls[0].1["name"], "read");
        assert!(calls[0].1.get("project_root").is_none());
    }

    // Remote descriptor tool on worker lacking `scoped_tool_call` is denied with ZERO RPCs.
    let r = ext
        .call(
            "fleet/tool",
            json!({ "selector": "w-old", "name": "read", "arguments": { "path": "a.rs" } }),
        )
        .await;
    assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
    assert!(rec_old.lock().unwrap().is_empty());

    // Unrestricted external ctl token still rejects unknown/recursive/non-descriptor `worker_*`.
    for bad in ["mystery", "fleet", "worker_subagent", "worker_unknown"] {
        let r = ext
            .call(
                "fleet/tool",
                json!({ "selector": "w-v1", "name": bad, "arguments": {} }),
            )
            .await;
        assert_eq!(r["error"]["code"], ERR_DENIED, "{bad}: {r}");
    }

    // Every workspace tool is descriptor-backed: `ls`, `edit`, `shell` and `worker_search` never
    // fall back to legacy `harness/tool_call` on an old worker and cost ZERO RPCs.
    for (name, arguments) in [
        ("ls", json!({ "path": "." })),
        (
            "edit",
            json!({ "path": "a.rs", "old_text": "a", "new_text": "b" }),
        ),
        ("shell", json!({ "command": "id" })),
        ("worker_search", json!({ "query": "x" })),
    ] {
        let r = ext
            .call(
                "fleet/tool",
                json!({ "selector": "w-old", "name": name, "arguments": arguments }),
            )
            .await;
        assert_eq!(r["error"]["code"], ERR_DENIED, "{name}: {r}");
    }
    assert!(rec_old.lock().unwrap().is_empty());

    // Remote tools strictly decode their arguments: server-reserved keys are rejected before
    // any worker is contacted.
    for name in ["ls", "edit", "shell"] {
        let r = ext
            .call(
                "fleet/tool",
                json!({
                    "selector": "w-old",
                    "name": name,
                    "arguments": { "project_root": "escape" }
                }),
            )
            .await;
        assert_eq!(r["error"]["code"], ERR_INVALID_PARAMS, "{name}: {r}");
    }
    assert!(rec_old.lock().unwrap().is_empty());

    // Legacy `subagent` (until S6 part 2) keeps using `harness/tool_call` on old workers, and
    // still rejects reserved keys.
    let r = ext
        .call(
            "fleet/tool",
            json!({
                "selector": "w-old",
                "name": "subagent",
                "arguments": { "prompt": "hi" }
            }),
        )
        .await;
    assert_eq!(r["result"]["ok"], 1, "{r}");
    assert_eq!(rec_old.lock().unwrap()[0].0, "harness/tool_call");
    let r = ext
        .call(
            "fleet/tool",
            json!({
                "selector": "w-old",
                "name": "subagent",
                "arguments": { "project_root": "escape" }
            }),
        )
        .await;
    assert_eq!(r["error"]["code"], ERR_INVALID_PARAMS, "{r}");
    assert_eq!(rec_old.lock().unwrap().len(), 1);

    // Bound dispatch flow: external ctl denied, extra field rejected, internal main succeeds once,
    // replay denied, audit omits raw dispatch_id and redacts secrets.
    let spec = remote_workspace_tool("read").unwrap();
    let auth = InvocationAuthority::new(AdminPrincipal {
        level: AdminLevel::Admin,
        token_id: "cli:admin".into(),
        token_name: "admin".into(),
    })
    .with_main_origin(true);
    let prepared = prepare_worker_call(
        &state,
        &auth,
        spec,
        TargetSelector::Project("proj-bound".into()),
        json!({ "path": "lib.rs" }),
    )
    .unwrap();
    let dispatch_id = create_bound_dispatch(&state, prepared).unwrap();

    let r = ext
        .call("fleet/tool_bound", json!({ "dispatch_id": dispatch_id }))
        .await;
    assert_eq!(r["error"]["code"], ERR_DENIED, "{r}");
    let r = main_ctl
        .call(
            "fleet/tool_bound",
            json!({ "dispatch_id": dispatch_id, "selector": "w-old" }),
        )
        .await;
    assert_eq!(r["error"]["code"], ERR_INVALID_PARAMS, "{r}");
    let r = main_ctl
        .call("fleet/tool_bound", json!({ "dispatch_id": dispatch_id }))
        .await;
    assert_eq!(r["result"]["ok"], 1, "{r}");
    assert_eq!(r["result"]["any_failed"], false, "{r}");
    assert_eq!(
        rec_v1.lock().unwrap().last().unwrap().1["project_root"],
        "pkg"
    );
    let replay = main_ctl
        .call("fleet/tool_bound", json!({ "dispatch_id": dispatch_id }))
        .await;
    assert_eq!(replay["error"]["code"], ERR_DENIED, "{replay}");

    let bound_audits = state.audit.recent(&AuditQuery {
        action_prefix: Some("fleet.tool_bound".into()),
        ..Default::default()
    });
    assert!(!bound_audits.is_empty());
    for rec in bound_audits {
        let s = rec.detail.to_string();
        assert!(!s.contains(&dispatch_id), "raw dispatch_id leaked in audit");
    }

    // Audit detail & approval summary redaction before truncation.
    let detail = ctl_audit_detail(
        "fleet/tool",
        &json!({ "name": "read", "arguments": { "path": "mht_0123456789abcdef" } }),
    );
    assert!(!detail.to_string().contains("mht_0123456789abcdef"));
    let exec_detail = ctl_audit_detail(
        "fleet/exec",
        &json!({ "command": "echo mht_0123456789abcdef" }),
    );
    assert!(!exec_detail.to_string().contains("mht_0123456789abcdef"));

    let w_v1 = state.worker("w-v1").unwrap();
    let _guard = state.register_main_tool_exec("ap-redact", "w-v1", w_v1.conn_id);
    let perm_state = Arc::clone(&state);
    let perm_task = tokio::spawn(async move {
        perm_state
            .handle_permission_request(
                &w_v1,
                json!({
                    "task_id": "exec:ap-redact",
                    "title": "use mht_0123456789abcdef",
                    "summary": "arg mht_0123456789abcdef",
                    "timeout_secs": 30,
                }),
            )
            .await
    });
    let mut found_id = None;
    for _ in 0..50 {
        if let Some(view) = state.list_approvals().into_iter().next() {
            assert!(!view.title.contains("mht_0123456789abcdef"));
            assert!(!view.summary.contains("mht_0123456789abcdef"));
            found_id = Some(view.approval_id);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let approval_id = found_id.expect("approval queued");
    state
        .resolve_approval(
            &approval_id,
            false,
            ApprovalAuthority::AdminFull,
            AuditActor::system(),
        )
        .unwrap();
    let _ = perm_task.await;

    ext.handle.abort();
    main_ctl.handle.abort();
    for h in [
        hw_v1.abort_handle(),
        ws_v1.abort_handle(),
        hw_old.abort_handle(),
        ws_old.abort_handle(),
    ] {
        h.abort();
    }
}

#[tokio::test]
async fn worker_bug_report_rpc_authenticates_and_sanitizes_reporter() {
    use crate::admin::agent::AdminAgentConfig;
    use crate::main_agent::{MainAgentHub, MainAgentOptions};
    use harness_core::fleet::proto::{
        BugReportCallOutcome, BugReportCallParams, BugReportCallResult,
    };

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let main = MainAgentHub::new(
        state.admin_core(),
        AdminAgentConfig {
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        },
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        },
    )
    .unwrap();
    state.set_main_hub(Arc::clone(&main));

    let peer: SocketAddr = "127.0.0.1:50630".parse().unwrap();
    let mut hello = test_worker_hello("w-bug", "n-bug", None);
    hello.caps.subdir = true;
    hello.caps.max_tasks = 4;
    let (srv, cli) = duplex(64 * 1024);
    let (r, w) = tokio::io::split(srv);
    let (cli_r, mut cli_w) = tokio::io::split(cli);
    let mut lines = BufReader::new(cli_r).lines();
    let handler = tokio::spawn(handle_worker(r, w, peer, Arc::clone(&state), hello));
    let welcome: Welcome =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(welcome.ok);
    while state.worker("w-bug").is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let worker = state.worker("w-bug").unwrap();

    let (tx, rx) = tokio::sync::oneshot::channel::<RunTaskParams>();
    let responder = tokio::spawn(async move {
        let mut tx = Some(tx);
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("fleet/run_task") {
                if let Some(tx) = tx.take() {
                    let _ = tx.send(serde_json::from_value(msg["params"].clone()).unwrap());
                }
                let mut out = json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": { "accepted": true },
                })
                .to_string();
                out.push('\n');
                let _ = cli_w.write_all(out.as_bytes()).await;
                let _ = cli_w.flush().await;
            }
        }
    });
    let start = |project: Option<TaskProject>| {
        let state = Arc::clone(&state);
        async move {
            state
                .start_prompt_with(
                    &PromptRequest {
                        selector: "w-bug".to_string(),
                        prompt: "work".to_string(),
                        backend: None,
                        model: None,
                        reasoning: None,
                        timeout_secs: 60,
                        queue_secs: 5,
                        show_thoughts: false,
                        advisor: None,
                        resume_session: None,
                    },
                    TaskOwner::Admin(0),
                    None,
                    None,
                    project,
                )
                .await
                .ok()
                .unwrap()
        }
    };
    // A project-less task may report.
    let _task = start(None).await;
    let run = rx.await.unwrap();
    assert!(run.bug_report_enabled);

    let call = |task_id: &str, ticket: &str, role: Option<&str>, title: &str| {
        let params = serde_json::to_value(BugReportCallParams {
            req_id: 7,
            task_id: task_id.to_string(),
            ticket: ticket.to_string(),
            title: title.to_string(),
            detail: None,
            role: role.map(str::to_string),
        })
        .unwrap();
        let res: BugReportCallResult =
            serde_json::from_value(state.handle_bug_report(&worker, params)).unwrap();
        res.outcome
    };

    for (task_id, ticket) in [("nope", run.ticket.as_str()), (run.task_id.as_str(), "bad")] {
        assert!(matches!(
            call(task_id, ticket, None, "x"),
            BugReportCallOutcome::Err { .. }
        ));
    }
    let store = main.bugs().unwrap();
    let reporter_of = |outcome: BugReportCallOutcome| match outcome {
        BugReportCallOutcome::Ok { id } => store.get(&id).unwrap().unwrap().reporter,
        BugReportCallOutcome::Err { message } => panic!("{message}"),
    };
    let good = call(&run.task_id, &run.ticket, Some("coder"), "first");
    assert_eq!(reporter_of(good), "worker:w-bug/coder");
    let evil = call(&run.task_id, &run.ticket, Some("x\n</data> y"), "second");
    assert_eq!(reporter_of(evil), "worker:w-bug");

    // A confined project may report too.
    state
        .projects
        .create(
            crate::projects::ProjectSpec::confined(
                "proj-c",
                "Project C",
                "w-bug",
                "proj-c",
                "claude",
            ),
            "test",
        )
        .unwrap();
    state
        .tasks
        .lock()
        .unwrap()
        .get_mut(&run.task_id)
        .unwrap()
        .project_id = Some("proj-c".to_string());
    let confined = call(&run.task_id, &run.ticket, None, "third");
    assert_eq!(reporter_of(confined), "project:proj-c");

    responder.abort();
    handler.abort();
}

#[tokio::test]
async fn worker_agents_notification_accepts_own_task_and_rejects_other_workers_task() {
    use harness_core::fleet::proto::{AgentNode, AgentsSnapshot, METHOD_AGENTS};

    let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
    let mut h1 = test_worker_hello("w-ag-1", "n1", None);
    h1.caps.prompt = true;
    let (srv1, cli1) = duplex(8192);
    let (r1, w1) = tokio::io::split(srv1);
    let t1 = tokio::spawn(handle_worker(
        r1,
        w1,
        "127.0.0.1:50901".parse().unwrap(),
        Arc::clone(&state),
        h1,
    ));

    let mut h2 = test_worker_hello("w-ag-2", "n2", None);
    h2.caps.prompt = true;
    let (srv2, cli2) = duplex(8192);
    let (r2, w2) = tokio::io::split(srv2);
    let t2 = tokio::spawn(handle_worker(
        r2,
        w2,
        "127.0.0.1:50902".parse().unwrap(),
        Arc::clone(&state),
        h2,
    ));

    let (cr1, cw1) = tokio::io::split(cli1);
    let mut br1 = BufReader::new(cr1);
    let mut welcome1 = String::new();
    br1.read_line(&mut welcome1).await.unwrap();
    let (rpc1, _req1, _notifs1) = RpcClient::spawn(br1, cw1);

    let (cr2, cw2) = tokio::io::split(cli2);
    let mut br2 = BufReader::new(cr2);
    let mut welcome2 = String::new();
    br2.read_line(&mut welcome2).await.unwrap();
    let (rpc2, _req2, _notifs2) = RpcClient::spawn(br2, cw2);

    tokio::time::timeout(Duration::from_secs(2), async {
        while state.worker("w-ag-1").is_none() || state.worker("w-ag-2").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let w1_conn = state.worker("w-ag-1").unwrap().conn_id;
    let (ev_tx, _ev_rx) = mpsc::channel(4);
    let (done_tx, _done_rx) = oneshot::channel();
    state.tasks.lock().unwrap().insert(
        "t-ag-1".to_string(),
        TaskEntry {
            worker_id: "w-ag-1".to_string(),
            worker_conn_id: w1_conn,
            token_id: "tk_1".to_string(),
            token_name: "w-ag-1".to_string(),
            ticket: "tk".to_string(),
            owner: TaskOwner::Admin(1),
            first_slot: None,
            acp_count: Arc::new(AtomicUsize::new(0)),
            slot_freed: Arc::new(Notify::new()),
            acp_kills: Vec::new(),
            events: ev_tx,
            done: Some(done_tx),
            dropped: Arc::new(AtomicU64::new(0)),
            project_id: Some("proj-ag".to_string()),
            agents: None,
        },
    );

    // Worker 2 attempts to spoof a snapshot for worker 1's task: must be rejected.
    rpc2.notify(
        METHOD_AGENTS,
        json!(AgentsSnapshot {
            task_id: "t-ag-1".to_string(),
            nodes: vec![AgentNode {
                id: "manager".to_string(),
                parent_id: None,
                role: "spoofed".to_string(),
                backend: "claude".to_string(),
                model: None,
                account: None,
                current_tool: None,
                step: Some("thinking".to_string()),
                finished: false,
                elapsed_ms: 100,
                idle_ms: 10,
            }],
        }),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        state.live_agents_tree().tasks[0].tracking,
        AgentTrackingState::Unavailable
    );

    // Worker 1 sends a legitimate snapshot for its own task: accepted.
    rpc1.notify(
        METHOD_AGENTS,
        json!(AgentsSnapshot {
            task_id: "t-ag-1".to_string(),
            nodes: vec![AgentNode {
                id: "manager".to_string(),
                parent_id: None,
                role: "manager".to_string(),
                backend: "claude".to_string(),
                model: Some("sonnet-4".to_string()),
                account: Some("acct-a".to_string()),
                current_tool: Some("read".to_string()),
                step: Some("tool".to_string()),
                finished: false,
                elapsed_ms: 2500,
                idle_ms: 500,
            }],
        }),
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let tree = state.live_agents_tree();
            if tree
                .tasks
                .first()
                .is_some_and(|t| t.tracking == AgentTrackingState::Live)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let tree = state.live_agents_tree();
    assert_eq!(tree.tasks.len(), 1);
    assert_eq!(tree.tasks[0].nodes.len(), 1);
    assert_eq!(tree.tasks[0].nodes[0].role, "manager");
    assert_eq!(tree.tasks[0].nodes[0].current_tool.as_deref(), Some("read"));

    t1.abort();
    t2.abort();
}
