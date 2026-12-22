//! C11/C12/C14/C15 against a scripted ACP agent.

use serde_json::Value;
use tokio::sync::mpsc;

use super::*;
use crate::tools::subagent::{SubagentArgs, run_subagent};
use crate::tools::subagent_pool::process_pool;

const MOCK: &str = r#"
import json, os, sys
mode = sys.argv[1] if len(sys.argv) > 1 else ""
count = 0
def send(m):
    sys.stdout.write(json.dumps(m) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    req = json.loads(line)
    method, rid, params = req.get("method"), req.get("id"), req.get("params") or {}
    if rid is None:
        continue
    ok = lambda result: send({"jsonrpc": "2.0", "id": rid, "result": result})
    if method == "initialize":
        caps = {"sessionCapabilities": {"fork": {}}} if mode.startswith("fork") else {}
        ok({"protocolVersion": 1, "agentCapabilities": caps})
    elif method == "session/new":
        count += 1
        ok({"sessionId": "%d-s%d" % (os.getpid(), count)})
    elif method == "session/fork" and mode == "fork":
        count += 1
        ok({"sessionId": "%d-f%d" % (os.getpid(), count)})
    elif method == "session/prompt":
        sid = params["sessionId"]
        text = "pid=%d sid=%s\n%s" % (os.getpid(), sid, params["prompt"][0]["text"])
        if mode == "perm":
            send({"jsonrpc": "2.0", "id": "perm", "method": "session/request_permission",
                  "params": {"sessionId": sid,
                             "toolCall": {"title": "mcp__mini-harness__edit",
                                          "rawInput": {"path": "a"}},
                             "options": [
                                 {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                                 {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}})
            answer = json.loads(sys.stdin.readline())
            text = "chosen=" + answer["result"]["outcome"]["optionId"]
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid,
              "update": {"sessionUpdate": "agent_message_chunk",
                         "content": {"type": "text", "text": text}}}})
        ok({"stopReason": "end_turn", "usage": {"prompt_tokens": 100,
            "prompt_cache_hit_tokens": 80, "prompt_cache_miss_tokens": 20,
            "completion_tokens": 5}})
    else:
        send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "nope"}})
"#;

struct Fixture {
    dir: tempfile::TempDir,
    cmd: String,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock.py");
        std::fs::write(&script, MOCK).unwrap();
        std::fs::write(dir.path().join("README.md"), "# Fixture\n").unwrap();
        let cmd = format!("python3 -I {} {mode}", script.display());
        Self { dir, cmd }
    }

    fn guard(&self) -> WorkspaceGuard {
        WorkspaceGuard::new(self.dir.path().to_path_buf(), false).unwrap()
    }

    /// `Claude` allows four sessions per process, `Custom` one.
    async fn open(
        &self,
        backend: BackendPreset,
        primer: Option<&Primer>,
    ) -> (AcpSession, mpsc::UnboundedReceiver<HarnessEvent>) {
        let config = HarnessConfig {
            backend,
            custom_cmd: Some(self.cmd.clone()),
            cwd: self.dir.path().to_path_buf(),
            permission: PermissionMode::AutoRead,
            allow_agent_tools: false,
            allow_outside_workspace: false,
            show_thoughts: false,
            disable_mcp: true,
            model: None,
            reasoning: None,
            resume_session: None,
            persist_history: false,
            allowed_tools: None,
            account: None,
            role_fallback: None,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let session = AcpSession::connect_pooled(&config, self.guard(), tx, &[], None, primer)
            .await
            .unwrap();
        (session, rx)
    }
}

async fn echo(session: &AcpSession, rx: &mut mpsc::UnboundedReceiver<HarnessEvent>) -> String {
    session.prompt("task-text").await.unwrap();
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
            Ok(Some(HarnessEvent::AgentChunk(text))) => return text,
            Ok(Some(_)) => {}
            other => panic!("no agent chunk: {other:?}"),
        }
    }
}

fn pid_of(echoed: &str) -> &str {
    echoed.split_whitespace().next().unwrap()
}

#[tokio::test]
async fn warm_process_is_reused_and_shared_between_sessions() {
    let fx = Fixture::new("plain");
    let (mut first, mut rx1) = fx.open(BackendPreset::Claude, None).await;
    let one = echo(&first, &mut rx1).await;
    first.shutdown().await;

    // New task after the first ended: same process, new session.
    let (second, mut rx2) = fx.open(BackendPreset::Claude, None).await;
    // A parallel worker shares it too, with messages routed per session.
    let (third, mut rx3) = fx.open(BackendPreset::Claude, None).await;
    let (two, three) = tokio::join!(echo(&second, &mut rx2), echo(&third, &mut rx3));
    assert_eq!(pid_of(&one), pid_of(&two));
    assert_eq!(pid_of(&two), pid_of(&three));
    assert_ne!(second.session_id(), third.session_id());
    assert!(two.contains(second.session_id()) && !two.contains(third.session_id()));
    assert!(three.contains(third.session_id()));
    assert_eq!(second.usage_stats().total.cached_read, 80);
    assert_eq!(second.usage_stats().total.input, 20);

    // Dropping (cancel) frees the slot and keeps the process warm.
    drop(third);
    let (fourth, mut rx4) = fx.open(BackendPreset::Claude, None).await;
    assert_eq!(pid_of(&echo(&fourth, &mut rx4).await), pid_of(&one));
}

#[tokio::test]
async fn session_cap_of_one_spawns_a_second_process() {
    let fx = Fixture::new("capped");
    let (first, mut rx1) = fx.open(BackendPreset::Custom, None).await;
    let (mut second, mut rx2) = fx.open(BackendPreset::Custom, None).await;
    let one = echo(&first, &mut rx1).await;
    let two = echo(&second, &mut rx2).await;
    assert_ne!(pid_of(&one), pid_of(&two));

    second.shutdown().await;
    let (third, mut rx3) = fx.open(BackendPreset::Custom, None).await;
    assert_eq!(pid_of(&echo(&third, &mut rx3).await), pid_of(&two));
    assert!(!process_pool().is_empty());
}

#[tokio::test]
async fn parked_session_resumes_only_while_a_slot_is_free() {
    let fx = Fixture::new("park");
    let (mut first, mut rx1) = fx.open(BackendPreset::Custom, None).await;
    let one = echo(&first, &mut rx1).await;
    first.park();
    // The parked session holds no slot: a new task reuses the process.
    let (mut second, mut rx2) = fx.open(BackendPreset::Custom, None).await;
    assert_eq!(pid_of(&echo(&second, &mut rx2).await), pid_of(&one));
    second.park();
    assert!(first.unpark());
    assert!(echo(&first, &mut rx1).await.contains(first.session_id()));
    assert!(!second.unpark(), "cap of one is taken");
    second.shutdown().await;
    assert!(echo(&first, &mut rx1).await.contains(pid_of(&one)));
}

#[tokio::test]
async fn forks_from_a_primer_warmed_base_when_supported() {
    let fx = Fixture::new("fork");
    let primer = crate::primer::ensure(fx.dir.path(), false).unwrap();
    let (session, mut rx) = fx.open(BackendPreset::Claude, Some(&primer)).await;
    assert!(session.forked());
    let text = echo(&session, &mut rx).await;
    // The directive and primer live in the base conversation, not in the forked turn.
    assert!(text.contains("-f"));
    assert!(!text.contains("# Project primer"));
    assert!(!text.contains("[System Constraint]"));
}

#[tokio::test]
async fn fork_failure_falls_back_to_the_static_primer_prefix() {
    let fx = Fixture::new("forkerr");
    let primer = crate::primer::ensure(fx.dir.path(), false).unwrap();
    let before = usage::tracker().fork_fallbacks();
    let (session, mut rx) = fx.open(BackendPreset::Claude, Some(&primer)).await;
    assert!(!session.forked());
    assert!(usage::tracker().fork_fallbacks() > before);
    session.set_primer(crate::primer::prompt_block(&primer));
    let text = echo(&session, &mut rx).await;
    let body = text.split_once('\n').unwrap().1;
    let expected = format!(
        "{}{}\ntask-text",
        strict_tools_directive(Some(&[])),
        primer.text
    );
    assert_eq!(body, expected);

    // The failed capability is not retried on this process.
    let (again, _rx) = fx.open(BackendPreset::Claude, Some(&primer)).await;
    assert!(!again.forked());
}

#[tokio::test]
async fn subagent_runs_reuse_processes_and_report_turns_and_cache_hits() {
    let fx = Fixture::new("runner");
    let run = |prompt: &str, resume: Option<String>| {
        let args = SubagentArgs {
            cmd: Some(fx.cmd.clone()),
            prompt: prompt.to_string(),
            resume_session: resume,
            ..Default::default()
        };
        let guard = fx.guard();
        async move { run_subagent(&guard, args).await.unwrap() }
    };
    let field = |out: &str, key: &str| -> String {
        out.split(key)
            .nth(1)
            .unwrap()
            .split(|c: char| c.is_whitespace() || c == ']')
            .next()
            .unwrap()
            .to_string()
    };

    let first = run("alpha", None).await;
    let sid = field(&first, "session=");
    assert!(first.contains("worker_turns: 1"), "{first}");
    assert!(first.contains("cache hit 80%"), "{first}");
    let primer_at = first.find("# Project primer").expect("primer prepended");
    assert!(primer_at < first.find("alpha").unwrap());

    let other = run("beta", None).await;
    assert_eq!(field(&first, "pid="), field(&other, "pid="), "warm reuse");
    assert_ne!(sid, field(&other, "session="));

    // Custom commands resume by replay: new session on the warm process, turn count carried.
    let resumed = run("gamma", Some(sid.clone())).await;
    assert!(resumed.contains("worker_turns: 2"), "{resumed}");
    assert_eq!(field(&resumed, "pid="), field(&first, "pid="));
    let primer_at = resumed.find("# Project primer").unwrap();
    assert!(
        primer_at < resumed.find("alpha").unwrap(),
        "primer before replay"
    );

    let entry = usage::tracker().entry(&sid).unwrap();
    assert_eq!((entry.turns, entry.kind), (1, UsageKind::Subagent));
    let doc: Value = usage::tracker().to_json();
    assert!(doc["subagent_total"]["cache_read"].as_u64().unwrap() >= 240);
}

#[tokio::test]
async fn subagent_permission_prompts_reach_the_root_decider() {
    use crate::tools::subagent_broker::{
        ChannelEscalator, EscalationContext, EscalationDecision, EscalationKind,
        with_escalation_context,
    };
    let fx = Fixture::new("perm");
    let run = |prompt: &str| {
        let args = SubagentArgs {
            cmd: Some(fx.cmd.clone()),
            prompt: prompt.to_string(),
            timeout_ms: Some(20_000),
            ..Default::default()
        };
        let guard = fx.guard();
        async move { run_subagent(&guard, args).await.unwrap() }
    };
    // No decider: rejected at once instead of hanging.
    assert!(run("one").await.contains("chosen=no"));

    for (decision, expected) in [
        (EscalationDecision::Grant { grant: None }, "chosen=yes"),
        (EscalationDecision::deny("no"), "chosen=no"),
    ] {
        let (escalator, mut requests) = ChannelEscalator::new();
        let decider = tokio::spawn(async move {
            let (req, reply) = requests.recv().await.unwrap();
            let _ = reply.send(decision);
            req
        });
        let context = Some(EscalationContext::new(escalator, None));
        let out = with_escalation_context(context, run("two")).await;
        assert!(out.contains(expected), "{out}");
        let req = decider.await.unwrap();
        assert!(req.task_id > 0);
        assert!(matches!(req.kind, EscalationKind::Tool { ref title, .. }
            if title == "mcp__mini-harness__edit"));
    }
}

#[test]
fn web_tools_follow_the_project_policy_and_the_session_kind() {
    use crate::tools::Toolset;
    use harness_core::net_policy::{NetPolicy, PodmanPolicy};
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let env = vec![(
        MCP_EXTRA_TOOLS_ENV.to_string(),
        "web_search,web_fetch,browser".to_string(),
    )];
    let cli = HarnessConfig::default().with_toolset(Toolset::Cli);
    let ro = HarnessConfig::default().with_toolset(Toolset::ReadOnly);
    let offered = |config: &HarnessConfig, env: &[(String, String)]| {
        let mut tools = session_extra_tools(config, env, false);
        offer_web_tools(config, env, &mut tools, &guard);
        tools
    };

    // Policy off (the default): naming the tools does not enable them.
    assert!(offered(&cli, &env).is_empty());
    guard.scope().set_net_policy(NetPolicy::Ask);
    assert_eq!(offered(&cli, &[]), ["web_search", "web_fetch"]);
    assert!(offered(&ro, &[]).is_empty());
    guard.scope().set_podman_policy(PodmanPolicy::Ask);
    assert_eq!(
        offered(&ro, &env),
        ["scope_request", "web_search", "web_fetch", "browser"]
    );
    let mut plan = ro.clone();
    plan.permission = PermissionMode::Plan;
    assert_eq!(offered(&plan, &env), ["web_search", "web_fetch"]);
}

#[test]
fn scope_request_is_only_offered_to_sessions_that_can_act_and_escalate() {
    use crate::tools::Toolset;
    let env = |v: &str| vec![(MCP_EXTRA_TOOLS_ENV.to_string(), v.to_string())];
    let cli = HarnessConfig::default().with_toolset(Toolset::Cli);
    assert!(session_extra_tools(&cli, &[], false).is_empty());
    assert_eq!(session_extra_tools(&cli, &[], true), ["scope_request"]);
    let mut plan = cli.clone();
    plan.permission = PermissionMode::Plan;
    assert!(session_extra_tools(&plan, &[], true).is_empty());
    let ro = HarnessConfig::default().with_toolset(Toolset::ReadOnly);
    assert!(session_extra_tools(&ro, &env("scope_request"), true).is_empty());
    let review = HarnessConfig::default().with_toolset(Toolset::DesignReview);
    assert_eq!(
        session_extra_tools(&review, &env("design_review"), true),
        ["design_review"]
    );
}

struct PoolTestTgSink;

impl crate::tools::TgReplySink for PoolTestTgSink {
    fn send(&self, _text: String) -> crate::tools::TgReplyFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

#[test]
fn tg_reply_extra_tools_requires_sink_and_respects_mcp_flags() {
    use crate::tools::{TELEGRAM_REPLY_TOOL, Toolset};

    let env = vec![(
        MCP_EXTRA_TOOLS_ENV.to_string(),
        TELEGRAM_REPLY_TOOL.to_string(),
    )];
    let cli = HarnessConfig::default().with_toolset(Toolset::Cli);
    assert!(session_extra_tools(&cli, &env, false).is_empty());

    let mut tools = Vec::new();
    offer_tg_reply(&cli, &mut tools, false);
    assert!(tools.is_empty());
    offer_tg_reply(&cli, &mut tools, true);
    assert_eq!(tools, [TELEGRAM_REPLY_TOOL]);

    let mut no_mcp = cli.clone();
    no_mcp.disable_mcp = true;
    offer_tg_reply(&no_mcp, &mut tools, true);
    assert!(tools.is_empty());

    let empty = HarnessConfig::default().with_allowed_tools(Some(Vec::new()));
    offer_tg_reply(&empty, &mut tools, true);
    assert!(tools.is_empty());

    let mut design_tools = vec![DESIGN_REVIEW_TOOL];
    offer_tg_reply(&cli, &mut design_tools, true);
    assert_eq!(design_tools, [DESIGN_REVIEW_TOOL]);
}

#[tokio::test]
async fn tg_reply_session_exposes_tool_only_when_sink_is_scoped() {
    use crate::tools::{TELEGRAM_REPLY_TOOL, TgReplySink, Toolset, tg_reply::with_tg_reply};

    let fx = Fixture::new("plain");
    let config = HarnessConfig {
        backend: BackendPreset::Custom,
        custom_cmd: Some(fx.cmd.clone()),
        cwd: fx.dir.path().to_path_buf(),
        permission: PermissionMode::AutoRead,
        allow_agent_tools: false,
        allow_outside_workspace: false,
        show_thoughts: false,
        disable_mcp: false,
        model: None,
        reasoning: None,
        resume_session: None,
        persist_history: false,
        allowed_tools: Some(Toolset::Cli.harness_tools()),
        account: None,
        role_fallback: None,
    };

    // Without sink: telegram_reply is absent.
    let (tx_none, mut rx_none) = mpsc::unbounded_channel();
    let mut sess_none = with_tg_reply(
        None,
        AcpSession::connect_local(&config, fx.guard(), tx_none, false),
    )
    .await
    .unwrap();
    assert!(!sess_none.has_tg_reply());
    let echoed_none = echo(&sess_none, &mut rx_none).await;
    assert!(!echoed_none.contains(TELEGRAM_REPLY_TOOL), "{echoed_none}");
    sess_none.shutdown().await;

    // With sink: telegram_reply is present.
    let sink: Arc<dyn TgReplySink> = Arc::new(PoolTestTgSink);
    let (tx_some, mut rx_some) = mpsc::unbounded_channel();
    let mut sess_some = with_tg_reply(
        Some(sink),
        AcpSession::connect_local(&config, fx.guard(), tx_some, false),
    )
    .await
    .unwrap();
    assert!(sess_some.has_tg_reply());
    let echoed_some = echo(&sess_some, &mut rx_some).await;
    assert!(echoed_some.contains(TELEGRAM_REPLY_TOOL), "{echoed_some}");
    sess_some.shutdown().await;
}

#[tokio::test]
async fn bug_report_session_exposes_tool_only_when_sink_is_scoped() {
    use crate::tools::bug_report::{RecordingBugSink, with_bug_sink};
    use crate::tools::{BUG_REPORT_TOOL, BugSink, Toolset};

    let fx = Fixture::new("plain");
    let config = HarnessConfig {
        backend: BackendPreset::Custom,
        custom_cmd: Some(fx.cmd.clone()),
        cwd: fx.dir.path().to_path_buf(),
        permission: PermissionMode::Plan,
        allowed_tools: Some(Toolset::Cli.harness_tools()),
        persist_history: false,
        ..HarnessConfig::default()
    };
    let sink: Arc<dyn BugSink> = Arc::new(RecordingBugSink::default());
    for sink in [None, Some(sink)] {
        let expected = sink.is_some();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut session = with_bug_sink(
            sink,
            AcpSession::connect_local(&config, fx.guard(), tx, false),
        )
        .await
        .unwrap();
        assert_eq!(session.has_bug_report(), expected);
        let echoed = echo(&session, &mut rx).await;
        assert_eq!(echoed.contains(BUG_REPORT_TOOL), expected, "{echoed}");
        session.shutdown().await;
    }
}
