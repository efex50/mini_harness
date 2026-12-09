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

#[tokio::test]
async fn background_list_and_unknown_action_work() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

    let listed = run_subagent(
        &guard,
        SubagentArgs {
            action: Some("list".to_string()),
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
        started: Instant::now() - Duration::from_millis(50),
        finished: std::sync::Mutex::new(None),
        status: RwLock::new(JobStatus::Running),
        notify: Arc::new(Notify::new()),
        abort_handle: std::sync::Mutex::new(None),
        live_tools: Mutex::new(Vec::new()),
        live_output: Mutex::new(String::new()),
        turns: AtomicUsize::new(0),
        task_id: AtomicU64::new(0),
    };

    assert!(job.elapsed_ms() >= 50);
    *job.finished.lock().unwrap() = Some(Instant::now());
    let frozen_first = job.elapsed_ms();
    std::thread::sleep(Duration::from_millis(20));
    let frozen_second = job.elapsed_ms();
    assert_eq!(frozen_first, frozen_second);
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
    assert_eq!(resolve_timeout(Some(10), false, max), Some(1_000));
    assert_eq!(resolve_timeout(Some(1_800_000), true, max), Some(1_800_000));
    assert_eq!(resolve_timeout(Some(9_999_999), false, max), Some(max));
    assert_eq!(resolve_timeout(None, false, 60_000), Some(60_000));
}

#[test]
fn max_timeout_env_overrides_settings_default() {
    // Single test touching this env var.
    unsafe { std::env::set_var(MAX_TIMEOUT_ENV, "7200000") };
    assert_eq!(effective_max_timeout_ms(), 7_200_000);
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
    assert_eq!(p.config.model.as_deref(), Some("opus"));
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
