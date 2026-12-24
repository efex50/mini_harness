use super::*;

#[test]
fn worker_turns_are_counted_per_session_and_reported() {
    let sid = "turn-count-test-session";
    assert_eq!(worker_turns(sid), 0);
    record_subagent_turn(sid, None, "one", "a");
    let (_, prior) = lookup_subagent_session(sid);
    record_subagent_turn(sid, prior, "two", "b");
    assert_eq!(worker_turns(sid), 2);

    let usage = crate::acp::TokenUsage {
        input: 25,
        cached_read: 75,
        ..Default::default()
    };
    let out = add_worker_stats("[subagent x]\n\nbody", 2, &usage);
    assert!(out.starts_with("[subagent x]\nworker_turns: 2\nusage: in 25"));
    assert!(out.contains("cache hit 75%"));
    assert!(out.ends_with("\n\nbody"));
}

/// Real root broker and runner; the "agent" is a shell script speaking minimal ACP.
#[cfg(unix)]
#[tokio::test]
async fn forwarded_runs_execute_on_the_root_and_fall_back_when_it_is_gone() {
    use crate::tools::subagent_broker::{BrokerServer, Runner, broker};

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("agent.sh");
    std::fs::write(
            &script,
            r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) r='{"protocolVersion":1}' ;;
    *'"session/new"'*) r='{"sessionId":"broker-e2e"}' ;;
    *'"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"broker-e2e","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"streamed-reply"}}}}\n'
      r='{"stopReason":"end_turn"}'
      ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
"#,
        )
        .unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    // A private socket: the process-wide one dies with whichever test runtime bound it.
    let runner: Runner = Arc::new(|run| Box::pin(run_forwarded(run)));
    let server = BrokerServer::start(broker(), runner, &dir.path().join("b")).unwrap();
    server.allow_root(guard.root(), false);
    let args = SubagentArgs {
        cmd: Some(format!("sh {}", script.display())),
        prompt: "hi".to_string(),
        ..Default::default()
    };
    let client = BrokerClient {
        sock: server.path().to_path_buf(),
        token: server.token().to_string(),
        parent_task: None,
        depth: 0,
    };
    let (prog_tx, mut prog_rx) = mpsc::unbounded_channel();
    let (out, _) = client
        .run_with_allowed_and_progress(&args, guard.root(), false, 0, None, Some(prog_tx))
        .await
        .unwrap();
    assert!(out.contains("session=broker-e2e"), "{out}");
    assert!(out.contains("streamed-reply"), "{out}");
    let mut deltas = Vec::new();
    while let Ok(ev) = prog_rx.try_recv() {
        if ev.kind == "text_delta" {
            deltas.push(ev.text.unwrap_or_default());
        }
    }
    assert!(
        deltas.concat().contains("streamed-reply"),
        "expected broker/progress text_delta, got {deltas:?}"
    );

    let mut prepared = prepare_run(&guard, &args, 0, None).unwrap();
    prepared.forward = Some(Forward {
        client: BrokerClient {
            sock: dir.path().join("gone.sock"),
            ..client
        },
        spec: args.clone(),
        workspace_root: guard.root().to_path_buf(),
        allow_outside: false,
        allowed_tools: prepared.config.allowed_tools.clone(),
    });
    let local = execute_prepared_run(prepared, None).await.unwrap();
    assert!(local.contains("session=broker-e2e"), "{local}");
}

#[tokio::test]
async fn rejects_empty_prompt_and_bad_permission() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

    let err = run_subagent(
        &guard,
        SubagentArgs {
            prompt: "   ".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("empty"));

    let err = run_subagent(
        &guard,
        SubagentArgs {
            backend: Some("gemini".to_string()),
            prompt: "hello".to_string(),
            permission: Some("invalid-mode".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("unknown permission mode"));
}

#[test]
fn format_output_includes_header_and_tool_summaries() {
    let collected = CollectedSubagentEvents {
        agent_output: "Done analyzing.".to_string(),
        blocked_tools: vec!["Bash".to_string()],
        executed_tools: vec!["read[ok]: src/lib.rs".to_string()],
        errors: Vec::new(),
    };
    let meta = RunMeta {
        role: "coder".to_string(),
        reasoning: Some("high".to_string()),
        note: Some("backend `agy` is not installed; fell back to `claude`".to_string()),
        account: None,
    };
    let text = format_subagent_output(
        "claude",
        "claude-code",
        "sonnet",
        "sess-123",
        "end_turn",
        420,
        &meta,
        &collected,
    );
    assert!(text.starts_with(
            "[subagent backend=claude role=coder agent=\"claude-code\" model=sonnet reasoning=high stop=end_turn elapsed=420ms session=sess-123]\nnote: backend `agy` is not installed"
        ));
    assert!(text.contains("tools: read[ok]: src/lib.rs"));
    assert!(text.contains("blocked_builtins: Bash"));
    assert!(text.ends_with("\n\nDone analyzing."));

    let meta_with_account = RunMeta {
        role: "fast".to_string(),
        reasoning: None,
        note: None,
        account: Some("mustafa-gemini".to_string()),
    };
    let with_acc = format_subagent_output(
        "agy",
        "agy-agent",
        "gemini-4-flash",
        "sess-456",
        "end_turn",
        100,
        &meta_with_account,
        &collected,
    );
    assert!(with_acc.starts_with(
        "[subagent backend=agy role=fast agent=\"agy-agent\" model=gemini-4-flash reasoning=default account=mustafa-gemini stop=end_turn elapsed=100ms session=sess-456]"
    ));
}

#[tokio::test]
async fn list_backends_and_dry_run_work_without_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

    let listed = run_subagent(
        &guard,
        SubagentArgs {
            action: Some("list_backends".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(listed.contains("[subagent backends]"));
    assert!(listed.contains("- agy ("));
    assert!(listed.contains("- claude ("));
    assert!(!listed.contains("- gemini ("));
    assert!(!listed.contains("- claude-adapter ("));
    assert!(listed.contains("aliases:"));
    assert!(listed.contains("gemini -> alias of agy"));
    assert!(listed.contains("claude-adapter -> alias of claude"));
    assert!(listed.contains("installed: "));
    assert!(listed.contains(" — "));

    let dry = run_subagent(
        &guard,
        SubagentArgs {
            backend: Some("claude".to_string()),
            model: Some("sonnet".to_string()),
            permission: Some("auto-read".to_string()),
            dry_run: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(dry.contains("[subagent backends]"));
    assert!(dry.contains("[subagent dry_run]"));
    assert!(dry.contains("backend=claude"));
    assert!(dry.contains("permission=auto-read"));
    assert!(dry.contains("model=sonnet"));
}

#[tokio::test]
async fn background_status_and_validation_work() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

    let listed = run_subagent(
        &guard,
        SubagentArgs {
            action: Some("status".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(listed.contains("[subagent jobs]"));

    let err = run_subagent(
        &guard,
        SubagentArgs {
            action: Some("status".to_string()),
            job_id: Some("sub_nonexistent_99999".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("unknown background subagent job_id")
    );

    let wait_err = run_subagent(
        &guard,
        SubagentArgs {
            action: Some("wait".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(wait_err.to_string().contains("requires job_id"));
}

#[test]
fn subagent_action_schema_matches_dispatcher_inventory() {
    use crate::tools::{SubagentAction, tool_schemas};

    let expected = [
        ("advise", SubagentAction::Advise),
        ("cancel", SubagentAction::Cancel),
        ("deny", SubagentAction::Deny),
        ("grant", SubagentAction::Grant),
        ("list", SubagentAction::List),
        ("list_backends", SubagentAction::ListBackends),
        ("message", SubagentAction::Message),
        ("primer", SubagentAction::Primer),
        ("run", SubagentAction::Run),
        ("status", SubagentAction::Status),
        ("wait", SubagentAction::Wait),
    ];
    let schemas = tool_schemas();
    let schema = schemas
        .iter()
        .find(|schema| schema["name"] == "subagent")
        .unwrap();
    let mut actions: Vec<_> = schema["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    actions.sort_unstable();

    let expected_names = expected.map(|(name, _)| name);
    assert_eq!(actions.as_slice(), expected_names.as_slice());
    for (name, action) in expected {
        assert_eq!(SubagentAction::parse(name).unwrap(), action);
    }
    assert_eq!(SubagentAction::parse(" \t").unwrap(), SubagentAction::Run);
    assert!(SubagentAction::parse("spawn").is_err());
}

#[tokio::test]
async fn background_list_and_unknown_action_work() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

    let listed = run_subagent(
        &guard,
        SubagentArgs {
            action: Some(" LiSt ".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(listed.contains("[subagent jobs]"));
    assert!(listed.contains("No background subagent jobs."));

    let err = run_subagent(
        &guard,
        SubagentArgs {
            action: Some("bogus".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("'list'"));
    assert!(msg.contains("'list_backends'"));
    assert!(msg.contains("'status'"));
    assert!(msg.contains("'wait'"));
    assert!(msg.contains("'cancel'"));
}

#[test]
fn subagent_session_cache_and_replay_work() {
    let sid = "subagent-unit-test-sess-42";
    record_subagent_turn(sid, None, "check Cargo.toml", "It is mini_harness.");
    let (resolved, turns) = lookup_subagent_session("subagent-unit-test-sess-");
    assert_eq!(resolved, sid);
    let turns = turns.expect("cached turns");
    assert_eq!(turns.len(), 1);

    let replay = format_subagent_replay(&turns, 4096);
    assert!(replay.contains("User: check Cargo.toml"));
    assert!(replay.contains("Assistant: It is mini_harness."));
}

#[test]
fn background_job_elapsed_freezes_when_finished() {
    let job = BackgroundSubagentJob {
        id: "sub_test_freeze".to_string(),
        backend: "agy".to_string(),
        role: "custom".to_string(),
        reasoning: None,
        model: std::sync::Mutex::new("default".to_string()),
        session_id: std::sync::Mutex::new(None),
        account: std::sync::Mutex::new(None),
        started: Instant::now() - Duration::from_millis(50),
        finished: std::sync::Mutex::new(None),
        status: RwLock::new(JobStatus::Running),
        notify: Arc::new(Notify::new()),
        abort_handle: std::sync::Mutex::new(None),
        live_tools: Mutex::new(Vec::new()),
        live_output: Mutex::new(String::new()),
        turns: AtomicUsize::new(0),
        task_id: AtomicU64::new(0),
        inbox: std::sync::Mutex::new(Arc::new(harness_core::inbox::AgentInbox::with_defaults())),
        forwarded_broker: std::sync::Mutex::new(None),
    };

    assert!(job.elapsed_ms() >= 50);
    *job.finished.lock().unwrap() = Some(Instant::now());
    let frozen_first = job.elapsed_ms();
    std::thread::sleep(Duration::from_millis(20));
    let frozen_second = job.elapsed_ms();
    assert_eq!(frozen_first, frozen_second);
}

#[tokio::test]
async fn subagent_message_enqueues_and_steers_and_shows_in_status() {
    let id = "sub_test_msg_queue_99901".to_string();
    let job = Arc::new(BackgroundSubagentJob {
        id: id.clone(),
        backend: "agy".to_string(),
        role: "coder".to_string(),
        reasoning: None,
        model: std::sync::Mutex::new("default".to_string()),
        session_id: std::sync::Mutex::new(None),
        account: std::sync::Mutex::new(None),
        started: Instant::now(),
        finished: std::sync::Mutex::new(None),
        status: RwLock::new(JobStatus::Running),
        notify: Arc::new(Notify::new()),
        abort_handle: std::sync::Mutex::new(None),
        live_tools: Mutex::new(Vec::new()),
        live_output: Mutex::new(String::new()),
        turns: AtomicUsize::new(0),
        task_id: AtomicU64::new(0),
        inbox: std::sync::Mutex::new(Arc::new(harness_core::inbox::AgentInbox::with_defaults())),
        forwarded_broker: std::sync::Mutex::new(None),
    });
    subagent_jobs()
        .lock()
        .await
        .insert(id.clone(), Arc::clone(&job));

    let q_res = subagent_message(Some(&id), "check edge cases", None)
        .await
        .unwrap();
    assert!(q_res.contains("mode=queued"));
    assert!(q_res.contains("queued=1"));

    let s_res = subagent_message(Some(&id), "switch to unit test first", Some("steer"))
        .await
        .unwrap();
    assert!(s_res.contains("mode=steer"));
    assert!(s_res.contains("queued=2"));

    let idle_res = subagent_message(Some(&id), "idle follow-up", Some("interrupt"))
        .await
        .unwrap();
    assert!(idle_res.contains("mode=queued"));

    let status = subagent_status(Some(&id)).await.unwrap();
    assert!(status.contains("queued=3"), "{status}");

    // Steers drain independently of queued messages.
    let steers = job.inbox().drain_steers();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0].text, "switch to unit test first");
    let queued = job.inbox().read_all();
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[1].kind, harness_core::inbox::InboxKind::Queued);
    assert_eq!(queued[1].text, "idle follow-up");

    // Non-running job rejects new messages.
    *job.status.write().await = JobStatus::Completed("done".into());
    let err = subagent_message(Some(&id), "too late", Some("queue"))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("not running"));

    subagent_jobs().lock().await.remove(&id);
}

#[tokio::test]
async fn remote_backend_catalog_displays_remote_mode() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let remote = Some(RemoteSubagentTarget {
        server_addr: "127.0.0.1:9443".to_string(),
        token: Some("tok".to_string()),
        fleet: None,
        tls: None,
        advisor: None,
        ..Default::default()
    });

    let listed = run_subagent_with_context(
        &guard,
        SubagentArgs {
            action: Some("list_backends".to_string()),
            ..Default::default()
        },
        0,
        remote.clone(),
    )
    .await
    .unwrap();
    assert!(listed.contains("[subagent backends (remote: 127.0.0.1:9443)]"));
    assert!(listed.contains("mode: remote server (127.0.0.1:9443)"));
    assert!(!listed.contains("installed: no"));

    let dry = run_subagent_with_context(
        &guard,
        SubagentArgs {
            backend: Some("claude".to_string()),
            model: Some("sonnet".to_string()),
            dry_run: Some(true),
            ..Default::default()
        },
        0,
        remote,
    )
    .await
    .unwrap();
    assert!(dry.contains("[subagent backends (remote: 127.0.0.1:9443)]"));
    assert!(dry.contains("[subagent dry_run]"));
    assert!(dry.contains("backend=claude mode: remote server (127.0.0.1:9443)"));
}

#[tokio::test]
async fn advise_fails_when_disabled_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

    let err = run_subagent_with_full_context(
        &guard,
        SubagentArgs {
            action: Some("advise".to_string()),
            prompt: "I am stuck on a borrow checker error".to_string(),
            ..Default::default()
        },
        0,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("disabled"));

    let disabled_rt = Arc::new(AdvisorRuntime::new(crate::fleet::proto::AdvisorPolicy {
        enabled: false,
        backend: Some("claude".to_string()),
        model: Some("opus".to_string()),
        reasoning: None,
        max_calls: 3,
    }));
    let err = run_subagent_with_full_context(
        &guard,
        SubagentArgs {
            action: Some("advise".to_string()),
            prompt: "still stuck".to_string(),
            ..Default::default()
        },
        0,
        None,
        Some(disabled_rt),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("disabled"));
}

#[tokio::test]
async fn advise_fails_when_budget_exhausted() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

    let rt = Arc::new(AdvisorRuntime {
        policy: crate::fleet::proto::AdvisorPolicy {
            enabled: true,
            backend: Some("claude".to_string()),
            model: Some("opus".to_string()),
            reasoning: None,
            max_calls: 2,
        },
        used_calls: AtomicUsize::new(2),
        session: Mutex::new(None),
    });

    let err = run_subagent_with_full_context(
        &guard,
        SubagentArgs {
            action: Some("advise".to_string()),
            prompt: "need one more call".to_string(),
            ..Default::default()
        },
        0,
        None,
        Some(rt),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("budget exhausted (2/2)"));
}

#[test]
fn build_advisor_policy_defaults_and_clamping() {
    assert!(build_advisor_policy(&SubagentArgs::default(), BackendPreset::Claude).is_none());
    assert!(
        build_advisor_policy(
            &SubagentArgs {
                advisor: Some(false),
                ..Default::default()
            },
            BackendPreset::Agy,
        )
        .is_none()
    );

    let policy_default = build_advisor_policy(
        &SubagentArgs {
            advisor: Some(true),
            ..Default::default()
        },
        BackendPreset::Claude,
    )
    .expect("enabled policy");
    assert!(policy_default.enabled);
    assert_eq!(policy_default.max_calls, 3);
    assert!(policy_default.backend.is_some());
    assert!(policy_default.model.is_some());

    let policy_low = build_advisor_policy(
        &SubagentArgs {
            advisor: Some(true),
            advisor_backend: Some("agy".to_string()),
            advisor_max_calls: Some(0),
            ..Default::default()
        },
        BackendPreset::Claude,
    )
    .expect("clamped low");
    assert_eq!(policy_low.max_calls, 1);
    assert_eq!(policy_low.backend.as_deref(), Some("agy"));

    let policy_high = build_advisor_policy(
        &SubagentArgs {
            advisor: Some(true),
            advisor_backend: Some("claude".to_string()),
            advisor_model: Some("opus".to_string()),
            advisor_max_calls: Some(99),
            ..Default::default()
        },
        BackendPreset::Agy,
    )
    .expect("clamped high");
    assert_eq!(policy_high.max_calls, 5);
    assert_eq!(policy_high.backend.as_deref(), Some("claude"));
    assert_eq!(policy_high.model.as_deref(), Some("opus"));

    assert_eq!(
        default_advisor_model_for(Some("claude")).as_deref(),
        Some("opus")
    );
    assert_eq!(
        default_advisor_model_for(Some("agy")).as_deref(),
        Some("gemini-4-neon")
    );
}

#[test]
fn timeout_resolution_defaults_and_caps() {
    let max = 3_600_000;
    assert_eq!(resolve_timeout(None, false, max), Some(120_000));
    assert_eq!(
        resolve_timeout(None, true, max),
        None,
        "background: unbounded"
    );
    assert_eq!(
        resolve_timeout(Some(0), false, max),
        None,
        "timeout_ms=0 disables timeout even in foreground"
    );
    assert_eq!(
        resolve_timeout(Some(0), true, max),
        None,
        "timeout_ms=0 disables timeout in background"
    );
    assert_eq!(resolve_timeout(Some(10), false, max), Some(1_000));
    assert_eq!(resolve_timeout(Some(1_800_000), true, max), Some(1_800_000));
    assert_eq!(resolve_timeout(Some(9_999_999), false, max), Some(max));
    assert_eq!(
        resolve_timeout(Some(9_999_999), false, 0),
        Some(9_999_999),
        "max_ms=0 disables upper bound"
    );
    assert_eq!(resolve_timeout(None, false, 0), Some(120_000));
    assert_eq!(resolve_timeout(None, false, 60_000), Some(60_000));
}

#[test]
fn max_timeout_env_overrides_settings_default() {
    // Single test touching this env var.
    unsafe { std::env::set_var(MAX_TIMEOUT_ENV, "7200000") };
    assert_eq!(effective_max_timeout_ms(), 7_200_000);
    unsafe { std::env::set_var(MAX_TIMEOUT_ENV, "0") };
    assert_eq!(effective_max_timeout_ms(), 0);
    unsafe { std::env::set_var(MAX_TIMEOUT_ENV, "garbage") };
    assert!(effective_max_timeout_ms() >= MIN_TIMEOUT_MS);
    unsafe { std::env::remove_var(MAX_TIMEOUT_ENV) };
}

#[test]
fn advisor_prompt_prefix_is_constant_and_dynamic_parts_trail() {
    let a = SubagentArgs {
        advisor: Some(true),
        advisor_max_calls: Some(2),
        advisor_backend: Some("claude".into()),
        advisor_model: Some("opus".into()),
        prompt: "task A".into(),
        ..Default::default()
    };
    let b = SubagentArgs {
        advisor_max_calls: Some(5),
        advisor_backend: Some("agy".into()),
        advisor_model: Some("gemini-4-neon".into()),
        prompt: "task B".into(),
        ..a.clone()
    };
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let pa = prepare_run(&guard, &a, 0, None).unwrap().prompt;
    let pb = prepare_run(&guard, &b, 0, None).unwrap().prompt;
    assert!(pa.starts_with(ADVISOR_PROMPT_PREFIX));
    assert!(pb.starts_with(ADVISOR_PROMPT_PREFIX));
    assert!(!ADVISOR_PROMPT_PREFIX.contains('{'));
    assert!(pa.ends_with("up to 2 advise call(s); advisor: claude/opus."));
    assert!(pb.ends_with("up to 5 advise call(s); advisor: agy/gemini-4-neon."));
}

#[test]
fn research_role_is_read_only_without_builtin_tools() {
    use harness_core::net_policy::NetPolicy;

    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    guard.scope().set_net_policy(NetPolicy::Ask);
    let args = SubagentArgs {
        role: Some("research/claude".into()),
        prompt: "find it".into(),
        allow_agent_tools: Some(true),
        ..Default::default()
    };
    let p = prepare_run(&guard, &args, 0, None).unwrap();
    assert_eq!(p.selection.role, "research");
    assert_eq!(
        p.config.allowed_tools,
        Some(vec!["ls".into(), "read".into(), "search".into()])
    );
    assert!(!p.config.allow_agent_tools);
    assert!(p.prompt.starts_with(roles::RESEARCH_DIRECTIVE));

    let remote = prepare_run(&guard, &args, 0, Some(RemoteSubagentTarget::default())).unwrap();
    assert_eq!(remote.config.allowed_tools, p.config.allowed_tools);
    assert!(!remote.config.allow_agent_tools);
}

#[tokio::test]
async fn research_role_fast_fails_when_net_policy_is_off() {
    use harness_core::net_policy::NetPolicy;

    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    assert_eq!(guard.scope().net_policy(), NetPolicy::Off);

    let args = SubagentArgs {
        role: Some("research/claude".into()),
        prompt: "look up rust 1.85 release notes".into(),
        ..Default::default()
    };

    let err = prepare_run(&guard, &args, 0, None).err().unwrap();
    let msg = err.to_string();
    assert!(
        msg.contains("research subagent requires network policy ask or on (currently off)"),
        "unexpected error: {msg}"
    );
    assert!(msg.contains("--net ask|on"), "unexpected error: {msg}");
    assert!(msg.contains("/net ask|on"), "unexpected error: {msg}");
    assert!(
        msg.contains("/projects net <id> ask|on"),
        "unexpected error: {msg}"
    );

    let async_err = run_subagent(&guard, args.clone()).await.unwrap_err();
    assert!(
        async_err
            .to_string()
            .contains("research subagent requires network policy ask or on (currently off)"),
        "unexpected async error: {async_err}"
    );

    guard.scope().set_net_policy(NetPolicy::Ask);
    assert!(prepare_run(&guard, &args, 0, None).is_ok());

    guard.scope().set_net_policy(NetPolicy::On);
    assert!(prepare_run(&guard, &args, 0, None).is_ok());
}

#[test]
fn prepare_run_resolves_roles_and_reports_selection() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let p = prepare_run(
        &guard,
        &SubagentArgs {
            role: Some("designer/claude".into()),
            prompt: "x".into(),
            reasoning: Some("max".into()),
            ..Default::default()
        },
        0,
        // remote -> availability assumed, deterministic regardless of PATH
        Some(RemoteSubagentTarget::default()),
    )
    .unwrap();
    assert_eq!(p.selection.role, "designer");
    // Remote targets forward the raw role: the server resolves the model, not local settings.
    assert_eq!(p.config.model.as_deref(), None);
    assert_eq!(
        p.config.reasoning.as_deref(),
        Some("max"),
        "explicit override"
    );
    assert_eq!(p.backend_label, "claude");

    let err = prepare_run(
        &guard,
        &SubagentArgs {
            role: Some("wizard".into()),
            prompt: "x".into(),
            ..Default::default()
        },
        0,
        None,
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("unknown subagent role"));

    // legacy call: custom
    let p = prepare_run(
        &guard,
        &SubagentArgs {
            backend: Some("claude".into()),
            model: Some("haiku".into()),
            prompt: "x".into(),
            ..Default::default()
        },
        0,
        None,
    )
    .unwrap();
    assert_eq!(p.selection.role, "custom");
    assert_eq!(p.config.model.as_deref(), Some("haiku"));
    assert_eq!(p.config.reasoning, None);
    // background without explicit timeout is unbounded; foreground is 120 s
    assert_eq!(p.timeout_ms, Some(120_000));
    let p = prepare_run(
        &guard,
        &SubagentArgs {
            backend: Some("claude".into()),
            prompt: "x".into(),
            background: Some(true),
            ..Default::default()
        },
        0,
        None,
    )
    .unwrap();
    assert_eq!(p.timeout_ms, None);
}

#[tokio::test]
async fn dry_run_shows_role_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let out = run_subagent_with_context(
        &guard,
        SubagentArgs {
            role: Some("fast/claude".into()),
            dry_run: Some(true),
            ..Default::default()
        },
        0,
        Some(RemoteSubagentTarget::default()),
    )
    .await
    .unwrap();
    assert!(
        out.contains("role=fast resolved: fast/claude:haiku-medium"),
        "{out}"
    );
}

#[tokio::test]
async fn advisor_slot_opens_once_and_is_reused() {
    let opens = Arc::new(AtomicUsize::new(0));
    let mut slot: Option<usize> = None;
    for _ in 0..3 {
        let o = Arc::clone(&opens);
        let v = ensure_slot(&mut slot, || async move {
            Ok(o.fetch_add(1, Ordering::SeqCst) + 100)
        })
        .await
        .unwrap();
        assert_eq!(*v, 100);
    }
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    // a failed open leaves the slot empty so the next call retries
    let mut empty: Option<usize> = None;
    let err = ensure_slot(&mut empty, || async { Err(anyhow::anyhow!("boom")) }).await;
    assert!(err.is_err());
    assert!(empty.is_none());
}

#[tokio::test]
async fn advisor_runtime_shutdown_without_session_is_noop() {
    let rt = AdvisorRuntime::new(crate::fleet::proto::AdvisorPolicy {
        enabled: true,
        backend: None,
        model: None,
        reasoning: None,
        max_calls: 3,
    });
    rt.shutdown().await;
}

#[test]
fn prepare_run_with_allowed_defaults_to_cli_and_never_escalates() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let args = SubagentArgs {
        backend: Some("claude".into()),
        prompt: "hi".into(),
        ..Default::default()
    };

    let default_run = prepare_run_with_allowed(&guard, &args, 0, None, None).unwrap();
    assert_eq!(
        default_run.config.allowed_tools,
        Some(crate::tools::Toolset::Cli.harness_tools())
    );

    let interactive_parent = crate::tools::Toolset::Interactive.harness_tools();
    let from_interactive =
        prepare_run_with_allowed(&guard, &args, 0, None, Some(interactive_parent)).unwrap();
    assert_eq!(
        from_interactive.config.allowed_tools,
        Some(crate::tools::Toolset::Cli.harness_tools()),
        "subagent should not inherit fleet by default"
    );

    let ro_parent = vec!["read".to_string(), "ls".to_string()];
    let from_ro = prepare_run_with_allowed(&guard, &args, 0, None, Some(ro_parent)).unwrap();
    assert_eq!(
        from_ro.config.allowed_tools,
        Some(vec!["ls".to_string(), "read".to_string()])
    );
}

#[test]
fn child_guards_are_attenuated_and_spawn_grants_cannot_widen() {
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    for dir in ["parent/child", "parent/sibling", "shared", "secret"] {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    let guard = WorkspaceGuard::new(base.join("parent"), false).unwrap();
    let grant = ScopeGrantSpec {
        grant_id: "g".into(),
        path: base.join("shared").to_string_lossy().into_owned(),
        access: ScopeAccess::Read,
        origin: GrantOrigin::Human,
        task_id: "t".into(),
        ttl_secs: 60,
        max_uses: None,
    };
    guard
        .scope()
        .insert(grant.to_grant(Instant::now()).unwrap())
        .unwrap();

    let args = |cwd: &str, grants: serde_json::Value| -> SubagentArgs {
        serde_json::from_value(serde_json::json!({
            "prompt": "p", "cwd": cwd, "scope_grants": grants
        }))
        .unwrap()
    };
    let ok = prepare_run(
        &guard,
        &args(
            "child",
            serde_json::json!([{ "path": "../parent/sibling", "access": "write" }]),
        ),
        0,
        None,
    )
    .unwrap();
    // The child inherits the parent's grants, not its root.
    assert!(
        ok.sub_guard
            .can_delegate(&base.join("shared"), ScopeAccess::Read)
    );
    assert!(
        !ok.sub_guard
            .can_delegate(&base.join("shared"), ScopeAccess::Write)
    );
    assert!(
        !ok.sub_guard
            .can_delegate(&base.join("parent/sibling"), ScopeAccess::Read)
    );
    assert_eq!(ok.scope_grants.len(), 1);
    assert_eq!(ok.scope_grants[0].origin, GrantOrigin::Parent);

    for (path, access) in [("../secret", "read"), ("../shared", "write")] {
        let err = prepare_run(
            &guard,
            &args(
                "child",
                serde_json::json!([{ "path": path, "access": access }]),
            ),
            0,
            None,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("cannot delegate"), "{err}");
    }
    let shared = base.join("shared").to_string_lossy().into_owned();
    let err = prepare_run(&guard, &args(&shared, serde_json::json!([])), 0, None)
        .err()
        .unwrap();
    assert!(err.to_string().contains("only readable"), "{err}");
}

#[tokio::test]
async fn progress_emitter_coalesces_clamps_utf8_and_drops_when_full() {
    // UTF-8 safe byte clamping
    let utf8 = format!("a{}", "🦀".repeat(200));
    let clamped = clamp_utf8_bytes(&utf8, PROGRESS_MAX_TEXT_BYTES);
    assert!(clamped.len() <= PROGRESS_MAX_TEXT_BYTES);
    assert_eq!(clamped.len(), 509);
    assert!(clamped.starts_with("a🦀"));

    // Coalescing by byte threshold (>= 256 bytes), flushing before tool events, and error/status
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (prog_tx, mut prog_rx) = mpsc::channel(16);
    let collected = Arc::new(Mutex::new(CollectedSubagentEvents::default()));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let emitter = ProgressEmitter::new(prog_tx, 7, 2);
    let task = tokio::spawn(collect_events(
        ev_rx,
        Arc::clone(&collected),
        None,
        None,
        Some(emitter),
        Approvals::new(EscalationBinding::top_level(
            WorkspaceGuard::new(std::env::temp_dir(), false).unwrap(),
            None,
        )),
        stop_rx,
    ));

    // Two small chunks under 256 bytes coalesced, flushed by ToolCall
    ev_tx.send(HarnessEvent::AgentChunk("hel".into())).unwrap();
    ev_tx.send(HarnessEvent::AgentChunk("lo".into())).unwrap();
    ev_tx
        .send(HarnessEvent::ToolCall {
            id: "1".into(),
            title: "read".into(),
            status: "running".into(),
        })
        .unwrap();
    ev_tx
        .send(HarnessEvent::HarnessToolExecuted {
            name: "read".into(),
            summary: "x".repeat(700),
            is_error: false,
        })
        .unwrap();
    // Large chunk >= 256 bytes flushes immediately and clamps to 512 bytes
    ev_tx
        .send(HarnessEvent::AgentChunk("z".repeat(600)))
        .unwrap();
    ev_tx.send(HarnessEvent::Status("working".into())).unwrap();
    ev_tx.send(HarnessEvent::Error("boom".into())).unwrap();
    // Trailing small chunk flushed on stop
    ev_tx.send(HarnessEvent::AgentChunk("tail".into())).unwrap();
    drop(ev_tx);

    let _ = finish_collector(stop_tx, task).await;
    let mut events = Vec::new();
    while let Ok(p) = prog_rx.try_recv() {
        events.push(p);
    }
    assert_eq!(events.len(), 7, "got {events:?}");
    assert_eq!(events[0].kind, "text_delta");
    assert_eq!(events[0].text.as_deref(), Some("hello"));
    assert_eq!((events[0].task_id, events[0].depth), (7, 2));
    assert_eq!(events[1].kind, "tool_start");
    assert_eq!(events[1].tool.as_deref(), Some("read"));
    assert_eq!(events[2].kind, "tool_end");
    assert_eq!(
        events[2].summary.as_deref().map(str::len),
        Some(PROGRESS_MAX_TEXT_BYTES)
    );
    assert_eq!(events[3].kind, "text_delta");
    assert_eq!(
        events[3].text.as_deref().map(str::len),
        Some(PROGRESS_MAX_TEXT_BYTES)
    );
    assert_eq!(events[4].kind, "status");
    assert_eq!(events[4].text.as_deref(), Some("working"));
    assert_eq!(events[5].kind, "error");
    assert!(events[5].is_error);
    assert_eq!(events[6].kind, "text_delta");
    assert_eq!(events[6].text.as_deref(), Some("tail"));

    // Bounded full channel never blocks (try_send drops excess)
    let (full_tx, mut full_rx) = mpsc::channel(1);
    let full_emitter = ProgressEmitter::new(full_tx, 9, 1);
    for i in 0..10 {
        full_emitter.emit("status", None, None, Some(format!("msg-{i}")), false);
    }
    let first = full_rx.try_recv().unwrap();
    assert_eq!(first.text.as_deref(), Some("msg-0"));
    assert!(full_rx.try_recv().is_err());
}

struct SubagentTestTgSink;

impl crate::tools::TgReplySink for SubagentTestTgSink {
    fn send(&self, _text: String) -> crate::tools::TgReplyFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn tg_reply_stripped_in_subagent_prepare_and_child_runs_even_when_parent_has_sink() {
    use crate::tools::{TELEGRAM_REPLY_TOOL, TgReplySink, tg_reply};

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("echo_prompt.py");
    std::fs::write(
        &script,
        r#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method, rid, params = req.get("method"), req.get("id"), req.get("params") or {}
    if rid is None:
        continue
    def ok(result):
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "result": result}) + "\n")
        sys.stdout.flush()
    if method == "initialize":
        ok({"protocolVersion": 1})
    elif method == "session/new":
        ok({"sessionId": "child-tg-check"})
    elif method == "session/prompt":
        prompt_text = params["prompt"][0]["text"]
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "child-tg-check",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "CHILD_OK:" + prompt_text}},
            },
        }) + "\n")
        sys.stdout.flush()
        ok({"stopReason": "end_turn"})
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "nope"}}) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let sink: Arc<dyn TgReplySink> = Arc::new(SubagentTestTgSink);
    let cmd = format!("python3 -I {}", script.display());

    tg_reply::with_tg_reply(Some(Arc::clone(&sink)), async {
        let args = SubagentArgs {
            cmd: Some(cmd.clone()),
            prompt: "do work".to_string(),
            ..Default::default()
        };
        let prepared = prepare_run(&guard, &args, 0, None).unwrap();
        assert!(prepared.tg_reply.is_none());
        assert!(
            !prepared
                .config
                .allowed_tools
                .as_ref()
                .is_some_and(|t| t.iter().any(|name| name == TELEGRAM_REPLY_TOOL))
        );

        // Even when executed inside a parent with `tg_reply = Some(...)`, the child run
        // executes with `tg_reply = None` and never exposes `telegram_reply`.
        let mut prepared_exec = prepare_run(&guard, &args, 0, None).unwrap();
        prepared_exec.forward = None;
        let out = Box::pin(execute_prepared_run(prepared_exec, None))
            .await
            .unwrap();
        assert!(out.contains("CHILD_OK:"), "{out}");
        assert!(out.contains("[System Constraint]"), "{out}");
        assert!(!out.contains(TELEGRAM_REPLY_TOOL), "{out}");
    })
    .await;
}

#[tokio::test]
async fn tg_reply_stripped_when_callback_handler_invokes_subagent() {
    use crate::tools::{TELEGRAM_REPLY_TOOL, TgReplySink};

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("echo_prompt.py");
    std::fs::write(
        &script,
        r#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method, rid, params = req.get("method"), req.get("id"), req.get("params") or {}
    if rid is None:
        continue
    def ok(result):
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "result": result}) + "\n")
        sys.stdout.flush()
    if method == "initialize":
        ok({"protocolVersion": 1})
    elif method == "session/new":
        ok({"sessionId": "child-tg-check"})
    elif method == "session/prompt":
        prompt_text = params["prompt"][0]["text"]
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "child-tg-check",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "CHILD_OK:" + prompt_text}},
            },
        }) + "\n")
        sys.stdout.flush()
        ok({"stopReason": "end_turn"})
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "nope"}}) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let sink: Arc<dyn TgReplySink> = Arc::new(SubagentTestTgSink);
    let cmd = format!("python3 -I {}", script.display());

    // Verify CallbackHandler strips `tg_reply` before invoking `subagent` tool calls.
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
    let handler = crate::acp::callbacks::CallbackHandler::new(
        guard.clone(),
        Arc::new(RwLock::new(PermissionMode::AutoAll)),
        Arc::new(RwLock::new(crate::acp::types::SessionModels::default())),
        false,
        ev_tx,
        false,
        Arc::new(Mutex::new(String::new())),
        None,
        0,
    )
    .with_tg_reply(Some(Arc::clone(&sink)));
    assert!(handler.has_tg_reply());

    let res = Box::pin(handler.handle_harness_tool_call(&serde_json::json!({
        "name": "subagent",
        "arguments": {
            "cmd": cmd,
            "prompt": "child task"
        }
    })))
    .await
    .unwrap();
    assert_eq!(res["isError"], false, "{res}");
    let out = res["output"].as_str().unwrap();
    assert!(out.contains("CHILD_OK:"), "{out}");
    assert!(!out.contains(TELEGRAM_REPLY_TOOL), "{out}");
}

#[tokio::test]
async fn bug_sink_reaches_subagents_from_the_handler_and_in_spawned_runs() {
    use crate::tools::bug_report::{RecordingBugSink, with_bug_sink};
    use crate::tools::{BUG_REPORT_TOOL, BugSink};

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("echo_prompt.py");
    std::fs::write(
        &script,
        r#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method, rid, params = req.get("method"), req.get("id"), req.get("params") or {}
    if rid is None:
        continue
    def ok(result):
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "result": result}) + "\n")
        sys.stdout.flush()
    if method == "initialize":
        ok({"protocolVersion": 1})
    elif method == "session/new":
        ok({"sessionId": "child-tg-check"})
    elif method == "session/prompt":
        prompt_text = params["prompt"][0]["text"]
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "child-tg-check",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "CHILD_OK:" + prompt_text}},
            },
        }) + "\n")
        sys.stdout.flush()
        ok({"stopReason": "end_turn"})
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "nope"}}) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let sink: Arc<dyn BugSink> = Arc::new(RecordingBugSink::default());
    let cmd = format!("python3 -I {}", script.display());
    let args = SubagentArgs {
        cmd: Some(cmd.clone()),
        prompt: "do work".to_string(),
        ..Default::default()
    };

    // Task-locals do not cross spawn: the prepared run carries the sink itself.
    let mut prepared = with_bug_sink(Some(Arc::clone(&sink)), async {
        prepare_run(&guard, &args, 0, None).unwrap()
    })
    .await;
    assert!(prepared.bug_sink.is_some());
    prepared.forward = None;
    let out = tokio::spawn(execute_prepared_run(prepared, None))
        .await
        .unwrap()
        .unwrap();
    assert!(out.contains(BUG_REPORT_TOOL), "{out}");

    let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
    let handler = crate::acp::callbacks::CallbackHandler::new(
        guard.clone(),
        Arc::new(RwLock::new(PermissionMode::AutoAll)),
        Arc::new(RwLock::new(crate::acp::types::SessionModels::default())),
        false,
        ev_tx,
        false,
        Arc::new(Mutex::new(String::new())),
        None,
        0,
    )
    .with_bug_report(Some(sink));
    let res = Box::pin(handler.handle_harness_tool_call(&serde_json::json!({
        "name": "subagent",
        "arguments": { "cmd": cmd, "prompt": "child task" }
    })))
    .await
    .unwrap();
    assert_eq!(res["isError"], false, "{res}");
    let out = res["output"].as_str().unwrap();
    assert!(out.contains(BUG_REPORT_TOOL), "{out}");
}

#[cfg(unix)]
#[tokio::test]
async fn tg_reply_stripped_across_subagent_broker_forwarded_runs() {
    use crate::tools::subagent_broker::{BrokerClient, BrokerServer, Runner, broker};
    use crate::tools::{TgReplySink, tg_reply};

    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let saw_tg_reply = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_tg_reply);

    let runner: Runner = Arc::new(move |_run| {
        let saw = Arc::clone(&saw_flag);
        Box::pin(async move {
            if tg_reply::current_tg_reply().is_some() {
                saw.store(true, Ordering::SeqCst);
            }
            (
                Ok("broker-ok".to_string()),
                crate::acp::TokenUsage::default(),
            )
        })
    });
    let server = BrokerServer::start(broker(), runner, &dir.path().join("b")).unwrap();
    server.allow_root(guard.root(), false);

    let client = BrokerClient {
        sock: server.path().to_path_buf(),
        token: server.token().to_string(),
        parent_task: None,
        depth: 0,
    };
    let args = SubagentArgs {
        prompt: "hi".to_string(),
        ..Default::default()
    };
    let sink: Arc<dyn TgReplySink> = Arc::new(SubagentTestTgSink);
    let (out, _) = tg_reply::with_tg_reply(Some(sink), async {
        client
            .run_with_allowed(&args, guard.root(), false, 0, None)
            .await
            .unwrap()
    })
    .await;
    assert_eq!(out, "broker-ok");
    assert!(!saw_tg_reply.load(Ordering::SeqCst));
}

#[test]
fn subagent_args_deserialize_and_parse_account_fields() {
    use crate::accounts::ParentAccountPolicy;

    let parsed: SubagentArgs = serde_json::from_value(serde_json::json!({
        "prompt": "do work",
        "role": "fast",
        "account": "mustafa-gemini",
        "account_policy": "spread",
    }))
    .expect("deserialize SubagentArgs");
    assert_eq!(parsed.account.as_deref(), Some("mustafa-gemini"));
    assert_eq!(parsed.account_policy.as_deref(), Some("spread"));

    let minimal: SubagentArgs = serde_json::from_value(serde_json::json!({
        "prompt": "do work",
    }))
    .expect("minimal SubagentArgs");
    assert_eq!(minimal.account, None);
    assert_eq!(minimal.account_policy, None);

    assert_eq!(
        parse_account_policy(None).unwrap(),
        ParentAccountPolicy::Auto
    );
    assert_eq!(
        parse_account_policy(Some("   ")).unwrap(),
        ParentAccountPolicy::Auto
    );
    assert_eq!(
        parse_account_policy(Some("AUTO")).unwrap(),
        ParentAccountPolicy::Auto
    );
    assert_eq!(
        parse_account_policy(Some(" parent ")).unwrap(),
        ParentAccountPolicy::Parent
    );
    assert_eq!(
        parse_account_policy(Some("Spread")).unwrap(),
        ParentAccountPolicy::Spread
    );
    assert!(parse_account_policy(Some("bogus")).is_err());
}

#[tokio::test]
async fn prepare_run_validates_account_pin_and_applies_account_policy() {
    use crate::accounts::{
        AccountBackend, AccountStore, ParentAccountPolicy, TEST_ACCOUNTS_DIR, with_parent_account,
    };

    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let store_dir = dir.path().join("accounts");
    let store = AccountStore::open(store_dir.clone());
    for (name, backend, on) in [
        ("murat-agy", AccountBackend::Agy, true),
        ("mustafa-gemini", AccountBackend::Agy, true),
        ("disabled-agy", AccountBackend::Agy, false),
        ("peer-claude", AccountBackend::Claude, true),
    ] {
        store.add(name, backend, Default::default()).unwrap();
        if on {
            store.set_enabled(name, true).unwrap();
        }
    }

    let store_path = store_dir.to_string_lossy().into_owned();
    let assert_hygienic = |err: anyhow::Error, checked: &str| {
        let msg = err.to_string();
        assert!(!msg.contains(&store_path), "leaked store path: {msg}");
        assert!(!msg.contains('/'), "leaked slash/path: {msg}");
        for peer in ["murat-agy", "mustafa-gemini", "disabled-agy", "peer-claude"] {
            if peer != checked {
                assert!(!msg.contains(peer), "leaked peer account {peer}: {msg}");
            }
        }
    };

    TEST_ACCOUNTS_DIR
        .scope(
            Some(store_dir.clone()),
            with_parent_account(Some("murat-agy".to_string()), async {
                // Valid pin selects the account and clears parent_account.
                let pinned = prepare_run(
                    &guard,
                    &SubagentArgs {
                        backend: Some("agy".to_string()),
                        prompt: "work".to_string(),
                        account: Some("mustafa-gemini".to_string()),
                        ..Default::default()
                    },
                    0,
                    None,
                )
                .unwrap();
                assert_eq!(pinned.config.account.as_deref(), Some("mustafa-gemini"));
                assert_eq!(pinned.parent_account, None);

                // Unknown, disabled, wrong-family and malformed names fail generically.
                for bad in ["missing-acc", "disabled-agy", "peer-claude"] {
                    let err = prepare_run(
                        &guard,
                        &SubagentArgs {
                            backend: Some("agy".to_string()),
                            prompt: "work".to_string(),
                            account: Some(bad.to_string()),
                            ..Default::default()
                        },
                        0,
                        None,
                    )
                    .err()
                    .unwrap();
                    assert_hygienic(err, bad);
                }
                for bad_syntax in ["../escape", "Upper", "default", "bad name"] {
                    let err = prepare_run(
                        &guard,
                        &SubagentArgs {
                            backend: Some("agy".to_string()),
                            prompt: "work".to_string(),
                            account: Some(bad_syntax.to_string()),
                            ..Default::default()
                        },
                        0,
                        None,
                    )
                    .err()
                    .unwrap();
                    assert_eq!(err.to_string(), "invalid account name", "bad={bad_syntax}");
                    assert_hygienic(err, bad_syntax);
                }

                // `spread` drops parent_account even when parent is set.
                let spread = prepare_run(
                    &guard,
                    &SubagentArgs {
                        backend: Some("agy".to_string()),
                        prompt: "work".to_string(),
                        account_policy: Some("spread".to_string()),
                        ..Default::default()
                    },
                    0,
                    None,
                )
                .unwrap();
                assert_eq!(spread.account_policy, ParentAccountPolicy::Spread);
                assert_eq!(spread.parent_account, None);

                // `parent` preserves parent_account and Parent policy.
                let parent = prepare_run(
                    &guard,
                    &SubagentArgs {
                        backend: Some("agy".to_string()),
                        prompt: "work".to_string(),
                        account_policy: Some("parent".to_string()),
                        ..Default::default()
                    },
                    0,
                    None,
                )
                .unwrap();
                assert_eq!(parent.account_policy, ParentAccountPolicy::Parent);
                assert_eq!(parent.parent_account.as_deref(), Some("murat-agy"));

                // Invalid account_policy fails fast.
                assert!(
                    prepare_run(
                        &guard,
                        &SubagentArgs {
                            backend: Some("agy".to_string()),
                            prompt: "work".to_string(),
                            account_policy: Some("invalid".to_string()),
                            ..Default::default()
                        },
                        0,
                        None,
                    )
                    .is_err()
                );
            }),
        )
        .await;
}

#[tokio::test]
async fn remote_subagent_account_pin_spread_and_low_quota_auto() {
    use crate::accounts::{
        AccountBackend, AccountStore, QuotaBucket, TEST_ACCOUNTS_DIR, now_secs, seed_quota,
        with_parent_account,
    };
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let store_dir = dir.path().join("accounts");
    let store = AccountStore::open(store_dir.clone());
    for name in ["murat-agy", "mustafa-gemini"] {
        store
            .add(name, AccountBackend::Agy, Default::default())
            .unwrap();
        store.set_enabled(name, true).unwrap();
    }
    let now = now_secs();
    let agy_buckets = |q5h: f64, q7d: f64| {
        vec![
            QuotaBucket {
                label: "Gemini 5h".to_string(),
                remaining_pct: Some(q5h),
                resets_at: None,
                disabled: false,
                detail: None,
            },
            QuotaBucket {
                label: "Gemini 7d".to_string(),
                remaining_pct: Some(q7d),
                resets_at: None,
                disabled: false,
                detail: None,
            },
        ]
    };
    seed_quota(&store, "murat-agy", now, agy_buckets(20.0, 80.0));
    seed_quota(&store, "mustafa-gemini", now, agy_buckets(90.0, 90.0));

    // Prepare checks: low-quota parent + auto omits parent_account; parent keeps it; spread omits it.
    TEST_ACCOUNTS_DIR
        .scope(
            Some(store_dir.clone()),
            with_parent_account(Some("murat-agy".to_string()), async {
                let p_auto_low = prepare_run(
                    &guard,
                    &SubagentArgs {
                        backend: Some("agy".to_string()),
                        model: Some("gemini-4-flash".to_string()),
                        prompt: "work".to_string(),
                        ..Default::default()
                    },
                    0,
                    Some(RemoteSubagentTarget::default()),
                )
                .unwrap();
                assert_eq!(p_auto_low.parent_account, None);

                let p_parent = prepare_run(
                    &guard,
                    &SubagentArgs {
                        backend: Some("agy".to_string()),
                        model: Some("gemini-4-flash".to_string()),
                        account_policy: Some("parent".to_string()),
                        prompt: "work".to_string(),
                        ..Default::default()
                    },
                    0,
                    Some(RemoteSubagentTarget::default()),
                )
                .unwrap();
                assert_eq!(p_parent.parent_account.as_deref(), Some("murat-agy"));

                let p_spread = prepare_run(
                    &guard,
                    &SubagentArgs {
                        backend: Some("agy".to_string()),
                        model: Some("gemini-4-flash".to_string()),
                        account_policy: Some("spread".to_string()),
                        prompt: "work".to_string(),
                        ..Default::default()
                    },
                    0,
                    Some(RemoteSubagentTarget::default()),
                )
                .unwrap();
                assert_eq!(p_spread.parent_account, None);

                let p_pinned = prepare_run(
                    &guard,
                    &SubagentArgs {
                        role: Some("fast".to_string()),
                        account: Some("server-only-acc".to_string()),
                        prompt: "work".to_string(),
                        ..Default::default()
                    },
                    0,
                    Some(RemoteSubagentTarget::default()),
                )
                .unwrap();
                assert_eq!(p_pinned.config.account.as_deref(), Some("server-only-acc"));
                assert_eq!(p_pinned.parent_account, None);
            }),
        )
        .await;

    // Live mock remote TCP server: verifies hello fields + `account=` in result header and `advise`.
    let spawn_mock_remote = |welcome_acc: Option<&'static str>, notif_acc: Option<&'static str>| async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (hello_tx, hello_rx) = tokio::sync::oneshot::channel::<Value>();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader);
            let mut line = String::new();
            lines.read_line(&mut line).await.unwrap();
            let hello: Value = serde_json::from_str(line.trim()).unwrap();
            let _ = hello_tx.send(hello);

            let welcome = json!({
                "type": "welcome",
                "ok": true,
                "backend": "agy",
                "account": welcome_acc,
            });
            writer
                .write_all(format!("{welcome}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();

            loop {
                line.clear();
                let n = lines.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                let Some(id) = req.get("id").cloned() else {
                    continue;
                };
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        if let Some(acc) = notif_acc {
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "harness/account",
                                "params": { "account": acc, "backend": "agy" },
                            });
                            writer
                                .write_all(format!("{notif}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "protocolVersion": 1, "agentInfo": { "name": "mock-agy" } }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "session/new" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "sessionId": "rem-sess-1" }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "session/prompt" => {
                        let chunk = json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "rem-sess-1",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "remote-ok" }
                                }
                            }
                        });
                        writer
                            .write_all(format!("{chunk}\n").as_bytes())
                            .await
                            .unwrap();
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "stopReason": "end_turn" }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    _ => {
                        let resp = json!({ "jsonrpc": "2.0", "id": id, "result": {} });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
                writer.flush().await.unwrap();
            }
        });
        (addr, hello_rx, task)
    };

    // Case A: pinned `account` forwards hello.account, omits hello.parent_account, and shows `account=` in output.
    let (addr_a, hello_rx_a, task_a) = spawn_mock_remote(Some("mustafa-gemini"), None).await;
    let target_a = RemoteSubagentTarget {
        server_addr: addr_a,
        parent_account: Some("murat-agy".to_string()),
        ..Default::default()
    };
    let out_a = TEST_ACCOUNTS_DIR
        .scope(
            Some(store_dir.clone()),
            with_parent_account(
                Some("murat-agy".to_string()),
                run_subagent_with_context(
                    &guard,
                    SubagentArgs {
                        role: Some("fast".to_string()),
                        account: Some("mustafa-gemini".to_string()),
                        prompt: "run pinned".to_string(),
                        ..Default::default()
                    },
                    0,
                    Some(target_a),
                ),
            ),
        )
        .await
        .unwrap();
    let hello_a = hello_rx_a.await.unwrap();
    assert_eq!(hello_a["account"], "mustafa-gemini");
    assert!(hello_a.get("parent_account").is_none());
    assert!(out_a.contains("account=mustafa-gemini"), "{out_a}");
    task_a.abort();

    // Case B: `spread` omits `parent_account` even when RemoteSubagentTarget had parent_account set,
    // and live `harness/account` updates `account=` in the result header.
    let (addr_b, hello_rx_b, task_b) = spawn_mock_remote(None, Some("mustafa-gemini")).await;
    let target_b = RemoteSubagentTarget {
        server_addr: addr_b,
        parent_account: Some("murat-agy".to_string()),
        ..Default::default()
    };
    let out_b = TEST_ACCOUNTS_DIR
        .scope(
            Some(store_dir.clone()),
            with_parent_account(
                Some("murat-agy".to_string()),
                run_subagent_with_context(
                    &guard,
                    SubagentArgs {
                        role: Some("fast".to_string()),
                        account_policy: Some("spread".to_string()),
                        prompt: "run spread".to_string(),
                        ..Default::default()
                    },
                    0,
                    Some(target_b),
                ),
            ),
        )
        .await
        .unwrap();
    let hello_b = hello_rx_b.await.unwrap();
    assert!(hello_b.get("account").is_none());
    assert!(hello_b.get("parent_account").is_none());
    assert!(out_b.contains("account=mustafa-gemini"), "{out_b}");
    task_b.abort();

    // Case C: `advise` sharing remote AcpSession also reports `account=` in its `[advisor ...]` header.
    let (addr_c, _hello_rx_c, task_c) = spawn_mock_remote(None, Some("adv-acc")).await;
    let target_c = RemoteSubagentTarget {
        server_addr: addr_c,
        ..Default::default()
    };
    let rt = Arc::new(AdvisorRuntime::new(crate::fleet::proto::AdvisorPolicy {
        enabled: true,
        backend: Some("agy".to_string()),
        model: Some("gemini-4-neon".to_string()),
        reasoning: None,
        max_calls: 3,
    }));
    let out_c = run_subagent_with_full_context(
        &guard,
        SubagentArgs {
            action: Some("advise".to_string()),
            prompt: "stuck on issue".to_string(),
            ..Default::default()
        },
        0,
        Some(target_c),
        Some(Arc::clone(&rt)),
    )
    .await
    .unwrap();
    assert!(out_c.contains("account=adv-acc"), "{out_c}");
    rt.shutdown().await;
    task_c.abort();
}
