//! One prompt, one fresh ACP session, with an ordered fallback chain (shared by `advise` and the
//! design loop).
//!
//! Every attempt is a private process with no history, no built-in agent tools and no
//! interactive approvals. Drop the future to abort a run.

use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::accounts::{self, AccountStore};
use crate::acp::callbacks::{HarnessEvent, PermissionDecision};
use crate::acp::{AcpSession, TokenUsage};
use crate::config::{BackendPreset, HarnessConfig, PermissionMode};
use crate::settings::TargetSpec;
use crate::tools::design::{DesignCapture, DesignTool};
use crate::tools::subagent::{DEPTH_ENV, current_depth_from_env};
use crate::tools::{MCP_EXTRA_TOOLS_ENV, Toolset, WorkspaceGuard};

/// Quiet period after which the events of a finished turn are considered delivered.
const SETTLE: Duration = Duration::from_millis(50);

/// Structured output expected from the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSpec {
    pub tool: DesignTool,
    pub call_id: String,
}

#[derive(Debug, Clone)]
pub struct OneshotRequest {
    pub prompt: String,
    /// Tried in order until one answers.
    pub targets: Vec<TargetSpec>,
    pub reasoning: Option<String>,
    /// Limit of one attempt, including session start-up and the output retry.
    pub timeout: Option<Duration>,
    /// `None` mounts no tools at all.
    pub toolset: Option<Toolset>,
    pub plan_mode: bool,
    /// Offered as an MCP tool when `toolset` is set; a final fenced block of the same name is
    /// accepted either way.
    pub capture: Option<CaptureSpec>,
    /// Extra ACP content blocks of the first turn (images, audio, resources).
    pub attachments: Vec<Value>,
    /// Allow the backend's built-in agent tools besides the harness MCP tools.
    pub allow_agent_tools: bool,
}

impl OneshotRequest {
    /// Tool-less, plan-mode request.
    pub fn new(prompt: impl Into<String>, targets: Vec<TargetSpec>) -> Self {
        Self {
            prompt: prompt.into(),
            targets,
            reasoning: None,
            timeout: None,
            toolset: None,
            plan_mode: true,
            capture: None,
            attachments: Vec::new(),
            allow_agent_tools: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Timeout,
    /// The backend could not be started or the requested model not selected.
    Unavailable,
    BackendCrash,
    Quota,
    EmptyResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptFailure {
    pub target: String,
    pub kind: FailureKind,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct OneshotOutput {
    pub text: String,
    /// The validated structured output, when `capture` was requested and satisfied.
    pub payload: Option<Value>,
    /// Why there is no `payload` after one retry.
    pub invalid_output: Option<String>,
    /// Label of the target that answered.
    pub effective_target: String,
    pub stop_reason: String,
    pub usage: TokenUsage,
    pub cost_usd: Option<f64>,
    /// Account the answering attempt ran under, when accounts are in use.
    pub account: Option<String>,
    /// Earlier targets of the chain that failed.
    pub failures: Vec<AttemptFailure>,
}

/// Every target failed.
#[derive(Debug, Clone)]
pub struct OneshotError {
    pub failures: Vec<AttemptFailure>,
}

impl std::fmt::Display for OneshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.failures.is_empty() {
            return f.write_str("no target to run");
        }
        let list: Vec<String> = self
            .failures
            .iter()
            .map(|a| format!("{}: {}", a.target, a.detail))
            .collect();
        write!(f, "all targets failed ({})", list.join("; "))
    }
}

impl std::error::Error for OneshotError {}

pub async fn run(
    guard: &WorkspaceGuard,
    request: &OneshotRequest,
) -> Result<OneshotOutput, OneshotError> {
    run_with_events(guard, request, &mut |_| {}).await
}

/// Like [`run`], showing every session event to `observer` (permission prompts are always
/// rejected; each fallback is announced as a `Status` event).
pub async fn run_with_events(
    guard: &WorkspaceGuard,
    request: &OneshotRequest,
    observer: &mut (dyn FnMut(&HarnessEvent) + Send),
) -> Result<OneshotOutput, OneshotError> {
    let mut failures = Vec::new();
    for (index, target) in request.targets.iter().enumerate() {
        // A pinned account is used as is; otherwise accounts rotate on quota errors.
        let rotating = target.account.is_none();
        let mut excluded: Vec<String> = Vec::new();
        if rotating {
            refresh_quota_once(target.backend).await;
        }
        loop {
            let account = match &target.account {
                Some(pinned) => Some(pinned.clone()),
                None => match pick_account(target.backend, &excluded) {
                    Ok(account) => account,
                    Err(err) => {
                        if excluded.is_empty() {
                            let (kind, detail) = classify(&err, FailureKind::Unavailable);
                            failures.push(AttemptFailure {
                                target: target.label(),
                                kind,
                                detail,
                            });
                        }
                        break;
                    }
                },
            };
            let label = labeled(target, account.as_deref());
            match attempt(guard, request, target, account.clone(), observer).await {
                Ok(mut output) => {
                    output.failures = failures;
                    return Ok(output);
                }
                Err((kind, detail)) => {
                    if rotating
                        && kind == FailureKind::Quota
                        && let Some(name) = account
                    {
                        excluded.push(name);
                        observer(&HarnessEvent::Status(format!(
                            "{label} hit a quota ({detail}); trying another account"
                        )));
                        failures.push(AttemptFailure {
                            target: label,
                            kind,
                            detail,
                        });
                        continue;
                    }
                    if index + 1 < request.targets.len() {
                        observer(&HarnessEvent::Status(format!(
                            "{label} failed ({detail}); falling back to the next target"
                        )));
                    }
                    failures.push(AttemptFailure {
                        target: label,
                        kind,
                        detail,
                    });
                    break;
                }
            }
        }
    }
    Err(OneshotError { failures })
}

/// Label of `target` running under `account` (`None` for the default account).
fn labeled(target: &TargetSpec, account: Option<&str>) -> String {
    let mut target = target.clone();
    target.account = account.map(str::to_string);
    target.label()
}

/// Refreshes stale quota snapshots once before account selection when `HighestQuota` is active.
async fn refresh_quota_once(backend: BackendPreset) {
    let Some(family) = accounts::AccountBackend::from_preset(backend) else {
        return;
    };
    if crate::settings::load_settings().account_strategy != accounts::AccountStrategy::HighestQuota
    {
        return;
    }
    let Ok(store) = AccountStore::open_default() else {
        return;
    };
    let max_age = match family {
        accounts::AccountBackend::Claude => std::time::Duration::from_secs(120),
        accounts::AccountBackend::Agy => std::time::Duration::from_secs(300),
    };
    accounts::refresh_quota_cache(&store, family, max_age).await;
}

/// Next account for `backend` outside `excluded`; `None` when accounts do not apply.
fn pick_account(backend: BackendPreset, excluded: &[String]) -> anyhow::Result<Option<String>> {
    if accounts::AccountBackend::from_preset(backend).is_none() {
        return Ok(None);
    }
    let Ok(store) = AccountStore::open_default() else {
        return Ok(None);
    };
    let strategy = crate::settings::load_settings().account_strategy;
    let selection = accounts::select(&store, backend, None, None, strategy, excluded)?;
    Ok(selection.account.map(|account| account.name))
}

fn classify(err: &anyhow::Error, otherwise: FailureKind) -> (FailureKind, String) {
    let detail = format!("{err:#}");
    let quota = accounts::is_quota_error(&detail);
    (if quota { FailureKind::Quota } else { otherwise }, detail)
}

fn observe(
    event: HarnessEvent,
    text: &mut String,
    observer: &mut (dyn FnMut(&HarnessEvent) + Send),
) {
    observer(&event);
    match event {
        HarnessEvent::AgentChunk(chunk) => text.push_str(&chunk),
        HarnessEvent::PermissionPrompt(pending) => {
            let _ = pending.reply.send(PermissionDecision::Reject);
        }
        _ => {}
    }
}

/// Sends one prompt and collects its text; the stop reason is returned.
async fn turn(
    session: &AcpSession,
    prompt: &str,
    blocks: Vec<Value>,
    events: &mut mpsc::UnboundedReceiver<HarnessEvent>,
    deadline: Option<Instant>,
    text: &mut String,
    observer: &mut (dyn FnMut(&HarnessEvent) + Send),
) -> Result<String, (FailureKind, String)> {
    let expired = async {
        match deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    let reply = session.prompt_with_blocks(prompt, blocks);
    tokio::pin!(expired, reply);
    let mut open = true;
    let result = loop {
        tokio::select! {
            result = &mut reply => break result,
            event = events.recv(), if open => match event {
                Some(event) => observe(event, text, observer),
                None => open = false,
            },
            _ = &mut expired => {
                let _ = session.cancel().await;
                return Err((FailureKind::Timeout, "timed out".to_string()));
            }
        }
    };
    while let Ok(Some(event)) = tokio::time::timeout(SETTLE, events.recv()).await {
        observe(event, text, observer);
    }
    result.map_err(|e| classify(&e, FailureKind::BackendCrash))
}

async fn attempt(
    guard: &WorkspaceGuard,
    request: &OneshotRequest,
    target: &TargetSpec,
    account: Option<String>,
    observer: &mut (dyn FnMut(&HarnessEvent) + Send),
) -> Result<OneshotOutput, (FailureKind, String)> {
    let deadline = request.timeout.map(|t| Instant::now() + t);
    let config = HarnessConfig {
        backend: target.backend,
        custom_cmd: target.custom_cmd.clone(),
        cwd: guard.root().to_path_buf(),
        permission: if request.plan_mode {
            PermissionMode::Plan
        } else {
            PermissionMode::AutoRead
        },
        allow_agent_tools: request.allow_agent_tools,
        allow_outside_workspace: guard.allow_outside(),
        show_thoughts: false,
        disable_mcp: request.toolset.is_none(),
        model: target.model.clone(),
        reasoning: request.reasoning.clone(),
        resume_session: None,
        persist_history: false,
        allowed_tools: Some(
            request
                .toolset
                .map(Toolset::harness_tools)
                .unwrap_or_default(),
        ),
        account,
        role_fallback: None,
    };
    let capture = request
        .capture
        .as_ref()
        .map(|c| DesignCapture::new(c.tool, c.call_id.clone()));
    let mut env = vec![(
        DEPTH_ENV.to_string(),
        (current_depth_from_env() + 1).to_string(),
    )];
    if let Some(capture) = &capture {
        env.push((
            MCP_EXTRA_TOOLS_ENV.to_string(),
            capture.tool().name().to_string(),
        ));
    }

    let (events_tx, mut events) = mpsc::unbounded_channel();
    let connect =
        AcpSession::connect_local_with_env(&config, guard.clone(), events_tx, false, &env);
    let connected = match deadline {
        Some(at) => tokio::time::timeout_at(at, connect)
            .await
            .map_err(|_| (FailureKind::Timeout, "timed out while starting".to_string()))?,
        None => connect.await,
    };
    let mut session = connected.map_err(|e| classify(&e, FailureKind::Unavailable))?;
    if target.model.is_some()
        && let Some(err) = session.model_selection_error().map(str::to_string)
    {
        session.shutdown().await;
        return Err((FailureKind::Unavailable, err));
    }
    session.set_design_capture(capture.clone());

    let result = converse(
        &session,
        &request.prompt,
        request.attachments.clone(),
        capture.as_deref(),
        &mut events,
        deadline,
        observer,
    )
    .await;
    let session_account = session.account().map(str::to_string);
    let stats = session.usage_stats();
    session.shutdown().await;
    let (text, stop_reason, invalid_output) = result?;

    let payload = capture.as_ref().and_then(|c| c.payload());
    if payload.is_none() && text.trim().is_empty() {
        return Err((
            FailureKind::EmptyResponse,
            "returned an empty response".to_string(),
        ));
    }
    Ok(OneshotOutput {
        text,
        payload,
        invalid_output,
        effective_target: labeled(target, session_account.as_deref()),
        stop_reason,
        usage: stats.total,
        cost_usd: stats.cost_usd,
        account: session_account,
        failures: Vec::new(),
    })
}

/// The turn, plus one retry when the expected structured output is missing or invalid.
async fn converse(
    session: &AcpSession,
    prompt: &str,
    blocks: Vec<Value>,
    capture: Option<&DesignCapture>,
    events: &mut mpsc::UnboundedReceiver<HarnessEvent>,
    deadline: Option<Instant>,
    observer: &mut (dyn FnMut(&HarnessEvent) + Send),
) -> Result<(String, String, Option<String>), (FailureKind, String)> {
    let mut text = String::new();
    let mut stop = turn(
        session, prompt, blocks, events, deadline, &mut text, observer,
    )
    .await?;
    let Some(capture) = capture else {
        return Ok((text, stop, None));
    };
    let check = |text: &str| match capture.payload() {
        Some(_) => Ok(()),
        None => capture.submit_fenced(text),
    };
    let Err(problem) = check(&text) else {
        return Ok((text, stop, None));
    };
    let tool = capture.tool().name();
    let retry = format!(
        "Your reply did not contain a valid {tool}: {problem}\nCall the `{tool}` tool exactly once (call_id `{}`), or end your reply with a ```{tool} fenced block holding the JSON.",
        capture.call_id()
    );
    text.clear();
    stop = turn(
        session,
        &retry,
        Vec::new(),
        events,
        deadline,
        &mut text,
        observer,
    )
    .await?;
    let invalid = check(&text).err();
    Ok((text, stop, invalid))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::settings::CustomBackendSpec;
    use std::collections::BTreeMap;

    /// Minimal ACP agent replying `$REPLY` to every prompt.
    const AGENT: &str = r#"
while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case $line in
    *'"initialize"'*) r='{"protocolVersion":1}' ;;
    *'"session/new"'*) r='{"sessionId":"s1"}' ;;
    *'"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$REPLY_TEXT"
      r='{"stopReason":"end_turn"}' ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
"#;

    fn target(dir: &std::path::Path, reply: &str) -> TargetSpec {
        let script = dir.join("agent.sh");
        std::fs::write(&script, AGENT).unwrap();
        let spec = CustomBackendSpec {
            cmd: "env".into(),
            args: vec![
                format!("REPLY_TEXT={reply}"),
                "sh".into(),
                script.to_string_lossy().into_owned(),
            ],
        };
        let map = BTreeMap::from([("mock".to_string(), spec)]);
        crate::settings::parse_target_spec("custom:mock", &map).unwrap()
    }

    #[test]
    fn new_defaults_allow_agent_tools_to_false() {
        let request = OneshotRequest::new("hi", Vec::new());
        assert!(!request.allow_agent_tools);
    }

    #[tokio::test]
    async fn falls_back_and_reports_the_effective_target() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let mut broken = target(dir.path(), "unused");
        broken.custom_cmd = Some("/nonexistent/acp-binary".into());
        let mut request = OneshotRequest::new("hi", vec![broken, target(dir.path(), "hello")]);
        request.timeout = Some(Duration::from_secs(20));
        let out = run(&guard, &request).await.unwrap();
        assert_eq!(out.text, "hello");
        assert_eq!(out.effective_target, "custom:mock/default");
        assert_eq!(out.failures.len(), 1);
        assert_eq!(out.failures[0].kind, FailureKind::Unavailable);
        assert!(out.payload.is_none() && out.invalid_output.is_none());
    }

    #[tokio::test]
    async fn invalid_structured_output_is_reported_after_one_retry() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let mut request = OneshotRequest::new("review", vec![target(dir.path(), "<ok>")]);
        request.capture = Some(CaptureSpec {
            tool: DesignTool::Review,
            call_id: "c1".into(),
        });
        request.timeout = Some(Duration::from_secs(20));
        let out = run(&guard, &request).await.unwrap();
        assert!(out.payload.is_none());
        assert!(out.invalid_output.unwrap().contains("design_review"));
    }
}
