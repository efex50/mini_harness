use std::time::Duration;

use super::*;

fn budget(max_depth: usize, max_tasks: u32, max_tokens: u64, max_concurrent: usize) -> Budget {
    Budget {
        max_depth,
        max_tasks,
        max_tokens,
        max_concurrent,
    }
}

fn usage(input: u64) -> TokenUsage {
    TokenUsage {
        input,
        ..Default::default()
    }
}

fn echo_runner() -> Runner {
    Arc::new(|run: ForwardedRun| {
        Box::pin(async move {
            let out = format!("depth={} prompt={}", run.depth, run.spec.prompt);
            (Ok(out), usage(10))
        })
    })
}

struct Fixture {
    dir: tempfile::TempDir,
    server: BrokerServer,
    broker: Arc<Broker>,
}

impl Fixture {
    fn new(limits: Budget, runner: Runner) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let broker = Broker::new(limits);
        let server =
            BrokerServer::start(Arc::clone(&broker), runner, &dir.path().join("b")).unwrap();
        server.allow_root(dir.path(), false);
        Self {
            dir,
            server,
            broker,
        }
    }

    fn client(&self, parent_task: Option<u64>) -> BrokerClient {
        BrokerClient {
            sock: self.server.path().to_path_buf(),
            token: self.server.token().to_string(),
            parent_task,
            depth: 1,
        }
    }

    async fn run(&self, client: &BrokerClient) -> Result<(String, TokenUsage), ForwardError> {
        let spec = SubagentArgs {
            prompt: "hi".to_string(),
            ..Default::default()
        };
        client.run(&spec, self.dir.path(), false, 1).await
    }
}

fn failure(res: Result<(String, TokenUsage), ForwardError>) -> String {
    match res {
        Err(ForwardError::Failed(e)) => e.to_string(),
        other => panic!("expected a broker failure, got {other:?}"),
    }
}

#[tokio::test]
async fn socket_round_trip_with_private_permissions_and_token_check() {
    let fx = Fixture::new(budget(3, 0, 0, 2), echo_runner());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(fx.server.path()), 0o600);
        assert_eq!(mode(fx.server.path().parent().unwrap()), 0o700);
    }
    assert_eq!(fx.server.token().len(), 32);

    let (out, used) = fx.run(&fx.client(None)).await.unwrap();
    assert_eq!(out, "depth=1 prompt=hi");
    assert_eq!(used, usage(10));

    let mut bad = fx.client(None);
    bad.token = "0".repeat(32);
    assert!(failure(fx.run(&bad).await).contains("token rejected"));

    let outside = tempfile::tempdir().unwrap();
    let spec = SubagentArgs::default();
    let res = fx.client(None).run(&spec, outside.path(), false, 1).await;
    assert!(failure(res).contains("outside the workspaces"));
}

#[tokio::test]
async fn depth_task_and_token_budgets_are_enforced() {
    let fx = Fixture::new(budget(2, 0, 0, 2), echo_runner());
    let root = fx.broker.admit(None, 0).await.unwrap();
    let child = fx.broker.admit(Some(root.id()), 0).await.unwrap();
    // A client cannot lie its way below its parent's depth.
    let res = fx.run(&fx.client(Some(child.id()))).await;
    assert!(failure(res).contains("depth limit"));

    let fx = Fixture::new(budget(3, 1, 0, 2), echo_runner());
    fx.run(&fx.client(None)).await.unwrap();
    let err = failure(fx.run(&fx.client(None)).await);
    assert!(
        err.contains("task budget") && err.contains(MAX_TASKS_ENV),
        "{err}"
    );

    let fx = Fixture::new(budget(3, 0, 5, 2), echo_runner());
    fx.run(&fx.client(None)).await.unwrap();
    assert!(failure(fx.run(&fx.client(None)).await).contains("token budget"));
}

#[tokio::test]
async fn waiting_parent_releases_its_permit_and_usage_rolls_up() {
    let fx = Fixture::new(budget(3, 0, 0, 1), echo_runner());
    let parent = fx.broker.admit(None, 0).await.unwrap();
    let parent_id = parent.id();
    assert!(fx.broker.task(parent_id).unwrap().holds_permit);

    // One slot, held by the parent: the child must not deadlock.
    tokio::time::timeout(Duration::from_secs(5), fx.run(&fx.client(Some(parent_id))))
        .await
        .expect("no deadlock")
        .unwrap();
    // The server finishes the child (and resumes the parent) before replying.
    let snap = fx.broker.task(parent_id).unwrap();
    assert!(snap.holds_permit);
    assert_eq!(snap.children.len(), 1);
    let child = fx.broker.task(snap.children[0]).unwrap();
    assert_eq!((child.parent, child.own), (Some(parent_id), usage(10)));

    parent.finish(usage(5)).await;
    let snap = fx.broker.task(parent_id).unwrap();
    assert_eq!((snap.own, snap.subtree), (usage(5), usage(15)));
    assert_eq!(fx.broker.tokens_used(), 15);
    assert!(!snap.holds_permit);
}

#[tokio::test]
async fn full_slots_queue_instead_of_failing() {
    let broker = Broker::new(budget(3, 0, 0, 1));
    let first = broker.admit(None, 0).await.unwrap();
    let waiter = {
        let broker = Arc::clone(&broker);
        tokio::spawn(async move { broker.admit(None, 0).await.map(|t| t.id()) })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiter.is_finished(), "queued while the slot is taken");
    first.finish(usage(0)).await;
    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn disconnect_and_parent_cancellation_cancel_the_subtree() {
    let hang: Runner = Arc::new(|_| Box::pin(std::future::pending()));
    let fx = Fixture::new(budget(4, 0, 0, 4), hang);
    let parent = fx.broker.admit(None, 0).await.unwrap();
    let parent_id = parent.id();
    let client = fx.client(Some(parent_id));

    // Socket disconnect (the client future is dropped by the timeout).
    let gone = tokio::time::timeout(Duration::from_millis(100), fx.run(&client)).await;
    assert!(gone.is_err());
    let child = fx.broker.task(parent_id).unwrap().children[0];
    for _ in 0..100 {
        if fx.broker.task(child).unwrap().finished {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let snap = fx.broker.task(child).unwrap();
    assert!(snap.finished && snap.cancelled);

    // Parent cancellation reaches a running child.
    let pending = fx.run(&client);
    let cancel = async {
        while fx.broker.task(parent_id).unwrap().children.len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(parent);
    };
    let (res, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(pending, cancel)
    })
    .await
    .unwrap();
    assert!(failure(res).contains("cancelled"));
}

#[tokio::test]
async fn missing_socket_is_reported_as_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    let client = BrokerClient {
        sock: dir.path().join("nope.sock"),
        token: String::new(),
        parent_task: None,
        depth: 1,
    };
    let res = client
        .run(&SubagentArgs::default(), dir.path(), false, 1)
        .await;
    assert!(matches!(res, Err(ForwardError::Unreachable(_))), "{res:?}");
}

#[tokio::test]
async fn run_with_allowed_forwards_allowed_tools() {
    let runner: Runner = Arc::new(|run: ForwardedRun| {
        Box::pin(async move {
            let tools = run
                .allowed_tools
                .map(|t| t.join(","))
                .unwrap_or_else(|| "none".to_string());
            (Ok(format!("tools={tools}")), usage(1))
        })
    });
    let fx = Fixture::new(budget(3, 0, 0, 2), runner);
    let spec = SubagentArgs {
        prompt: "hi".into(),
        ..Default::default()
    };
    let allowed = vec!["ls".to_string(), "read".to_string()];
    let (out, _) = fx
        .client(None)
        .run_with_allowed(&spec, fx.dir.path(), false, 1, Some(&allowed))
        .await
        .unwrap();
    assert_eq!(out, "tools=ls,read");
}

fn progress_runner() -> Runner {
    Arc::new(|run: ForwardedRun| {
        Box::pin(async move {
            let tx = run.progress_tx.expect("progress_tx provided");
            let depth = u32::try_from(run.depth).unwrap_or(u32::MAX);
            let _ = tx.try_send(BrokerProgress {
                task_id: run.task_id,
                depth,
                ts_ms: 100,
                kind: "tool_start".into(),
                tool: Some("read".into()),
                summary: Some("running".into()),
                text: None,
                is_error: false,
            });
            let _ = tx.try_send(BrokerProgress {
                task_id: run.task_id,
                depth,
                ts_ms: 200,
                kind: "tool_end".into(),
                tool: Some("read".into()),
                summary: Some("src/lib.rs".into()),
                text: None,
                is_error: false,
            });
            let _ = tx.try_send(BrokerProgress {
                task_id: run.task_id,
                depth,
                ts_ms: 300,
                kind: "text_delta".into(),
                tool: None,
                summary: None,
                text: Some("hello world".into()),
                is_error: false,
            });
            (Ok(format!("done:{}", run.spec.prompt)), usage(42))
        })
    })
}

#[tokio::test]
async fn progress_streaming_over_default_transport_drains_before_reply() {
    let fx = Fixture::new(budget(3, 0, 0, 2), progress_runner());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let spec = SubagentArgs {
        prompt: "stream-test".into(),
        ..Default::default()
    };
    let (out, used) = fx
        .client(None)
        .run_with_allowed_and_progress(&spec, fx.dir.path(), false, 1, None, Some(tx))
        .await
        .unwrap();
    assert_eq!(out, "done:stream-test");
    assert_eq!(used, usage(42));

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    assert_eq!(events.len(), 3, "got {events:?}");
    assert_eq!(events[0].kind, "tool_start");
    assert_eq!(events[0].tool.as_deref(), Some("read"));
    assert_eq!(events[0].depth, 1);
    assert_eq!(events[1].kind, "tool_end");
    assert_eq!(events[1].summary.as_deref(), Some("src/lib.rs"));
    assert_eq!(events[2].kind, "text_delta");
    assert_eq!(events[2].text.as_deref(), Some("hello world"));
    assert_eq!(events[0].task_id, events[1].task_id);
    assert_eq!(events[1].task_id, events[2].task_id);
}

#[tokio::test]
async fn loopback_tcp_transport_streams_progress_and_validates_security() {
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::new(budget(3, 0, 0, 2));
    let server = BrokerServer::start_tcp(Arc::clone(&broker), progress_runner()).unwrap();
    server.allow_root(dir.path(), false);

    // Endpoint must be strictly 127.0.0.1:<port>
    let addr_str = server.path().to_string_lossy().into_owned();
    let addr: std::net::SocketAddr = addr_str.parse().expect("valid SocketAddr");
    assert!(addr.ip().is_loopback(), "expected loopback, got {addr}");
    assert_eq!(server.token().len(), 32);

    let client = BrokerClient {
        sock: server.path().to_path_buf(),
        token: server.token().to_string(),
        parent_task: None,
        depth: 1,
    };
    let spec = SubagentArgs {
        prompt: "tcp-stream".into(),
        ..Default::default()
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (out, used) = client
        .run_tcp_with_progress(&spec, dir.path(), false, 1, None, Some(tx))
        .await
        .unwrap();
    assert_eq!(out, "done:tcp-stream");
    assert_eq!(used, usage(42));

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    assert_eq!(events.len(), 3, "got {events:?}");
    assert_eq!(events[0].kind, "tool_start");
    assert_eq!(events[1].kind, "tool_end");
    assert_eq!(events[2].kind, "text_delta");

    // Constant-time token rejection over TCP
    let mut bad_token = client.clone();
    bad_token.token = "0".repeat(32);
    let res = bad_token
        .run_tcp_with_progress(&spec, dir.path(), false, 1, None, None)
        .await;
    assert!(failure(res).contains("token rejected"));

    // Workspace ancestry rejection over TCP
    let outside = tempfile::tempdir().unwrap();
    let res = client
        .run_tcp_with_progress(&spec, outside.path(), false, 1, None, None)
        .await;
    assert!(failure(res).contains("outside the workspaces"));

    // Non-loopback IP strictly rejected by client without connecting
    let non_loopback = BrokerClient {
        sock: PathBuf::from("192.0.2.1:9999"),
        token: server.token().to_string(),
        parent_task: None,
        depth: 1,
    };
    let res = non_loopback
        .run_tcp_with_progress(&spec, dir.path(), false, 1, None, None)
        .await;
    assert!(failure(res).contains("non-loopback"));
}

/// `base/parent/child` plus `base/other`; the requester is rooted at `child`.
struct Tree3 {
    _tmp: tempfile::TempDir,
    base: PathBuf,
}

impl Tree3 {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(base.join("parent/child")).unwrap();
        std::fs::create_dir_all(base.join("other")).unwrap();
        for i in 0..12 {
            std::fs::write(base.join(format!("other/f{i}")), "x").unwrap();
        }
        std::fs::write(base.join("parent/p.txt"), "x").unwrap();
        Self { _tmp: tmp, base }
    }

    fn guard(&self, rel: &str) -> WorkspaceGuard {
        WorkspaceGuard::new(self.base.join(rel), false).unwrap()
    }

    fn binding(
        &self,
        context: Option<EscalationContext>,
        notes: Option<tokio::sync::mpsc::UnboundedSender<BrokerProgress>>,
    ) -> EscalationBinding {
        let parent = self.guard("parent");
        let child = WorkspaceGuard::with_scope(
            self.base.join("parent/child"),
            false,
            parent.scope().attenuate(&self.base.join("parent/child")),
        )
        .unwrap();
        let decider = notes.map(|tx| ParentDecider {
            task: None,
            notify: Arc::new(move |p| {
                let _ = tx.send(p);
            }),
        });
        EscalationBinding::subagent(7, 1, child, parent, decider, context)
    }

    fn ask(&self, rel: &str) -> EscalationRequest {
        EscalationRequest::new(
            0,
            0,
            EscalationKind::Scope {
                path_canon: self.base.join(rel).to_string_lossy().into_owned(),
                access: ScopeAccess::Read,
                level: ScopeLevel::L3,
                ttl_secs: 60,
            },
            "need it",
        )
    }
}

/// A root decider answering every request with `decision`, recording what it saw.
fn root_decider(
    decision: EscalationDecision,
) -> (EscalationContext, Arc<Mutex<Vec<EscalationRequest>>>) {
    let (escalator, mut rx) = ChannelEscalator::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Some((req, reply)) = rx.recv().await {
            lock(&log).push(req);
            let _ = reply.send(decision.clone());
        }
    });
    (EscalationContext::new(escalator, None), seen)
}

fn granted(decision: EscalationDecision) -> ScopeGrantSpec {
    match decision {
        EscalationDecision::Grant { grant: Some(g) } => g,
        other => panic!("expected a grant, got {other:?}"),
    }
}

#[test]
fn scope_levels_are_classified_by_containment() {
    let level = |p: &str| {
        classify_scope_level(
            Path::new("/w/a/sub"),
            Some(Path::new("/w/a")),
            Some(Path::new("/w")),
            Path::new(p),
        )
    };
    assert_eq!(level("/w/a/sub/x"), ScopeLevel::L0);
    assert_eq!(level("/w/a/x"), ScopeLevel::L1);
    assert_eq!(level("/w/b"), ScopeLevel::L2);
    assert_eq!(level("/etc"), ScopeLevel::L3);
    assert_eq!(level("/w/ab"), ScopeLevel::L2);
}

#[tokio::test]
async fn l1_is_answered_by_its_parent_only() {
    let t = Tree3::new();
    let broker = Broker::new(budget(3, 0, 0, 2));
    let (notes_tx, mut notes) = tokio::sync::mpsc::unbounded_channel();
    let binding = t.binding(None, Some(notes_tx));
    let parent = t.guard("parent");
    let decide = async {
        let note = notes.recv().await.unwrap();
        assert_eq!(note.kind, "escalation");
        let summary = note.summary.unwrap();
        let id = summary.split(' ').next().unwrap();
        assert!(summary.ends_with("p.txt"), "{summary}");
        // Neither a sibling task nor an agent with another root may answer.
        assert!(broker.decide(id, Some(9), &parent, true).is_err());
        assert!(broker.decide(id, None, &t.guard("other"), true).is_err());
        assert_eq!(broker.pending_escalations(7).len(), 1);
        broker.decide(id, None, &parent, true).unwrap();
    };
    let (decision, ()) = tokio::join!(broker.escalate(&binding, t.ask("parent/p.txt")), decide);
    let grant = granted(decision);
    assert_eq!(grant.origin, GrantOrigin::Parent);
    assert_eq!(grant.task_id, "task-7");
    assert!(broker.pending_escalations(7).is_empty());
}

#[tokio::test]
async fn l1_timeout_and_wider_paths_reach_the_root_decider() {
    let t = Tree3::new();
    let broker = Broker::new(budget(3, 0, 0, 2));
    broker.set_l1_timeout(Duration::from_millis(30));
    let (context, seen) = root_decider(EscalationDecision::Grant { grant: None });
    let (notes_tx, mut notes) = tokio::sync::mpsc::unbounded_channel();
    let binding = t.binding(Some(context), Some(notes_tx));

    let grant = granted(broker.escalate(&binding, t.ask("parent/p.txt")).await);
    assert_eq!(grant.origin, GrantOrigin::Parent);
    assert!(notes.try_recv().is_ok());

    // Outside the parent: the parent is never asked, and the level is the harness' own.
    let grant = granted(broker.escalate(&binding, t.ask("other/f0")).await);
    assert_eq!(grant.origin, GrantOrigin::Human);
    assert!(notes.try_recv().is_err());
    let seen = lock(&seen);
    assert_eq!(seen.len(), 2);
    assert!(matches!(
        seen[1].kind,
        EscalationKind::Scope {
            level: ScopeLevel::L3,
            ..
        }
    ));
}

#[tokio::test]
async fn denials_are_cached_and_escalations_capped() {
    let t = Tree3::new();
    let broker = Broker::new(budget(3, 0, 0, 2));
    let (context, seen) = root_decider(EscalationDecision::deny("no"));
    let binding = t.binding(Some(context), None);
    for _ in 0..3 {
        assert!(matches!(
            broker.escalate(&binding, t.ask("other/f0")).await,
            EscalationDecision::Deny { .. }
        ));
    }
    assert_eq!(lock(&seen).len(), 1, "cached denials do not ask again");
    for i in 1..12 {
        broker
            .escalate(&binding, t.ask(&format!("other/f{i}")))
            .await;
    }
    assert_eq!(lock(&seen).len(), MAX_TOTAL_ESCALATIONS);

    // At most two may wait at once; dropping them frees the slots.
    let (escalator, mut rx) = ChannelEscalator::new();
    let binding = t.binding(Some(EscalationContext::new(escalator, None)), None);
    {
        let first = broker.escalate(&binding, t.ask("other/f0"));
        let second = broker.escalate(&binding, t.ask("other/f1"));
        tokio::pin!(first, second);
        tokio::select! {
            biased;
            _ = &mut first => panic!("undecided"),
            _ = &mut second => panic!("undecided"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        let third = broker.escalate(&binding, t.ask("other/f2")).await;
        assert!(
            matches!(&third, EscalationDecision::Deny { reason } if reason.contains("pending"))
        );
    }
    assert_eq!(lock(&binding.ledger).pending, 0);
    assert!(rx.try_recv().is_ok());
}

#[tokio::test]
async fn broker_escalate_rpc_over_both_transports_checks_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::new(budget(3, 0, 0, 2));
    let (context, seen) = root_decider(EscalationDecision::Grant { grant: None });
    broker.set_root_context(Some(context));
    let unix =
        BrokerServer::start(Arc::clone(&broker), echo_runner(), &dir.path().join("b")).unwrap();
    let tcp = BrokerServer::start_tcp(Arc::clone(&broker), echo_runner()).unwrap();
    let request = EscalationRequest::new(
        99,
        1,
        EscalationKind::Tool {
            title: "edit".into(),
            summary: "write x".into(),
            args_hash: "h".into(),
        },
        "",
    );
    let client = |server: &BrokerServer, token: String| BrokerClient {
        sock: server.path().to_path_buf(),
        token,
        parent_task: None,
        depth: 1,
    };
    let ok = client(&unix, unix.token().into()).escalate(&request).await;
    assert!(matches!(ok, Ok(EscalationDecision::Grant { grant: None })));
    let ok = client(&tcp, tcp.token().into())
        .escalate_tcp(&request)
        .await;
    assert!(matches!(ok, Ok(EscalationDecision::Grant { .. })));
    let err = client(&unix, "0".repeat(32))
        .escalate(&request)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("token rejected"), "{err}");
    // The task id the client claimed is not the one it sent.
    assert!(lock(&seen).iter().all(|r| r.task_id == 0));
}

#[tokio::test]
async fn scope_request_grants_into_the_requesters_scope() {
    use crate::tools::scope::{ScopeRequestArgs, run_scope_request};
    let t = Tree3::new();
    let broker = Broker::new(budget(3, 0, 0, 2));
    let (context, seen) = root_decider(EscalationDecision::Grant { grant: None });
    let binding = t.binding(Some(context), None);
    let child = binding.guard.clone().unwrap();
    let args = |path: &str| ScopeRequestArgs {
        path: path.into(),
        access: ScopeAccess::Read,
        reason: "why".into(),
        ttl_secs: None,
    };
    let target = t.base.join("parent/p.txt");
    assert!(child.resolve_existing(&target.to_string_lossy()).is_err());
    run_scope_request(&broker, &binding, args("../p.txt"))
        .await
        .unwrap();
    child.resolve_existing(&target.to_string_lossy()).unwrap();
    child.scope().end_task("task-7");
    assert!(child.resolve_existing(&target.to_string_lossy()).is_err());

    assert!(
        run_scope_request(&broker, &binding, args("../missing"))
            .await
            .is_err()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(t.base.join("other"), t.base.join("parent/link")).unwrap();
        let err = run_scope_request(&broker, &binding, args("../link/f0"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
    }
    assert_eq!(lock(&seen).len(), 1);
}

#[tokio::test]
async fn read_capped_line_rejects_oversized_lines() {
    let data = b"short\n0123456789abcdef\n";
    let mut reader = tokio::io::BufReader::new(&data[..]);
    let mut buf = Vec::new();
    assert_eq!(
        read_capped_line(&mut reader, &mut buf, 10).await.unwrap(),
        Some("short".to_string())
    );
    let err = read_capped_line(&mut reader, &mut buf, 10)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("exceeded 10 byte limit"));
}

#[tokio::test]
async fn broker_message_rpc_delivers_to_descendant_and_blocks_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::new(budget(4, 0, 0, 4));
    let server =
        BrokerServer::start(Arc::clone(&broker), echo_runner(), &dir.path().join("b")).unwrap();

    let parent = broker.admit(None, 0).await.unwrap();
    let child = broker.admit(Some(parent.id()), 1).await.unwrap();
    let sibling = broker.admit(None, 0).await.unwrap();

    let child_inbox = Arc::new(harness_core::inbox::AgentInbox::with_defaults());
    broker.bind_inbox(child.id(), Arc::clone(&child_inbox));

    // Parent can send queued and steer messages to its child over broker IPC.
    let parent_client = BrokerClient {
        sock: server.path().to_path_buf(),
        token: server.token().into(),
        parent_task: Some(parent.id()),
        depth: 1,
    };
    let (id1, q1) = parent_client
        .send_message(child.id(), "parent", "queue", "remember clippy")
        .await
        .unwrap();
    assert_eq!(id1, 1);
    assert_eq!(q1, 1);

    let (id2, q2) = parent_client
        .send_message(child.id(), "parent", "steer", "pause and check tests")
        .await
        .unwrap();
    assert_eq!(id2, 2);
    assert_eq!(q2, 2);

    // Also exercise loopback TCP transport for broker/message.
    let tcp_server = BrokerServer::start_tcp(Arc::clone(&broker), echo_runner()).unwrap();
    let tcp_client = BrokerClient {
        sock: tcp_server.path().to_path_buf(),
        token: tcp_server.token().into(),
        parent_task: Some(parent.id()),
        depth: 1,
    };
    let (id3, q3, mode) = tcp_client
        .send_message_tcp(child.id(), "parent", "interrupt", "tcp follow-up")
        .await
        .unwrap();
    assert_eq!(id3, 3);
    assert_eq!(q3, 3);
    assert_eq!(mode.as_deref(), Some("queued"));

    // Unrelated sibling is rejected as unauthorized.
    let sibling_client = BrokerClient {
        sock: server.path().to_path_buf(),
        token: server.token().into(),
        parent_task: Some(sibling.id()),
        depth: 1,
    };
    let err = sibling_client
        .send_message(child.id(), "sibling", "interrupt", "hijack")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unauthorized"), "{err}");

    let steers = child_inbox.drain_steers();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0].text, "pause and check tests");
    let rest = child_inbox.read_all();
    assert_eq!(rest.len(), 2);
    assert_eq!(rest[0].text, "remember clippy");
    assert_eq!(rest[1].text, "tcp follow-up");

    child.finish(TokenUsage::default()).await;
    parent.finish(TokenUsage::default()).await;
    sibling.finish(TokenUsage::default()).await;
}
