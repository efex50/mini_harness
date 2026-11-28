pub mod callbacks;
pub mod types;

pub use types::{TokenUsage, UsageStats};

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::task::JoinHandle;

use crate::acp::callbacks::{
    CallbackHandler, HarnessEvent, spawn_dispatcher, spawn_local_mcp_bridge,
};
use crate::acp::types::{SessionModels, SessionModes};
use crate::config::{BackendPreset, HarnessConfig, PermissionMode};
use crate::history::{HistoryEntry, HistoryStore};
use crate::rpc::RpcClient;
use crate::tools::{HARNESS_MCP_SERVER_NAME, RemoteSubagentTarget, WorkspaceGuard};

pub const STRICT_TOOLS_DIRECTIVE: &str = "[System Constraint] All built-in agent tools are DISABLED and will be rejected by the host harness. You MUST exclusively use the `mini-harness` MCP tools (`ls`, `read`, `edit`, `shell`, `search`, `subagent`) for all filesystem, search, command, and subagent delegation operations. Do not invoke any built-in tools.\n\n";

/// Prepended to every user turn while in plan mode (kept constant for prompt caching).
pub const PLAN_MODE_DIRECTIVE: &str = "[Plan mode] Investigate with read-only tools and reply with a concrete step-by-step implementation plan. Do not modify files or run commands.\n\n";
/// Prepended once on the first turn after leaving plan mode.
pub const PLAN_MODE_ENDED_NOTE: &str = "[Plan mode ended] You may now execute the plan.\n\n";

/// Prompt prefix for a plan-mode transition: directive while planning, one-time note on exit.
pub fn plan_prompt_prefix(was_plan: bool, now_plan: bool) -> &'static str {
    if now_plan {
        PLAN_MODE_DIRECTIVE
    } else if was_plan {
        PLAN_MODE_ENDED_NOTE
    } else {
        ""
    }
}

/// Picks the native ACP mode id to switch to when entering/leaving plan mode, if supported.
pub fn native_mode_target(
    modes: &SessionModes,
    entering: bool,
    saved_prev: Option<&str>,
) -> Option<String> {
    if entering {
        (modes.has("plan") && modes.current.as_deref() != Some("plan")).then(|| "plan".to_string())
    } else if modes.current.as_deref() != Some("plan") {
        None
    } else {
        saved_prev
            .filter(|id| *id != "plan" && modes.has(id))
            .or_else(|| modes.has("default").then_some("default"))
            .map(ToString::to_string)
    }
}

pub struct AcpSession {
    rpc: RpcClient,
    session_id: String,
    agent_name: String,
    backend: BackendPreset,
    permission_mode: Arc<RwLock<PermissionMode>>,
    models: Arc<RwLock<SessionModels>>,
    allow_agent_tools: bool,
    first_turn: AtomicBool,
    child: Option<Child>,
    tasks: Vec<JoinHandle<()>>,
    history: HistoryStore,
    persist_history: bool,
    turn_assistant_buf: Arc<Mutex<String>>,
    restored_entries: Vec<HistoryEntry>,
    resumed_mode: Option<&'static str>,
    pending_replay_context: Mutex<Option<String>>,
    model_selection_error: Option<String>,
    reasoning_selection_error: Option<String>,
    remote_workspace: Option<String>,
    events: mpsc::UnboundedSender<HarnessEvent>,
    was_plan: AtomicBool,
    advisor_runtime: Option<Arc<crate::tools::AdvisorRuntime>>,
    modes: std::sync::Mutex<SessionModes>,
    mode_before_plan: std::sync::Mutex<Option<String>>,
    usage: Arc<std::sync::Mutex<UsageStats>>,
}

impl AcpSession {
    pub async fn connect_local(
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
    ) -> Result<Self> {
        Self::connect_local_with_env(config, guard, events, interactive, &[]).await
    }

    pub async fn connect_local_with_env(
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
        extra_env: &[(String, String)],
    ) -> Result<Self> {
        Self::connect_local_with_advisor(config, guard, events, interactive, extra_env, None).await
    }

    pub async fn connect_local_with_advisor(
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
        extra_env: &[(String, String)],
        advisor: Option<crate::fleet::proto::AdvisorPolicy>,
    ) -> Result<Self> {
        let (program, args) = config.resolve_agent_command()?;

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .current_dir(guard.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, val) in extra_env {
            cmd.env(key, val);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ACP agent `{program}`"))?;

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
        let startup_events = events.clone();
        let prog_tag = program.clone();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if starting_up_clone.load(Ordering::Relaxed) && !line.trim().is_empty() {
                    let _ = startup_events.send(HarnessEvent::Status(format!(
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
        let permission_mode = Arc::new(RwLock::new(config.permission));
        let models = Arc::new(RwLock::new(SessionModels::default()));
        let history = HistoryStore::default_store();
        let turn_assistant_buf = Arc::new(Mutex::new(String::new()));
        let active_sid = Arc::new(RwLock::new(String::new()));
        let usage = Arc::new(std::sync::Mutex::new(UsageStats::default()));
        let history_recorder = if config.persist_history {
            Some((history.clone(), Arc::clone(&active_sid)))
        } else {
            None
        };
        let subagent_depth = extra_env
            .iter()
            .find(|(k, _)| k == crate::tools::subagent::DEPTH_ENV)
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .or_else(|| {
                std::env::var(crate::tools::subagent::DEPTH_ENV)
                    .ok()
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        let handler = Arc::new(
            CallbackHandler::new(
                guard.clone(),
                Arc::clone(&permission_mode),
                Arc::clone(&models),
                config.allow_agent_tools,
                events.clone(),
                interactive,
                Arc::clone(&turn_assistant_buf),
                history_recorder,
                subagent_depth,
            )
            .with_advisor_policy(advisor)
            .with_usage_stats(Arc::clone(&usage)),
        );
        let mut tasks = spawn_dispatcher(Arc::clone(&handler), req_rx, notif_rx);
        tasks.push(stderr_task);

        let timeout_dur = startup_timeout(&program);
        let init_res = match tokio::time::timeout(
            timeout_dur,
            rpc.request(
                "initialize",
                types::initialize_params_for(config.allow_agent_tools),
            ),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                let _ = child.kill().await;
                return Err(format_startup_error(&program, &args, err, &stderr_tail).await);
            }
            Err(_) => {
                let _ = child.kill().await;
                let err = anyhow!(
                    "timed out after {}s waiting for ACP initialize",
                    timeout_dur.as_secs()
                );
                return Err(format_startup_error(&program, &args, err, &stderr_tail).await);
            }
        };

        let agent_name = init_res
            .get("agentInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("acp-agent")
            .to_string();

        let mut mcp_servers = Vec::new();
        if !config.disable_mcp {
            let exe = std::env::current_exe()
                .context("failed to resolve current mini_harness executable")?;
            let exe_str = exe.to_string_lossy().into_owned();
            let (bridge_addr, bridge_task) = spawn_local_mcp_bridge(Arc::clone(&handler)).await?;
            tasks.push(bridge_task);
            let mcp_args = vec![
                "mcp-proxy".to_string(),
                "--connect".to_string(),
                bridge_addr,
            ];
            let mut mcp_server =
                types::mcp_server_stdio(HARNESS_MCP_SERVER_NAME, &exe_str, mcp_args);
            if !extra_env.is_empty()
                && let Some(obj) = mcp_server.as_object_mut()
            {
                let env_arr: Vec<Value> = extra_env
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                obj.insert("env".to_string(), Value::Array(env_arr));
            }
            mcp_servers.push(mcp_server);
        }

        if config.resume_session.is_some() {
            handler.set_suppress_replay(true);
        }

        let cwd_str = guard.root().to_string_lossy().into_owned();
        let session_meta = session_meta_for(config.backend, config.allow_agent_tools);
        let opened = match tokio::time::timeout(
            timeout_dur,
            open_or_resume_session(
                &rpc,
                &history,
                config.resume_session.as_deref(),
                &init_res,
                &cwd_str,
                mcp_servers,
                session_meta,
            ),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                let _ = child.kill().await;
                return Err(format_startup_error(&program, &args, err, &stderr_tail).await);
            }
            Err(_) => {
                let _ = child.kill().await;
                let err = anyhow!(
                    "timed out after {}s waiting for ACP session/new",
                    timeout_dur.as_secs()
                );
                return Err(format_startup_error(&program, &args, err, &stderr_tail).await);
            }
        };
        if config.resume_session.is_some() {
            if opened.resumed_mode == Some("native session/load") {
                tokio::task::yield_now().await;
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            handler.set_suppress_replay(false);
        }
        starting_up.store(false, Ordering::Relaxed);

        *active_sid.write().await = opened.session_id.clone();
        let parsed_models = merge_backend_models(
            types::parse_session_models(&opened.sess_res),
            config.backend,
        );
        *models.write().await = parsed_models;

        let mut session = Self {
            rpc,
            session_id: opened.session_id,
            agent_name,
            backend: config.backend,
            permission_mode,
            models,
            allow_agent_tools: config.allow_agent_tools,
            first_turn: AtomicBool::new(true),
            child: Some(child),
            tasks,
            history,
            persist_history: config.persist_history,
            turn_assistant_buf,
            restored_entries: opened.restored_entries,
            resumed_mode: opened.resumed_mode,
            pending_replay_context: Mutex::new(opened.pending_replay),
            model_selection_error: None,
            reasoning_selection_error: None,
            remote_workspace: None,
            events: events.clone(),
            was_plan: AtomicBool::new(false),
            advisor_runtime: handler.advisor_runtime(),
            modes: std::sync::Mutex::new(types::parse_session_modes(&opened.sess_res)),
            mode_before_plan: std::sync::Mutex::new(None),
            usage,
        };

        apply_requested_model(&mut session, config.model.as_deref(), &events).await;
        apply_requested_reasoning(&mut session, config.reasoning.as_deref(), &events).await;

        if config.persist_history {
            let current_model = session.models.read().await.current_model.clone();
            let _ = session.history.init_session(
                &session.session_id,
                &config.backend.to_string(),
                &session.agent_name,
                guard.root(),
                current_model.as_deref(),
            );
        }

        Ok(session)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_remote(
        server_addr: &str,
        token: Option<String>,
        backend_override: Option<BackendPreset>,
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
    ) -> Result<Self> {
        Self::connect_remote_with_depth(
            server_addr,
            token,
            backend_override,
            config,
            guard,
            events,
            interactive,
            0,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_remote_with_tls(
        server_addr: &str,
        token: Option<String>,
        tls: Option<crate::tls::TlsClientOptions>,
        backend_override: Option<BackendPreset>,
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
    ) -> Result<Self> {
        let target = RemoteSubagentTarget {
            server_addr: server_addr.to_string(),
            token,
            fleet: None,
            tls,
            advisor: None,
        };
        Self::connect_remote_target(
            &target,
            backend_override,
            config,
            guard,
            events,
            interactive,
            0,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_remote_with_depth(
        server_addr: &str,
        token: Option<String>,
        backend_override: Option<BackendPreset>,
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
        subagent_depth: usize,
    ) -> Result<Self> {
        let target = RemoteSubagentTarget {
            server_addr: server_addr.to_string(),
            token,
            fleet: None,
            tls: None,
            advisor: None,
        };
        Self::connect_remote_target(
            &target,
            backend_override,
            config,
            guard,
            events,
            interactive,
            subagent_depth,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_remote_target(
        target: &RemoteSubagentTarget,
        backend_override: Option<BackendPreset>,
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
        subagent_depth: usize,
    ) -> Result<Self> {
        let transport = crate::tls::connect_stream(&target.server_addr, target.tls.as_ref())
            .await
            .with_context(|| {
                format!(
                    "failed to connect to remote server `{}`",
                    target.server_addr
                )
            })?;
        let (reader, mut writer) = tokio::io::split(transport);

        let client_cwd = guard.root().to_string_lossy().into_owned();
        let mut hello = json!({
            "type": "hello",
            "token": &target.token,
            "backend": backend_override,
            "cwd": &client_cwd,
        });
        if let Some(ref ft) = target.fleet
            && let Some(obj) = hello.as_object_mut()
        {
            obj.insert("fleet_task".to_string(), json!(ft.task_id));
            obj.insert("ticket".to_string(), json!(ft.ticket));
        }
        let mut hello_line = serde_json::to_string(&hello)?;
        hello_line.push('\n');
        writer.write_all(hello_line.as_bytes()).await?;
        writer.flush().await?;

        let mut buf_reader = BufReader::new(reader);
        let mut welcome_line = String::new();
        let n = buf_reader.read_line(&mut welcome_line).await?;
        if n == 0 {
            return Err(anyhow!("remote server closed connection during handshake"));
        }
        let welcome: Value = serde_json::from_str(welcome_line.trim())
            .context("invalid welcome handshake JSON from remote server")?;
        if welcome.get("type").and_then(Value::as_str) != Some("welcome")
            || welcome.get("ok").and_then(Value::as_bool) != Some(true)
        {
            let err_msg = welcome
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("handshake rejected");
            return Err(anyhow!("remote handshake failed: {err_msg}"));
        }

        let (rpc, req_rx, notif_rx) = RpcClient::spawn(buf_reader, writer);
        let permission_mode = Arc::new(RwLock::new(config.permission));
        let models = Arc::new(RwLock::new(SessionModels::default()));
        let history = HistoryStore::default_store();
        let turn_assistant_buf = Arc::new(Mutex::new(String::new()));
        let active_sid = Arc::new(RwLock::new(String::new()));
        let usage = Arc::new(std::sync::Mutex::new(UsageStats::default()));
        let history_recorder = if config.persist_history {
            Some((history.clone(), Arc::clone(&active_sid)))
        } else {
            None
        };
        let handler = Arc::new(
            CallbackHandler::new(
                guard.clone(),
                Arc::clone(&permission_mode),
                Arc::clone(&models),
                config.allow_agent_tools,
                events.clone(),
                interactive,
                Arc::clone(&turn_assistant_buf),
                history_recorder,
                subagent_depth,
            )
            .with_remote_target(Some(target.clone()))
            .with_advisor_policy(target.advisor.clone())
            .with_usage_stats(Arc::clone(&usage)),
        );
        let tasks = spawn_dispatcher(Arc::clone(&handler), req_rx, notif_rx);

        let init_res = rpc
            .request(
                "initialize",
                types::initialize_params_for(config.allow_agent_tools),
            )
            .await
            .context("remote ACP initialize failed")?;
        let agent_name = init_res
            .get("agentInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("remote-acp-agent")
            .to_string();

        if config.resume_session.is_some() {
            handler.set_suppress_replay(true);
        }

        let backend = backend_override.unwrap_or(config.backend);
        let session_meta = session_meta_for(backend, config.allow_agent_tools);
        let opened = open_or_resume_session(
            &rpc,
            &history,
            config.resume_session.as_deref(),
            &init_res,
            &client_cwd,
            Vec::new(),
            session_meta,
        )
        .await
        .context("remote ACP session/new failed")?;

        if config.resume_session.is_some() {
            if opened.resumed_mode == Some("native session/load") {
                tokio::task::yield_now().await;
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            handler.set_suppress_replay(false);
        }

        *active_sid.write().await = opened.session_id.clone();
        let parsed_models =
            merge_backend_models(types::parse_session_models(&opened.sess_res), backend);
        *models.write().await = parsed_models;

        let mut session = Self {
            rpc,
            session_id: opened.session_id,
            agent_name,
            backend,
            permission_mode,
            models,
            allow_agent_tools: config.allow_agent_tools,
            first_turn: AtomicBool::new(true),
            child: None,
            tasks,
            history,
            persist_history: config.persist_history,
            turn_assistant_buf,
            restored_entries: opened.restored_entries,
            resumed_mode: opened.resumed_mode,
            pending_replay_context: Mutex::new(opened.pending_replay),
            model_selection_error: None,
            reasoning_selection_error: None,
            remote_workspace: Some(client_cwd),
            events: events.clone(),
            was_plan: AtomicBool::new(false),
            advisor_runtime: handler.advisor_runtime(),
            modes: std::sync::Mutex::new(types::parse_session_modes(&opened.sess_res)),
            mode_before_plan: std::sync::Mutex::new(None),
            usage,
        };

        apply_requested_model(&mut session, config.model.as_deref(), &events).await;
        apply_requested_reasoning(&mut session, config.reasoning.as_deref(), &events).await;

        if config.persist_history {
            let current_model = session.models.read().await.current_model.clone();
            let _ = session.history.init_session(
                &session.session_id,
                &backend.to_string(),
                &session.agent_name,
                guard.root(),
                current_model.as_deref(),
            );
        }

        Ok(session)
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn agent_name(&self) -> &str {
        &self.agent_name
    }

    pub fn backend(&self) -> BackendPreset {
        self.backend
    }

    pub fn backend_preset(&self) -> BackendPreset {
        self.backend
    }

    pub fn backend_id(&self) -> &'static str {
        crate::backends::provider_for(self.backend)
            .map(|p| p.id())
            .unwrap_or("custom")
    }

    pub fn permission_mode(&self) -> Arc<RwLock<PermissionMode>> {
        Arc::clone(&self.permission_mode)
    }

    pub fn models(&self) -> Arc<RwLock<SessionModels>> {
        Arc::clone(&self.models)
    }

    pub fn allow_agent_tools(&self) -> bool {
        self.allow_agent_tools
    }

    pub fn restored_entries(&self) -> &[HistoryEntry] {
        &self.restored_entries
    }

    pub fn resumed_mode(&self) -> Option<&'static str> {
        self.resumed_mode
    }

    pub fn model_selection_error(&self) -> Option<&str> {
        self.model_selection_error.as_deref()
    }

    pub fn reasoning_selection_error(&self) -> Option<&str> {
        self.reasoning_selection_error.as_deref()
    }

    pub fn history_store(&self) -> &HistoryStore {
        &self.history
    }

    pub fn usage_stats(&self) -> types::UsageStats {
        self.usage.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// True once this session has sent at least one prompt or was resumed with prior history
    /// (used to warn that model/reasoning switches invalidate the prompt cache).
    pub fn has_prior_turns(&self) -> bool {
        !self.first_turn.load(Ordering::SeqCst) || !self.restored_entries.is_empty()
    }

    pub async fn set_pending_replay_context(&self, replay: String) {
        *self.pending_replay_context.lock().await = Some(replay);
    }

    pub async fn record_system_note(&self, text: &str) {
        if self.persist_history {
            let current_model = self.models.read().await.current_model.clone();
            let _ = self.history.append_turn(
                &self.session_id,
                "system",
                text,
                current_model.as_deref(),
            );
        }
    }

    pub async fn set_model(&self, model_id: &str) -> Result<String> {
        if model_id.trim().is_empty() {
            anyhow::bail!("model id cannot be empty");
        }

        let (config_id, resolved_id) = {
            let guard = self.models.read().await;
            let resolved = resolve_live_model_id(model_id, &guard.available);
            if !guard.available.is_empty() && !guard.available.iter().any(|m| m.id == resolved) {
                anyhow::bail!("unknown model `{}`", model_id.trim());
            }
            (guard.config_id.clone(), resolved)
        };
        let model_id = resolved_id.as_str();
        let res = match config_id {
            Some(cid) => {
                let first = self
                    .rpc
                    .request(
                        "session/set_config_option",
                        types::set_config_option_params(&self.session_id, &cid, model_id),
                    )
                    .await;
                match first {
                    Ok(v) => v,
                    Err(err) if is_method_not_found_error(&err) => {
                        self.rpc
                            .request(
                                "session/set_model",
                                types::set_model_params(&self.session_id, model_id),
                            )
                            .await?
                    }
                    Err(err) => return Err(err),
                }
            }
            None => {
                let first = self
                    .rpc
                    .request(
                        "session/set_model",
                        types::set_model_params(&self.session_id, model_id),
                    )
                    .await;
                match first {
                    Ok(v) => v,
                    Err(err) if is_method_not_found_error(&err) => {
                        self.rpc
                            .request(
                                "session/set_config_option",
                                types::set_config_option_params(
                                    &self.session_id,
                                    "model",
                                    model_id,
                                ),
                            )
                            .await?
                    }
                    Err(err) => return Err(err),
                }
            }
        };

        let updated = types::parse_session_models(&res);
        let merged_available = (!updated.available.is_empty()).then(|| {
            if self.backend == BackendPreset::Custom {
                updated.available.clone()
            } else {
                crate::backends::merge_models(updated.available.clone(), self.backend)
            }
        });
        {
            let mut guard = self.models.write().await;
            guard.apply_update(updated, merged_available);
            guard.current_model = Some(model_id.to_string());
        }

        Ok(model_id.to_string())
    }

    pub async fn set_reasoning(&self, level: &str) -> Result<String> {
        if level.trim().is_empty() {
            anyhow::bail!("reasoning level cannot be empty");
        }

        let (config_id, resolved_id) = {
            let guard = self.models.read().await;
            let Some(cid) = guard.reasoning_config_id.clone() else {
                anyhow::bail!(
                    "this backend/model does not expose a reasoning/effort config option"
                );
            };
            let resolved = resolve_reasoning_id(level, &guard.available_reasoning);
            if !guard.available_reasoning.is_empty()
                && !guard.available_reasoning.iter().any(|m| m.id == resolved)
            {
                let avail: Vec<&str> = guard
                    .available_reasoning
                    .iter()
                    .map(|m| m.id.as_str())
                    .collect();
                anyhow::bail!(
                    "unknown reasoning level `{}`. Available: {}",
                    level.trim(),
                    avail.join(", ")
                );
            }
            (cid, resolved)
        };

        let res = self
            .rpc
            .request(
                "session/set_config_option",
                types::set_config_option_params(&self.session_id, &config_id, &resolved_id),
            )
            .await?;

        let updated = types::parse_session_models(&res);
        let merged_available = (!updated.available.is_empty()).then(|| {
            if self.backend == BackendPreset::Custom {
                updated.available.clone()
            } else {
                crate::backends::merge_models(updated.available.clone(), self.backend)
            }
        });
        {
            let mut guard = self.models.write().await;
            guard.apply_update(updated, merged_available);
            guard.current_reasoning = Some(resolved_id.clone());
        }

        Ok(resolved_id)
    }

    pub async fn prompt(&self, text: &str) -> Result<String> {
        *self.turn_assistant_buf.lock().await = String::new();
        let current_model = self.models.read().await.current_model.clone();
        if self.persist_history {
            let _ =
                self.history
                    .append_turn(&self.session_id, "user", text, current_model.as_deref());
        }

        let mut prompt_text = String::new();
        let now_plan = *self.permission_mode.read().await == PermissionMode::Plan;
        let was_plan = self.was_plan.swap(now_plan, Ordering::SeqCst);
        if was_plan != now_plan {
            self.sync_native_plan_mode(now_plan).await;
        }
        if self.first_turn.swap(false, Ordering::SeqCst) {
            if !self.allow_agent_tools {
                prompt_text.push_str(STRICT_TOOLS_DIRECTIVE);
            }
            if let Some(ref client_ws) = self.remote_workspace
                && self.resumed_mode != Some("native session/load")
            {
                prompt_text.push_str(&format!(
                    "[Remote workspace notice] You are connected via mini_harness remote bridge. Your ACP process runs on a central server in a neutral empty placeholder directory, while all mini-harness tools (ls, read, edit, shell, search, subagent) execute directly on the client machine's real workspace: `{client_ws}`. Treat `{client_ws}` as the persistent shared workspace across turns and subagents, and ignore the server placeholder directory.\n\n"
                ));
            }
        }
        prompt_text.push_str(plan_prompt_prefix(was_plan, now_plan));
        if let Some(replay) = self.pending_replay_context.lock().await.take()
            && !replay.is_empty()
        {
            prompt_text.push_str(&replay);
        }
        prompt_text.push_str(text);

        let rpc_res = self
            .rpc
            .request(
                "session/prompt",
                types::prompt_params(&self.session_id, &prompt_text),
            )
            .await;

        let assistant_text = self.turn_assistant_buf.lock().await.clone();
        if self.persist_history && !assistant_text.trim().is_empty() {
            let model_after = self.models.read().await.current_model.clone();
            let _ = self.history.append_turn(
                &self.session_id,
                "assistant",
                &assistant_text,
                model_after.as_deref(),
            );
        }

        let res = rpc_res?;
        if let Some(u) = types::parse_prompt_usage(&res) {
            self.usage
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_turn(u);
        }

        Ok(res
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string())
    }

    /// Switches the agent's native ACP session mode when entering/leaving plan mode.
    /// Failures are non-fatal and surfaced as a status note.
    async fn sync_native_plan_mode(&self, entering: bool) {
        let (modes, saved) = {
            let modes = self.modes.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let saved = self
                .mode_before_plan
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            (modes, saved)
        };
        let Some(target) = native_mode_target(&modes, entering, saved.as_deref()) else {
            return;
        };
        if entering {
            *self
                .mode_before_plan
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = modes.current.clone();
        }
        let attempt = self
            .rpc
            .request(
                "session/set_mode",
                types::set_mode_params(&self.session_id, &target),
            )
            .await;
        let result = match attempt {
            Ok(v) => Ok(v),
            // OpenCode exposes session modes as a `configOptions` entry (id `mode`),
            // so `session/set_mode` may not exist; set it via the config option instead.
            Err(err) if is_method_not_found_error(&err) => {
                self.rpc
                    .request(
                        "session/set_config_option",
                        types::set_config_option_params(&self.session_id, "mode", &target),
                    )
                    .await
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(_) => {
                self.modes.lock().unwrap_or_else(|e| e.into_inner()).current = Some(target.clone());
                let _ = self.events.send(HarnessEvent::Status(format!(
                    "Agent session mode set to `{target}`"
                )));
            }
            Err(err) => {
                let _ = self.events.send(HarnessEvent::Status(format!(
                    "Could not switch agent session mode to `{target}`: {err}"
                )));
            }
        }
    }

    pub async fn cancel(&self) -> Result<()> {
        self.rpc
            .notify("session/cancel", json!({ "sessionId": self.session_id }))
            .await
    }

    /// Explicitly closes the advisor ACP session opened for this session's run, if any.
    pub async fn shutdown_advisor(&self) {
        if let Some(rt) = &self.advisor_runtime {
            rt.shutdown().await;
        }
    }

    pub async fn shutdown(&mut self) {
        self.shutdown_advisor().await;
        for task in self.tasks.drain(..) {
            task.abort();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

fn merge_backend_models(mut parsed: SessionModels, backend: BackendPreset) -> SessionModels {
    if backend != BackendPreset::Custom {
        parsed.available = crate::backends::merge_models(parsed.available, backend);
    }
    parsed
}

fn startup_timeout(program: &str) -> std::time::Duration {
    if let Ok(raw) = std::env::var("MINI_HARNESS_STARTUP_TIMEOUT_SECS")
        && let Ok(secs) = raw.trim().parse::<u64>()
        && secs > 0
    {
        return std::time::Duration::from_secs(secs);
    }
    let default_secs = if matches!(program, "npx" | "bunx") {
        45
    } else {
        20
    };
    std::time::Duration::from_secs(default_secs)
}

async fn format_startup_error(
    program: &str,
    args: &[String],
    err: anyhow::Error,
    stderr_tail: &Arc<Mutex<VecDeque<String>>>,
) -> anyhow::Error {
    // Allow brief drain of any final stderr output from a fast-exiting child.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let lines: Vec<String> = stderr_tail.lock().await.iter().cloned().collect();
    let stderr_text = lines.join("\n");

    let is_claude_acp = program.contains("claude") && args.iter().any(|a| a == "acp");
    let is_npx_adapter =
        matches!(program, "npx" | "bunx") && args.iter().any(|a| a.contains("claude-agent-acp"));
    let unknown_cmd = stderr_text.to_ascii_lowercase().contains("unknown command")
        || stderr_text.to_ascii_lowercase().contains("unrecognized")
        || stderr_text.to_ascii_lowercase().contains("unknown option");

    let mut msg = format!("ACP startup failed for `{program}`: {err:#}");
    if !stderr_text.is_empty() {
        msg.push_str(&format!("\nagent stderr:\n{stderr_text}"));
    }
    if is_npx_adapter {
        msg.push_str(
            "\nHint: install the adapter once globally for instant startup: `npm i -g @agentclientprotocol/claude-agent-acp` (or `bun add -g @agentclientprotocol/claude-agent-acp`), or set `CLAUDE_ACP_CMD`.",
        );
    } else if is_claude_acp || unknown_cmd {
        msg.push_str(
            "\nHint: if `claude acp` is not supported by your installed CLI, install `@agentclientprotocol/claude-agent-acp` or set `CLAUDE_ACP_CMD` / `--cmd <command>`.",
        );
    }
    anyhow!(msg)
}

fn is_method_not_found_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("RPC error -32601:") || msg.contains("RPC error -32002:")
}

fn normalize_model_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn resolve_live_model_id(requested: &str, available: &[types::ModelInfo]) -> String {
    let trimmed = requested.trim();
    if available.is_empty() {
        return trimmed.to_string();
    }
    if let Some(m) = available
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return m.id.clone();
    }
    let req_norm = normalize_model_key(trimmed);
    if !req_norm.is_empty() {
        if let Some(m) = available.iter().find(|m| {
            normalize_model_key(&m.name) == req_norm || normalize_model_key(&m.id) == req_norm
        }) {
            return m.id.clone();
        }
        if let Some(m) = available.iter().find(|m| {
            normalize_model_key(&m.id).contains(&req_norm)
                || normalize_model_key(&m.name).contains(&req_norm)
        }) {
            return m.id.clone();
        }
    }
    trimmed.to_string()
}

fn resolve_reasoning_id(requested: &str, available: &[types::ModelInfo]) -> String {
    let trimmed = requested.trim();
    let req_norm = normalize_model_key(trimmed);
    let alias_target = match req_norm.as_str() {
        "extra" | "extrahigh" => Some("xhigh"),
        "med" => Some("medium"),
        "min" => Some("low"),
        _ => None,
    };
    if available.is_empty() {
        return alias_target.unwrap_or(trimmed).to_string();
    }
    if let Some(m) = available
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return m.id.clone();
    }
    if !req_norm.is_empty() {
        if let Some(m) = available.iter().find(|m| {
            normalize_model_key(&m.name) == req_norm || normalize_model_key(&m.id) == req_norm
        }) {
            return m.id.clone();
        }
        if let Some(alias) = alias_target
            && let Some(m) = available.iter().find(|m| m.id.eq_ignore_ascii_case(alias))
        {
            return m.id.clone();
        }
    }
    trimmed.to_string()
}

async fn apply_requested_model(
    session: &mut AcpSession,
    requested_model: Option<&str>,
    events: &mpsc::UnboundedSender<HarnessEvent>,
) {
    if let Some(model) = requested_model
        && !model.trim().is_empty()
        && let Err(err) = session.set_model(model).await
    {
        let avail: Vec<String> = session
            .models
            .read()
            .await
            .available
            .iter()
            .map(|m| m.id.clone())
            .collect();
        let avail_hint = if avail.is_empty() {
            String::new()
        } else {
            format!(" Available: {}", avail.join(", "))
        };
        session.model_selection_error = Some(format!(
            "could not select model `{model}` ({err}).{avail_hint}"
        ));
        let msg =
            format!("Could not select model `{model}` ({err}); staying on default.{avail_hint}");
        let _ = events.send(HarnessEvent::Error(msg));
    }
}

async fn apply_requested_reasoning(
    session: &mut AcpSession,
    requested_reasoning: Option<&str>,
    events: &mpsc::UnboundedSender<HarnessEvent>,
) {
    if let Some(level) = requested_reasoning
        && !level.trim().is_empty()
        && let Err(err) = session.set_reasoning(level).await
    {
        let avail: Vec<String> = session
            .models
            .read()
            .await
            .available_reasoning
            .iter()
            .map(|m| m.id.clone())
            .collect();
        let avail_hint = if avail.is_empty() {
            String::new()
        } else {
            format!(" Available: {}", avail.join(", "))
        };
        session.reasoning_selection_error = Some(format!(
            "could not select reasoning level `{level}` ({err}).{avail_hint}"
        ));
        let msg = format!(
            "Could not select reasoning level `{level}` ({err}); staying on default.{avail_hint}"
        );
        let _ = events.send(HarnessEvent::Error(msg));
    }
}

struct OpenedSession {
    session_id: String,
    sess_res: Value,
    restored_entries: Vec<HistoryEntry>,
    resumed_mode: Option<&'static str>,
    pending_replay: Option<String>,
}

fn session_meta_for(backend: BackendPreset, allow_agent_tools: bool) -> Option<Value> {
    if !allow_agent_tools
        && matches!(
            backend,
            BackendPreset::Claude | BackendPreset::ClaudeAdapter
        )
    {
        Some(types::strict_session_meta())
    } else {
        None
    }
}

async fn open_or_resume_session(
    rpc: &RpcClient,
    history: &HistoryStore,
    resume_req: Option<&str>,
    init_res: &Value,
    cwd_str: &str,
    mcp_servers: Vec<Value>,
    session_meta: Option<Value>,
) -> Result<OpenedSession> {
    if let Some(req_resume) = resume_req {
        let resolved_id = history
            .resolve_session_id(req_resume)
            .unwrap_or_else(|_| req_resume.to_string());
        let restored_entries = history.load_entries(&resolved_id).unwrap_or_default();

        if types::agent_supports_load_session(init_res)
            && let Ok(load_res) = rpc
                .request(
                    "session/load",
                    types::load_session_params_with_meta(
                        &resolved_id,
                        cwd_str,
                        mcp_servers.clone(),
                        session_meta.clone(),
                    ),
                )
                .await
        {
            let session_id = load_res
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or(&resolved_id)
                .to_string();
            return Ok(OpenedSession {
                session_id,
                sess_res: load_res,
                restored_entries,
                resumed_mode: Some("native session/load"),
                pending_replay: None,
            });
        }

        let sess_res = rpc
            .request(
                "session/new",
                types::new_session_params_with_meta(cwd_str, mcp_servers, session_meta),
            )
            .await?;
        let session_id = sess_res
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("session/new response missing sessionId"))?
            .to_string();
        // D2: budget configurable via settings (replay_budget_tokens / replay_resume_chars).
        let replay_budget = crate::settings::load_settings().replay_resume_chars();
        let replay = HistoryStore::format_replay_context(&restored_entries, replay_budget);
        return Ok(OpenedSession {
            session_id,
            sess_res,
            restored_entries,
            resumed_mode: Some("jsonl replay"),
            pending_replay: (!replay.is_empty()).then_some(replay),
        });
    }

    let sess_res = rpc
        .request(
            "session/new",
            types::new_session_params_with_meta(cwd_str, mcp_servers, session_meta),
        )
        .await?;
    let session_id = sess_res
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("session/new response missing sessionId"))?
        .to_string();
    Ok(OpenedSession {
        session_id,
        sess_res,
        restored_entries: Vec::new(),
        resumed_mode: None,
        pending_replay: None,
    })
}

#[cfg(test)]
mod plan_tests {
    use super::*;
    use crate::acp::types::{ModelInfo, SessionModes};

    fn modes(current: &str, ids: &[&str]) -> SessionModes {
        SessionModes {
            current: Some(current.to_string()),
            available: ids
                .iter()
                .map(|id| ModelInfo {
                    id: (*id).to_string(),
                    name: (*id).to_string(),
                    description: None,
                })
                .collect(),
        }
    }

    #[test]
    fn plan_prompt_prefix_directive_and_one_time_end_note() {
        assert_eq!(plan_prompt_prefix(false, true), PLAN_MODE_DIRECTIVE);
        assert_eq!(plan_prompt_prefix(true, true), PLAN_MODE_DIRECTIVE);
        assert!(PLAN_MODE_DIRECTIVE.starts_with(
            "[Plan mode] Investigate with read-only tools and reply with a concrete step-by-step implementation plan. Do not modify files or run commands."
        ));
        assert_eq!(plan_prompt_prefix(true, false), PLAN_MODE_ENDED_NOTE);
        assert_eq!(
            PLAN_MODE_ENDED_NOTE.trim(),
            "[Plan mode ended] You may now execute the plan."
        );
        assert_eq!(plan_prompt_prefix(false, false), "");

        // Simulated turn sequence driven by the AtomicBool swap used in `prompt`.
        let was = AtomicBool::new(false);
        let mut out = Vec::new();
        for now in [true, true, false, false] {
            let prev = was.swap(now, Ordering::SeqCst);
            out.push(plan_prompt_prefix(prev, now));
        }
        assert_eq!(
            out,
            [
                PLAN_MODE_DIRECTIVE,
                PLAN_MODE_DIRECTIVE,
                PLAN_MODE_ENDED_NOTE,
                ""
            ]
        );
    }

    #[test]
    fn native_mode_target_selection() {
        let m = modes("default", &["default", "plan", "acceptEdits"]);
        assert_eq!(native_mode_target(&m, true, None).as_deref(), Some("plan"));
        // No plan mode advertised: nothing to do.
        let no_plan = modes("default", &["default"]);
        assert_eq!(native_mode_target(&no_plan, true, None), None);
        // Leaving: restore saved previous mode, else "default".
        let in_plan = modes("plan", &["default", "plan", "acceptEdits"]);
        assert_eq!(
            native_mode_target(&in_plan, false, Some("acceptEdits")).as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(
            native_mode_target(&in_plan, false, None).as_deref(),
            Some("default")
        );
        // Saved id no longer available falls back to default; neither -> None.
        assert_eq!(
            native_mode_target(&in_plan, false, Some("gone")).as_deref(),
            Some("default")
        );
        let only_plan = modes("plan", &["plan"]);
        assert_eq!(native_mode_target(&only_plan, false, None), None);
        // Not currently in native plan: leaving is a no-op.
        assert_eq!(native_mode_target(&m, false, Some("default")), None);
    }

    #[test]
    fn session_meta_for_only_targets_strict_claude() {
        assert_eq!(session_meta_for(BackendPreset::Agy, false), None);
        assert_eq!(session_meta_for(BackendPreset::Gemini, false), None);
        assert_eq!(session_meta_for(BackendPreset::Custom, false), None);
        assert_eq!(session_meta_for(BackendPreset::Claude, true), None);
        assert_eq!(session_meta_for(BackendPreset::ClaudeAdapter, true), None);

        let expected = Some(types::strict_session_meta());
        assert_eq!(session_meta_for(BackendPreset::Claude, false), expected);
        assert_eq!(
            session_meta_for(BackendPreset::ClaudeAdapter, false),
            expected
        );
    }
}
