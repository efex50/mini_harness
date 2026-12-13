//! One ACP agent process that can host several sessions (C11/C12).
//!
//! The process owns the JSON-RPC connection; every session has its own [`CallbackHandler`]
//! (permissions, MCP bridge, event channel) and incoming messages are routed by `sessionId`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

use crate::acp::callbacks::{CallbackHandler, HarnessEvent};
use crate::acp::types;
use crate::rpc::{IncomingNotification, IncomingRequest, RpcClient};
use crate::tools::subagent_pool::{BoxFuture, Warm};

#[derive(Default)]
struct RouterState {
    routes: HashMap<String, Arc<CallbackHandler>>,
    /// Handler of the session currently being opened (its id may not be known yet).
    opening: Option<Arc<CallbackHandler>>,
    /// Closed sessions: late messages for them must not leak into another session.
    retired: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct SessionRouter {
    state: std::sync::Mutex<RouterState>,
}

impl SessionRouter {
    fn lock(&self) -> std::sync::MutexGuard<'_, RouterState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn begin_open(&self, handler: Arc<CallbackHandler>) {
        self.lock().opening = Some(handler);
    }

    pub(crate) fn end_open(&self) {
        self.lock().opening = None;
    }

    pub(crate) fn register(&self, session_id: &str, handler: Arc<CallbackHandler>) {
        let mut state = self.lock();
        state.retired.remove(session_id);
        state.routes.insert(session_id.to_string(), handler);
    }

    /// Removes the route, unless the id was meanwhile taken over by a newer session.
    pub(crate) fn unregister(&self, session_id: &str, handler: &Arc<CallbackHandler>) {
        let mut state = self.lock();
        if state
            .routes
            .get(session_id)
            .is_some_and(|h| Arc::ptr_eq(h, handler))
        {
            state.routes.remove(session_id);
            state.retired.insert(session_id.to_string());
        }
    }

    pub(crate) fn route(&self, params: &Value) -> Option<Arc<CallbackHandler>> {
        let state = self.lock();
        let sid = params.get("sessionId").and_then(Value::as_str);
        if let Some(sid) = sid {
            if let Some(h) = state.routes.get(sid) {
                return Some(Arc::clone(h));
            }
            if state.retired.contains(sid) {
                return None;
            }
        }
        if let Some(h) = &state.opening {
            return Some(Arc::clone(h));
        }
        (state.routes.len() == 1)
            .then(|| state.routes.values().next().cloned())
            .flatten()
    }
}

/// Routes ids to a session while it is being opened. Dropping it (also on abort) ends the
/// opening window and removes every provisional route that was not kept.
pub(crate) struct OpeningRoute {
    router: Arc<SessionRouter>,
    handler: Arc<CallbackHandler>,
    provisional: Option<String>,
}

impl OpeningRoute {
    pub(crate) fn begin(router: &Arc<SessionRouter>, handler: &Arc<CallbackHandler>) -> Self {
        router.begin_open(Arc::clone(handler));
        Self {
            router: Arc::clone(router),
            handler: Arc::clone(handler),
            provisional: None,
        }
    }

    /// Registers the id expected from `session/load`.
    pub(crate) fn expect(&mut self, session_id: String) {
        self.router.register(&session_id, Arc::clone(&self.handler));
        self.provisional = Some(session_id);
    }

    /// Keeps the route of the session that was actually opened.
    pub(crate) fn keep(mut self, session_id: &str) {
        self.router.register(session_id, Arc::clone(&self.handler));
        if self.provisional.as_deref() == Some(session_id) {
            self.provisional = None;
        }
    }
}

impl Drop for OpeningRoute {
    fn drop(&mut self) {
        if let Some(sid) = self.provisional.take() {
            self.router.unregister(&sid, &self.handler);
        }
        self.router.end_open();
    }
}

fn spawn_routed_dispatcher(
    router: Arc<SessionRouter>,
    mut req_rx: mpsc::UnboundedReceiver<IncomingRequest>,
    mut notif_rx: mpsc::UnboundedReceiver<IncomingNotification>,
) -> Vec<JoinHandle<()>> {
    let notif_router = Arc::clone(&router);
    let notif_task = tokio::spawn(async move {
        while let Some(notif) = notif_rx.recv().await {
            if let Some(handler) = notif_router.route(&notif.params) {
                handler.handle_notification(notif).await;
            }
        }
    });

    let req_task = tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            let handler = router.route(&req.params);
            tokio::spawn(async move {
                match handler {
                    Some(h) => h.handle_request(req).await,
                    None => {
                        let _ = req.responder.err(-32000, "unknown or closed session").await;
                    }
                }
            });
        }
    });

    vec![notif_task, req_task]
}

/// Applies the launch environment to `cmd`.
///
/// Unconfined launches inherit the parent environment, then drop `env_remove`, then add
/// `extra_env` and `plan.env_set`. A confined Codex launch (bug 007) clears the inherited
/// environment first and applies ONLY `plan.env_set` (the confinement allowlist), then
/// `plan.env_remove` as a final scrub; process-level `extra_env` is deliberately not forwarded
/// (MCP/session variables reach the adapter through the per-session MCP server env instead).
fn apply_launch_env(
    cmd: &mut Command,
    plan: &crate::accounts::LaunchPlan,
    extra_env: &[(String, String)],
    confined_codex: bool,
) {
    if confined_codex {
        cmd.env_clear();
        for (key, val) in &plan.env_set {
            cmd.env(key, val);
        }
        for key in &plan.env_remove {
            cmd.env_remove(key);
        }
        return;
    }
    for key in &plan.env_remove {
        cmd.env_remove(key);
    }
    for (key, val) in extra_env {
        cmd.env(key, val);
    }
    for (key, val) in &plan.env_set {
        cmd.env(key, val);
    }
}

pub struct AcpProcess {
    pub(crate) rpc: RpcClient,
    pub(crate) router: Arc<SessionRouter>,
    pub(crate) init_res: Value,
    pub(crate) agent_name: String,
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    pub(crate) stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// Stderr lines are forwarded as status events only until the first session is open.
    pub(crate) starting_up: Arc<AtomicBool>,
    /// Serializes `session/new` / `load` / `fork` so unknown ids route to the right session.
    pub(crate) open_lock: Mutex<()>,
    /// Primer-warmed base session for `session/fork`: `(primer hash, session id)` (C15).
    pub(crate) fork_base: Mutex<Option<(String, String)>>,
    pub(crate) fork_disabled: AtomicBool,
    child: Mutex<Option<Child>>,
    dispatchers: Vec<JoinHandle<()>>,
    extra_tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

impl AcpProcess {
    /// Spawns the agent and runs `initialize`. `confined_codex` clears the inherited
    /// environment and applies only the confined plan's allowlist (see [`apply_launch_env`]).
    pub(crate) async fn spawn(
        plan: crate::accounts::LaunchPlan,
        cwd: &std::path::Path,
        extra_env: &[(String, String)],
        allow_agent_tools: bool,
        confined_codex: bool,
        events: &mpsc::UnboundedSender<HarnessEvent>,
    ) -> Result<Arc<Self>> {
        let program = plan.label_program.clone();
        let args = plan.label_args.clone();
        let mut cmd = Command::new(&plan.program);
        cmd.args(&plan.args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_launch_env(&mut cmd, &plan, extra_env, confined_codex);

        let mut child = cmd.spawn().with_context(|| {
            if plan.program == program {
                format!("failed to spawn ACP agent `{program}`")
            } else {
                format!(
                    "failed to spawn ACP agent `{program}` (via `{}`)",
                    plan.program
                )
            }
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("failed to open child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("failed to open child stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("failed to open child stderr"))?;

        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(32)));
        let stderr_tail_clone = Arc::clone(&stderr_tail);
        let starting_up = Arc::new(AtomicBool::new(true));
        let starting_up_clone = Arc::clone(&starting_up);
        let startup_events = events.downgrade();
        let prog_tag = program.clone();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
                let line = match lines.next_line().await {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!(program = %prog_tag, "agent stderr read failed: {err}");
                        break;
                    }
                };
                if starting_up_clone.load(Ordering::Relaxed)
                    && !line.trim().is_empty()
                    && let Some(tx) = startup_events.upgrade()
                {
                    let _ = tx.send(HarnessEvent::Status(format!(
                        "[{prog_tag}] {}",
                        line.trim()
                    )));
                }
                let mut tail = stderr_tail_clone.lock().await;
                if tail.len() >= 32 {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        });

        let (rpc, req_rx, notif_rx) = RpcClient::spawn(stdout, stdin);
        let router = Arc::new(SessionRouter::default());
        let dispatchers = spawn_routed_dispatcher(Arc::clone(&router), req_rx, notif_rx);

        let timeout_dur = super::startup_timeout(&program);
        let init = tokio::time::timeout(
            timeout_dur,
            rpc.request(
                "initialize",
                types::initialize_params_for(allow_agent_tools),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "timed out after {}s waiting for ACP initialize",
                timeout_dur.as_secs()
            ))
        });
        let init_res = match init {
            Ok(v) => v,
            Err(err) => {
                let _ = child.kill().await;
                for task in dispatchers {
                    task.abort();
                }
                return Err(super::format_startup_error(&program, &args, err, &stderr_tail).await);
            }
        };

        let agent_name = init_res
            .get("agentInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("acp-agent")
            .to_string();

        Ok(Arc::new(Self {
            rpc,
            router,
            init_res,
            agent_name,
            program,
            args,
            stderr_tail,
            starting_up,
            open_lock: Mutex::new(()),
            fork_base: Mutex::new(None),
            fork_disabled: AtomicBool::new(false),
            child: Mutex::new(Some(child)),
            dispatchers,
            extra_tasks: std::sync::Mutex::new(vec![stderr_task]),
        }))
    }

    /// Ties a task (e.g. the fork base session's MCP bridge) to the process lifetime.
    pub(crate) fn adopt_tasks(&self, tasks: impl IntoIterator<Item = JoinHandle<()>>) {
        self.extra_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(tasks);
    }

    pub(crate) fn can_fork(&self) -> bool {
        types::agent_supports_fork_session(&self.init_res)
            && !self.fork_disabled.load(Ordering::SeqCst)
    }

    pub async fn terminate(&self) {
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.abort_tasks();
        self.rpc.close();
    }

    fn abort_tasks(&self) {
        for task in &self.dispatchers {
            task.abort();
        }
        for task in self
            .extra_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            task.abort();
        }
    }
}

impl Warm for AcpProcess {
    fn is_alive(&self) -> bool {
        // Finished dispatchers mean EOF from the child, or a torn-down tokio runtime.
        !self.dispatchers.iter().any(JoinHandle::is_finished)
    }

    fn kill(self: Arc<Self>) -> BoxFuture {
        Box::pin(async move { self.terminate().await })
    }
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        // The child itself is `kill_on_drop`.
        self.abort_tasks();
    }
}

#[cfg(test)]
mod launch_env_tests {
    use super::*;
    use std::ffi::OsStr;

    fn plan() -> crate::accounts::LaunchPlan {
        crate::accounts::LaunchPlan {
            program: "bwrap".into(),
            args: vec![],
            label_program: "codex-acp".into(),
            label_args: vec![],
            env_set: vec![("HOME".into(), "/home/u".into())],
            env_remove: vec!["OPENAI_API_KEY"],
        }
    }

    fn envs(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[test]
    fn confined_codex_clears_inherited_env_and_ignores_extra_env() {
        let mut cmd = Command::new("bwrap");
        cmd.env("LEAK", "1");
        let extra = vec![("EXTRA".to_string(), "x".to_string())];
        let mut plan = plan();
        plan.env_set.push(("OPENAI_API_KEY".into(), "dummy".into()));
        apply_launch_env(&mut cmd, &plan, &extra, true);
        let envs = envs(&cmd);
        assert!(!envs.iter().any(|(k, _)| k == "LEAK" || k == "EXTRA"));
        assert!(envs.contains(&("HOME".into(), Some("/home/u".into()))));
        // After env_clear, Rust can drop a scrubbed key from get_envs entirely.
        assert!(
            !envs
                .iter()
                .any(|(k, v)| k == "OPENAI_API_KEY" && v.is_some())
        );
        assert!(cmd.as_std().get_program() == OsStr::new("bwrap"));
    }

    #[test]
    fn unconfined_launch_keeps_extra_env_and_inherited_vars() {
        let mut cmd = Command::new("agent");
        cmd.env("KEEP", "1");
        let extra = vec![("EXTRA".to_string(), "x".to_string())];
        apply_launch_env(&mut cmd, &plan(), &extra, false);
        let envs = envs(&cmd);
        assert!(envs.contains(&("KEEP".into(), Some("1".into()))));
        assert!(envs.contains(&("EXTRA".into(), Some("x".into()))));
        assert!(envs.contains(&("HOME".into(), Some("/home/u".into()))));
    }
}
