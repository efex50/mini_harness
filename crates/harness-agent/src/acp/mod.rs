pub mod callbacks;
mod permission_class;
pub mod process;
pub mod types;

pub use types::{TokenUsage, UsageStats};

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::task::JoinHandle;

use crate::accounts::{self, AccountLease, AccountStore, LaunchPlan};
use crate::acp::callbacks::{
    CallbackHandler, HarnessEvent, spawn_dispatcher, spawn_local_mcp_bridge,
};
use crate::acp::process::{AcpProcess, OpeningRoute};
use crate::acp::types::{SessionModels, SessionModes};
use crate::config::{BackendPreset, HarnessConfig, PermissionMode};
use crate::history::{HistoryEntry, HistoryStore};
use crate::primer::Primer;
use crate::rpc::RpcClient;
use crate::skills::{SkillIndex, SkillTier};
#[cfg(all(test, unix))]
use crate::tools::DESIGN_REVIEW_TOOL;
use crate::tools::roles::{
    EXTERNAL_CLI_AGENT_POLICY, ROLE_RESEARCH, const_join_parts, const_parts_len, const_str_eq,
    required_harness_tool, split_role_spec,
};
use crate::tools::subagent_broker;
use crate::tools::subagent_pool::{self, Lease, Parked, PoolKey, PoolLimits};
use crate::tools::web::{WEB_FETCH_TOOL, WEB_SEARCH_TOOL};
use crate::tools::{
    AGENT_TOOL_DESCRIPTORS, AgentAccess, AgentOffer, AgentToolDescriptor, BUG_REPORT_TOOL,
    DESIGN_EDIT_TOOL, HARNESS_MCP_SERVER_NAME, HARNESS_TOOL_NAMES, INBOX_TOOL, KNOWLEDGE_TOOL,
    MCP_EXTRA_TOOLS_ENV, RemoteSubagentTarget, SKILL_READ_TOOL, TELEGRAM_REPLY_TOOL,
    WorkspaceGuard, agent_tool_descriptor, parse_extra_tools,
};
use crate::usage::{self, UsageKind};
use harness_core::inbox::AgentInbox;
use harness_core::net_policy::{NetPolicy, PodmanPolicy};

const SHELL_TOOL: &str = required_harness_tool("shell");

const STRICT_TOOLS_LEAD: &str = "[System Constraint] All built-in agent tools are DISABLED and will be rejected by the host harness. You MUST exclusively use the enabled `";
const STRICT_TOOLS_MID: &str = "` MCP tools (";
const STRICT_TOOLS_TAIL: &str =
    ") for all allowed operations. Do not invoke any built-in tools or tools outside this list.";

const fn backticked_tools_len(tools: &[&str]) -> usize {
    let mut len = 0;
    let mut i = 0;
    while i < tools.len() {
        if i > 0 {
            len += 2;
        }
        len += 2 + tools[i].len();
        i += 1;
    }
    len
}

const fn join_backticked_tools<const N: usize>(tools: &[&str]) -> [u8; N] {
    let mut buf = [0u8; N];
    let mut out = 0;
    let mut i = 0;
    while i < tools.len() {
        if i > 0 {
            buf[out] = b',';
            buf[out + 1] = b' ';
            out += 2;
        }
        buf[out] = b'`';
        out += 1;
        let bytes = tools[i].as_bytes();
        let mut j = 0;
        while j < bytes.len() {
            buf[out] = bytes[j];
            out += 1;
            j += 1;
        }
        buf[out] = b'`';
        out += 1;
        i += 1;
    }
    buf
}

const fn const_contains_str(haystack: &[&str], needle: &str) -> bool {
    let mut i = 0;
    while i < haystack.len() {
        if const_str_eq(haystack[i], needle) {
            return true;
        }
        i += 1;
    }
    false
}

const DEFAULT_STRICT_TOOL_LIST: &str = {
    const LEN: usize = backticked_tools_len(HARNESS_TOOL_NAMES);
    const BYTES: [u8; LEN] = join_backticked_tools::<LEN>(HARNESS_TOOL_NAMES);
    match std::str::from_utf8(&BYTES) {
        Ok(s) => s,
        Err(_) => panic!("HARNESS_TOOL_NAMES produced invalid UTF-8"),
    }
};

const DEFAULT_SHELL_POLICY_SPACE: &str = if const_contains_str(HARNESS_TOOL_NAMES, SHELL_TOOL) {
    " "
} else {
    ""
};

const DEFAULT_SHELL_POLICY_TEXT: &str = if const_contains_str(HARNESS_TOOL_NAMES, SHELL_TOOL) {
    EXTERNAL_CLI_AGENT_POLICY
} else {
    ""
};

pub const STRICT_TOOLS_DIRECTIVE: &str = {
    const PARTS: &[&str] = &[
        STRICT_TOOLS_LEAD,
        HARNESS_MCP_SERVER_NAME,
        STRICT_TOOLS_MID,
        DEFAULT_STRICT_TOOL_LIST,
        STRICT_TOOLS_TAIL,
        DEFAULT_SHELL_POLICY_SPACE,
        DEFAULT_SHELL_POLICY_TEXT,
        "\n\n",
    ];
    const LEN: usize = const_parts_len(PARTS);
    const BYTES: [u8; LEN] = const_join_parts::<LEN>(PARTS);
    match std::str::from_utf8(&BYTES) {
        Ok(s) => s,
        Err(_) => panic!("STRICT_TOOLS_DIRECTIVE produced invalid UTF-8"),
    }
};

const STRICT_TOOLS_NONE_DIRECTIVE: &str = {
    const PARTS: &[&str] = &[
        "[System Constraint] All built-in agent tools are DISABLED and will be rejected by the host harness. No `",
        HARNESS_MCP_SERVER_NAME,
        "` MCP tools are enabled for this session. Do not attempt any tool calls; answer directly from the provided prompt and context.\n\n",
    ];
    const LEN: usize = const_parts_len(PARTS);
    const BYTES: [u8; LEN] = const_join_parts::<LEN>(PARTS);
    match std::str::from_utf8(&BYTES) {
        Ok(s) => s,
        Err(_) => panic!("STRICT_TOOLS_NONE_DIRECTIVE produced invalid UTF-8"),
    }
};

fn effective_strict_tools(allowed_tools: Option<&[String]>, extra_tools: &[&str]) -> Vec<String> {
    let mut tools: Vec<String> = match allowed_tools {
        None => HARNESS_TOOL_NAMES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        Some([]) => return Vec::new(),
        Some(list) => list.to_vec(),
    };
    for &extra in extra_tools {
        if !tools.iter().any(|t| t == extra) {
            tools.push(extra.to_string());
        }
    }
    tools
}

fn render_strict_tools_directive<T: AsRef<str>>(tools: &[T]) -> String {
    if tools.is_empty() {
        return STRICT_TOOLS_NONE_DIRECTIVE.to_string();
    }
    let formatted = tools
        .iter()
        .map(|t| format!("`{}`", t.as_ref()))
        .collect::<Vec<_>>()
        .join(", ");
    let shell_policy = if tools.iter().any(|t| t.as_ref() == SHELL_TOOL) {
        format!(" {EXTERNAL_CLI_AGENT_POLICY}")
    } else {
        String::new()
    };
    format!(
        "{STRICT_TOOLS_LEAD}{HARNESS_MCP_SERVER_NAME}{STRICT_TOOLS_MID}{formatted}{STRICT_TOOLS_TAIL}{shell_policy}\n\n"
    )
}

/// Formats the first-turn strict tools directive for the active `allowed_tools` allowlist.
pub fn strict_tools_directive(allowed_tools: Option<&[String]>) -> std::borrow::Cow<'static, str> {
    strict_tools_directive_with_extras(allowed_tools, &[])
}

/// Formats the first-turn strict tools directive for `allowed_tools` plus attached `extra_tools`.
pub fn strict_tools_directive_with_extras(
    allowed_tools: Option<&[String]>,
    extra_tools: &[&str],
) -> std::borrow::Cow<'static, str> {
    match allowed_tools {
        None if extra_tools.is_empty() => std::borrow::Cow::Borrowed(STRICT_TOOLS_DIRECTIVE),
        Some([]) => std::borrow::Cow::Borrowed(STRICT_TOOLS_NONE_DIRECTIVE),
        _ => {
            let enabled = effective_strict_tools(allowed_tools, extra_tools);
            std::borrow::Cow::Owned(render_strict_tools_directive(&enabled))
        }
    }
}

/// Formats the first-turn notice for a remote-bridged ACP session.
pub fn remote_workspace_notice(
    client_ws: &str,
    allowed_tools: Option<&[String]>,
    extra_tools: &[&str],
) -> String {
    let enabled = effective_strict_tools(allowed_tools, extra_tools);
    let tools_clause = if enabled.is_empty() {
        format!("all {HARNESS_MCP_SERVER_NAME} tools")
    } else {
        format!(
            "all {HARNESS_MCP_SERVER_NAME} tools ({})",
            enabled.join(", ")
        )
    };
    format!(
        "[Remote workspace notice] You are connected via mini_harness remote bridge. Your ACP process runs on a central server in a neutral empty placeholder directory, while {tools_clause} execute directly on the client machine's real workspace: `{client_ws}`. Treat `{client_ws}` as the persistent shared workspace across turns and subagents, and ignore the server placeholder directory.\n\n"
    )
}

/// Constant progress-update directive for interactive strict-mode sessions (keeps prefix cacheable).
pub const INTERACTIVE_PROGRESS_DIRECTIVE: &str = "[Progress updates] When running multi-step work, write one short sentence before your first tool call and after each major step (at least every ~5 tool calls) stating what is done and what comes next. Do not wait until the end to report.\n\n";

/// Returns the interactive progress directive only when all gates hold: interactive user session,
/// strict harness tools (`!allow_agent_tools`), not in plan mode, and not a forked base session.
pub fn progress_directive(
    interactive: bool,
    allow_agent_tools: bool,
    now_plan: bool,
    is_fork: bool,
) -> Option<&'static str> {
    (interactive && !allow_agent_tools && !now_plan && !is_fork)
        .then_some(INTERACTIVE_PROGRESS_DIRECTIVE)
}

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

/// Select the local Codex sandbox before the first prompt, including on resume.
pub fn codex_mode_for(permission: PermissionMode) -> &'static str {
    match permission {
        PermissionMode::AutoRead | PermissionMode::Plan | PermissionMode::Ask => "read-only",
        PermissionMode::AutoAll => "workspace-write",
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

/// Instruction closing the primer-only turn of a fork base session (C15).
const FORK_BASE_PROMPT: &str = "[Primer loaded] Do not use any tools. Reply with exactly: OK";
const FORK_BASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How a session occupies its ACP process.
enum Slot {
    /// The session owns the process (or is remote) and ends it on shutdown.
    Private,
    Leased(Lease<AcpProcess>),
    /// Parked for resume: the process stays warm but no slot is held.
    Parked(Parked<AcpProcess>),
}

pub struct AcpSession {
    rpc: RpcClient,
    session_id: String,
    agent_name: String,
    backend: BackendPreset,
    permission_mode: Arc<RwLock<PermissionMode>>,
    models: Arc<RwLock<SessionModels>>,
    allow_agent_tools: bool,
    interactive: bool,
    allowed_tools: Option<Vec<String>>,
    extra_tools: Vec<&'static str>,
    first_turn: AtomicBool,
    /// Local ACP process hosting this session (`None` for remote sessions).
    process: Option<Arc<AcpProcess>>,
    slot: Slot,
    handler: Arc<CallbackHandler>,
    tasks: Vec<JoinHandle<()>>,
    /// Primer to put in front of the first prompt (C15).
    primer: std::sync::Mutex<Option<String>>,
    /// Skill index block to put after the primer.
    skill_block: std::sync::Mutex<Option<String>>,
    forked: bool,
    in_flight: AtomicBool,
    subagent_usage: AtomicBool,
    /// When true (default), `prompt_with_blocks` automatically drains unread inbox messages into
    /// continuation turn(s) before returning. Outer hosts (`MainAgentHub`, `Neovim`) disable this
    /// when they drive post-turn draining themselves.
    auto_drain_inbox: AtomicBool,
    history: HistoryStore,
    persist_history: bool,
    turn_assistant_buf: Arc<Mutex<String>>,
    restored_entries: Vec<HistoryEntry>,
    resumed_mode: Option<&'static str>,
    pending_replay_context: Mutex<Option<String>>,
    model_selection_error: Option<String>,
    model_fallback_note: Option<String>,
    reasoning_selection_error: Option<String>,
    remote_workspace: Option<String>,
    events: mpsc::UnboundedSender<HarnessEvent>,
    was_plan: AtomicBool,
    advisor_runtime: Option<Arc<crate::tools::AdvisorRuntime>>,
    modes: std::sync::Mutex<SessionModes>,
    mode_before_plan: std::sync::Mutex<Option<String>>,
    usage: Arc<std::sync::Mutex<UsageStats>>,
    /// Account this session is billed to (`None` for default-less sessions). Shared with the
    /// callback handler so server-announced `harness/account` updates reach remote sessions.
    account: Arc<std::sync::Mutex<Option<String>>>,
    /// Holds the account's in-flight slot while the session is active.
    _account_lease: Option<AccountLease>,
    /// Cost already attributed to the account, so each turn bills only its delta.
    billed_cost: std::sync::Mutex<f64>,
}

impl AcpSession {
    pub async fn connect_local(
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
    ) -> Result<Self> {
        // C13: let nested mini-harness processes under this session reach our broker.
        let env = crate::tools::subagent_broker::child_env(
            &guard,
            None,
            crate::tools::subagent::current_depth_from_env(),
        );
        Self::connect_local_with_env(config, guard, events, interactive, &env).await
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
        let (account_config, plan, account_lease) =
            account_launch(config, &guard, program, args, &events).await?;
        let config = &account_config;
        let account = config.account.clone();
        let process = match AcpProcess::spawn(
            plan,
            guard.root(),
            &agent_process_env(config, extra_env),
            config.allow_agent_tools,
            confines_codex(config.backend),
            &events,
        )
        .await
        {
            Ok(process) => process,
            Err(err) => {
                note_account_failure(account.as_deref(), &err);
                return Err(err);
            }
        };
        let opened = Self::open_on(
            &process,
            config,
            guard,
            events,
            interactive,
            extra_env,
            advisor,
            None,
        )
        .await;
        match opened {
            Ok(mut session) => {
                session._account_lease = account_lease;
                Ok(session)
            }
            Err(err) => {
                note_account_failure(account.as_deref(), &err);
                process.terminate().await;
                Err(err)
            }
        }
    }

    /// Opens a session on a warm pooled process, spawning one only when none has a free slot
    /// (C11/C12). With a primer and agent support, the session is forked from a primer-warmed
    /// base session (C15).
    pub async fn connect_pooled(
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        extra_env: &[(String, String)],
        advisor: Option<crate::fleet::proto::AdvisorPolicy>,
        primer: Option<&Primer>,
    ) -> Result<Self> {
        // Codex runs in a private, freshly confined process (bug 007): masks are computed at
        // launch, so a warm process could carry stale secret masks or a stale writable bind.
        if !pool_reuse_allowed(config.backend) {
            return Self::connect_local_with_advisor(
                config, guard, events, false, extra_env, advisor,
            )
            .await;
        }
        let settings = crate::settings::load_settings();
        let (program, args) = config.resolve_agent_command()?;
        let backend = config.backend.to_string();
        let limits = PoolLimits {
            session_cap: settings.session_cap(&backend),
            max_pool: settings.max_pool_size(),
            max_served: settings.max_sessions_served(),
            idle_ttl: std::time::Duration::from_secs(settings.idle_ttl_secs()),
        };
        if limits.idle_ttl.is_zero() || limits.max_pool == 0 {
            return Self::connect_local_with_advisor(
                config, guard, events, false, extra_env, advisor,
            )
            .await;
        }
        // A pooled process outlives the task that spawned it, so the per-task id must not be
        // baked into its environment (nor split the pool). Sessions still get it via MCP env.
        let mut process_env = agent_process_env(config, extra_env);
        process_env.retain(|(k, _)| k != crate::tools::subagent_broker::PARENT_TASK_ENV);
        let (account_config, plan, mut account_lease) =
            account_launch(config, &guard, program, args, &events).await?;
        let config = &account_config;
        let account = config.account.clone();
        // Built from the (possibly confined) plan, so the key reflects the real launch argv.
        let key = pool_key_for(
            config,
            guard.root(),
            &plan.program,
            &plan.args,
            &process_env,
        );
        let pool = subagent_pool::process_pool();

        let mut retried = false;
        loop {
            // Only multi-session processes are worth waiting for.
            let lock = (limits.session_cap > 1).then(|| pool.key_lock(&key));
            let spawn_guard = match &lock {
                Some(l) => Some(l.lock().await),
                None => None,
            };
            let (lease, reused) = match pool.acquire(&key) {
                Some(lease) => (lease, true),
                None => {
                    let process = match AcpProcess::spawn(
                        plan.clone(),
                        guard.root(),
                        &process_env,
                        config.allow_agent_tools,
                        confines_codex(config.backend),
                        &events,
                    )
                    .await
                    {
                        Ok(process) => process,
                        Err(err) => {
                            note_account_failure(account.as_deref(), &err);
                            return Err(err);
                        }
                    };
                    (pool.insert(key.clone(), process, limits), false)
                }
            };
            drop(spawn_guard);

            let process = Arc::clone(lease.proc());
            let base = match primer {
                Some(p) if config.resume_session.is_none() && process.can_fork() => {
                    // The base is shared by forks of any role: it carries no skills, tg_reply, knowledge, bug sink, or inbox.
                    crate::tools::tg_reply::with_tg_reply(
                        None,
                        crate::tools::knowledge::with_knowledge_sink(
                            None,
                            crate::tools::bug_report::with_bug_sink(
                                None,
                                crate::tools::inbox::with_inbox(
                                    None,
                                    crate::skills::with_skill_index(
                                        None,
                                        Box::pin(Self::ensure_fork_base(
                                            &process, config, &guard, extra_env, p,
                                        )),
                                    ),
                                ),
                            ),
                        ),
                    )
                    .await
                }
                _ => None,
            };
            match Self::open_on(
                &process,
                config,
                guard.clone(),
                events.clone(),
                false,
                extra_env,
                advisor.clone(),
                base.as_deref(),
            )
            .await
            {
                Ok(mut session) => {
                    session.slot = Slot::Leased(lease);
                    session._account_lease = account_lease.take();
                    return Ok(session);
                }
                Err(err) => {
                    lease.discard();
                    lease.release().await;
                    // A stale warm process gets one retry on a fresh one.
                    if !reused || retried {
                        note_account_failure(account.as_deref(), &err);
                        return Err(err);
                    }
                    retried = true;
                }
            }
        }
    }

    /// Returns the id of this process' primer-only base session, creating it on first use.
    /// Any failure disables forking for the process and returns `None` (static prefix fallback).
    async fn ensure_fork_base(
        process: &Arc<AcpProcess>,
        config: &HarnessConfig,
        guard: &WorkspaceGuard,
        extra_env: &[(String, String)],
        primer: &Primer,
    ) -> Option<String> {
        let mut slot = process.fork_base.lock().await;
        if let Some((hash, sid)) = slot.as_ref()
            && *hash == primer.hash
        {
            return Some(sid.clone());
        }
        let mut base_config = config.clone();
        base_config.permission = PermissionMode::AutoRead;
        base_config.persist_history = false;
        let (events, _drop_events) = mpsc::unbounded_channel();
        let warmed = async {
            let base = crate::tools::tg_reply::with_tg_reply(
                None,
                crate::tools::knowledge::with_knowledge_sink(
                    None,
                    crate::tools::bug_report::with_bug_sink(
                        None,
                        crate::tools::inbox::with_inbox(
                            None,
                            Box::pin(Self::open_on(
                                process,
                                &base_config,
                                guard.clone(),
                                events,
                                false,
                                extra_env,
                                None,
                                None,
                            )),
                        ),
                    ),
                ),
            )
            .await?;
            base.mark_subagent();
            base.set_primer(crate::primer::prompt_block(primer));
            tokio::time::timeout(FORK_BASE_TIMEOUT, base.prompt(FORK_BASE_PROMPT))
                .await
                .map_err(|_| anyhow!("fork base prompt timed out"))??;
            Ok::<_, anyhow::Error>(base)
        }
        .await;
        match warmed {
            Ok(base) => {
                let sid = base.session_id.clone();
                base.hand_over_to_process();
                *slot = Some((primer.hash.clone(), sid.clone()));
                Some(sid)
            }
            Err(err) => {
                process.fork_disabled.store(true, Ordering::SeqCst);
                usage::tracker().record_fork(false);
                tracing::warn!(target: "mh::acp", "primer fork_fallback: base session failed: {err:#}");
                if !harness_core::console::owned() {
                    eprintln!("[primer] fork_fallback: base session failed: {err:#}");
                }
                None
            }
        }
    }

    /// Keeps the session routed and its MCP bridge alive for as long as the process lives.
    fn hand_over_to_process(mut self) {
        if let Some(process) = self.process.take() {
            process.adopt_tasks(self.tasks.drain(..));
        }
    }

    /// Opens (or resumes / forks) one session on an initialized ACP process.
    #[allow(clippy::too_many_arguments)]
    async fn open_on(
        process: &Arc<AcpProcess>,
        config: &HarnessConfig,
        guard: WorkspaceGuard,
        events: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
        extra_env: &[(String, String)],
        advisor: Option<crate::fleet::proto::AdvisorPolicy>,
        fork_from: Option<&str>,
    ) -> Result<Self> {
        let rpc = process.rpc.clone();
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
        let canonical_tools = effective_allowed_tools(config);
        let context = subagent_broker::current_escalation_context();
        let tg_reply = crate::tools::tg_reply::current_tg_reply();
        let knowledge = crate::tools::knowledge::current_knowledge_sink();
        let bug_sink = crate::tools::bug_report::current_bug_sink();
        let inbox = crate::tools::inbox::current_inbox();
        let mut extra_tools = session_extra_tools(config, extra_env, context.is_some());
        offer_container_run(config, &mut extra_tools, &guard);
        offer_web_tools(config, extra_env, &mut extra_tools, &guard);
        offer_tg_reply(config, &mut extra_tools, tg_reply.is_some());
        offer_knowledge(config, &mut extra_tools, knowledge.is_some());
        offer_bug_report(config, &mut extra_tools, bug_sink.is_some());
        offer_inbox(config, &mut extra_tools, inbox.is_some());
        let skills = offer_skill_read(
            config,
            &mut extra_tools,
            crate::skills::current_skill_index(),
        );
        let effective_tg_reply = tg_reply.filter(|_| extra_tools.contains(&TELEGRAM_REPLY_TOOL));
        let effective_knowledge = knowledge.filter(|_| extra_tools.contains(&KNOWLEDGE_TOOL));
        let effective_bug_sink = bug_sink.filter(|_| extra_tools.contains(&BUG_REPORT_TOOL));
        let inbox_tool = extra_tools.contains(&INBOX_TOOL);
        let effective_inbox = inbox.filter(|_| subagent_depth > 0 || inbox_tool);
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
            .with_allowed_tools(canonical_tools.clone())
            .with_extra_tools(&extra_tools)
            .with_tg_reply(effective_tg_reply)
            .with_knowledge(effective_knowledge)
            .with_bug_report(effective_bug_sink)
            .with_session_inbox(effective_inbox, inbox_tool)
            .with_escalation_context(context)
            .with_advisor_policy(advisor)
            .with_usage_stats(Arc::clone(&usage))
            .with_account(config.account.clone()),
        );
        if let Some(index) = skills {
            handler.set_skill_index(index);
        }

        let mut tasks = Vec::new();
        let mut mcp_servers = Vec::new();
        let skip_mcp_empty = matches!(canonical_tools.as_deref(), Some([]));
        if !config.disable_mcp && !skip_mcp_empty {
            let exe = std::env::current_exe()
                .context("failed to resolve current mini_harness executable")?;
            let exe_str = exe.to_string_lossy().into_owned();
            let (bridge_addr, bridge_task) = spawn_local_mcp_bridge(Arc::clone(&handler)).await?;
            tasks.push(bridge_task);
            let mut mcp_args = vec![
                "mcp-proxy".to_string(),
                "--connect".to_string(),
                bridge_addr,
            ];
            if let Some(ref tools) = canonical_tools {
                mcp_args.push("--tools".to_string());
                mcp_args.push(tools.join(","));
            }
            let mut mcp_server =
                types::mcp_server_stdio(HARNESS_MCP_SERVER_NAME, &exe_str, mcp_args);
            let mut mcp_env: Vec<(String, String)> = extra_env
                .iter()
                .filter(|(k, _)| k != MCP_EXTRA_TOOLS_ENV)
                .cloned()
                .collect();
            if !extra_tools.is_empty() {
                mcp_env.push((MCP_EXTRA_TOOLS_ENV.to_string(), extra_tools.join(",")));
            }
            if !mcp_env.is_empty()
                && let Some(obj) = mcp_server.as_object_mut()
            {
                let env_arr: Vec<Value> = mcp_env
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
        let timeout_dur = startup_timeout(&process.program);

        let open_guard = process.open_lock.lock().await;
        let mut route = OpeningRoute::begin(&process.router, &handler);
        if let Some(resume) = config.resume_session.as_deref() {
            route.expect(
                history
                    .resolve_session_id(resume)
                    .unwrap_or_else(|_| resume.to_string()),
            );
        }
        let mut forked = false;
        let mut opened = None;
        if let Some(base_sid) = fork_from {
            let params = types::fork_session_params(
                base_sid,
                &cwd_str,
                mcp_servers.clone(),
                session_meta.clone(),
            );
            let attempt =
                tokio::time::timeout(timeout_dur, rpc.request("session/fork", params)).await;
            let failure = match attempt {
                Ok(Ok(res)) => match res.get("sessionId").and_then(Value::as_str) {
                    Some(sid) => {
                        forked = true;
                        opened = Some(Ok(Ok(OpenedSession {
                            session_id: sid.to_string(),
                            sess_res: res.clone(),
                            restored_entries: Vec::new(),
                            resumed_mode: None,
                            pending_replay: None,
                        })));
                        None
                    }
                    None => Some("response missing sessionId".to_string()),
                },
                Ok(Err(err)) => Some(err.to_string()),
                Err(_) => Some("timed out".to_string()),
            };
            usage::tracker().record_fork(forked);
            if let Some(reason) = failure {
                process.fork_disabled.store(true, Ordering::SeqCst);
                let _ = events.send(HarnessEvent::Status(format!(
                    "fork_fallback: session/fork failed ({reason}); using the static primer prefix"
                )));
            }
        }
        let opened = match opened {
            Some(o) => o,
            None => {
                tokio::time::timeout(
                    timeout_dur,
                    open_or_resume_session(
                        &rpc,
                        &history,
                        config.resume_session.as_deref(),
                        &process.init_res,
                        &cwd_str,
                        mcp_servers,
                        session_meta,
                    ),
                )
                .await
            }
        };
        match &opened {
            Ok(Ok(o)) => route.keep(&o.session_id),
            _ => drop(route),
        }
        drop(open_guard);

        let opened = match opened {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                for task in tasks {
                    task.abort();
                }
                return Err(format_startup_error(
                    &process.program,
                    &process.args,
                    err,
                    &process.stderr_tail,
                )
                .await);
            }
            Err(_) => {
                for task in tasks {
                    task.abort();
                }
                let err = anyhow!(
                    "timed out after {}s waiting for ACP session/new",
                    timeout_dur.as_secs()
                );
                return Err(format_startup_error(
                    &process.program,
                    &process.args,
                    err,
                    &process.stderr_tail,
                )
                .await);
            }
        };
        if config.resume_session.is_some() {
            if opened.resumed_mode == Some("native session/load") {
                tokio::task::yield_now().await;
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            handler.set_suppress_replay(false);
        }
        process.starting_up.store(false, Ordering::Relaxed);

        *active_sid.write().await = opened.session_id.clone();
        let parsed_models = merge_backend_models(
            types::parse_session_models(&opened.sess_res),
            config.backend,
        );
        *models.write().await = parsed_models;

        let account = config.account.clone();
        if let Some(name) = account.as_deref() {
            match AccountStore::open_default() {
                Ok(store) => {
                    if let Err(err) = accounts::bind_session(&store, &opened.session_id, name) {
                        tracing::warn!(target: "mh::acp", "account bind failed: {err:#}");
                    }
                }
                Err(err) => {
                    tracing::warn!(target: "mh::acp", "account store unavailable: {err:#}");
                }
            }
            if !cfg!(test)
                && accounts::AccountBackend::from_preset(config.backend)
                    == Some(accounts::AccountBackend::Agy)
            {
                let purpose = crate::agy_store::current_session_purpose().unwrap_or_else(|| {
                    if subagent_depth > 0 {
                        crate::agy_store::SessionPurpose::Subagent
                    } else if interactive {
                        crate::agy_store::SessionPurpose::Ui(String::new())
                    } else {
                        crate::agy_store::SessionPurpose::Oneshot
                    }
                });
                let now = crate::agy_store::now_secs();
                match crate::agy_store::AgyLedger::open_default() {
                    Ok(ledger) => {
                        let res = if opened.resumed_mode == Some("native session/load") {
                            ledger.touch(&opened.session_id, now).map(|_| ())
                        } else {
                            let entry = crate::agy_store::LedgerEntry::new(
                                &opened.session_id,
                                name,
                                &purpose,
                                now,
                            );
                            ledger.record(&entry)
                        };
                        if let Err(err) = res {
                            tracing::warn!(target: "mh::acp", "agy ledger record failed: {err:#}");
                        }
                    }
                    Err(err) => {
                        tracing::warn!(target: "mh::acp", "agy ledger unavailable: {err:#}");
                    }
                }
            }
        }
        let mut session = Self {
            rpc,
            session_id: opened.session_id,
            agent_name: process.agent_name.clone(),
            account: handler.account_handle(),
            _account_lease: None,
            billed_cost: std::sync::Mutex::new(0.0),
            backend: config.backend,
            permission_mode,
            models,
            allow_agent_tools: config.allow_agent_tools,
            interactive,
            allowed_tools: canonical_tools,
            extra_tools,
            // A fork inherits the base conversation, including the directive and primer.
            first_turn: AtomicBool::new(!forked),
            process: Some(Arc::clone(process)),
            slot: Slot::Private,
            handler: Arc::clone(&handler),
            tasks,
            primer: std::sync::Mutex::new(None),
            skill_block: std::sync::Mutex::new(None),
            forked,
            in_flight: AtomicBool::new(false),
            subagent_usage: AtomicBool::new(false),
            auto_drain_inbox: AtomicBool::new(true),
            history,
            persist_history: config.persist_history,
            turn_assistant_buf,
            restored_entries: opened.restored_entries,
            resumed_mode: opened.resumed_mode,
            pending_replay_context: Mutex::new(opened.pending_replay),
            model_selection_error: None,
            model_fallback_note: None,
            reasoning_selection_error: None,
            remote_workspace: None,
            events: events.clone(),
            was_plan: AtomicBool::new(false),
            advisor_runtime: handler.advisor_runtime(),
            modes: std::sync::Mutex::new(types::parse_session_modes(&opened.sess_res)),
            mode_before_plan: std::sync::Mutex::new(None),
            usage,
        };

        if config.backend == BackendPreset::Codex {
            let mode = codex_mode_for(config.permission);
            session
                .rpc
                .request(
                    "session/set_mode",
                    types::set_mode_params(&session.session_id, mode),
                )
                .await
                .context("could not set Codex session mode")?;
            session
                .modes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .current = Some(mode.into());
        }

        let effective_reasoning = Box::pin(apply_requested_model(
            &mut session,
            config.model.as_deref(),
            config.reasoning.as_deref(),
            config.role_fallback.as_deref(),
            &events,
        ))
        .await;
        apply_requested_reasoning(&mut session, effective_reasoning.as_deref(), &events).await;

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
            ..Default::default()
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
            ..Default::default()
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

        let canonical_tools = effective_allowed_tools(config);
        let context = subagent_broker::current_escalation_context();
        let tg_reply = crate::tools::tg_reply::current_tg_reply();
        let knowledge = crate::tools::knowledge::current_knowledge_sink();
        let bug_sink = crate::tools::bug_report::current_bug_sink();
        let inbox = crate::tools::inbox::current_inbox();
        let mut extra_tools = session_extra_tools(config, &[], context.is_some());
        offer_remote_web_tools(config, &mut extra_tools, &guard, target.role.as_deref());
        offer_tg_reply(config, &mut extra_tools, tg_reply.is_some());
        offer_knowledge(config, &mut extra_tools, knowledge.is_some());
        offer_bug_report(config, &mut extra_tools, bug_sink.is_some());
        offer_inbox(config, &mut extra_tools, inbox.is_some());
        offer_remote_skill_read(
            config,
            &mut extra_tools,
            crate::skills::current_skill_index().as_deref(),
        );
        // A confined task cannot be widened, so there is nothing to request.
        if guard.confined() {
            extra_tools.retain(|t| *t != crate::tools::SCOPE_REQUEST_TOOL);
        }
        let effective_tg_reply = tg_reply.filter(|_| extra_tools.contains(&TELEGRAM_REPLY_TOOL));
        let effective_knowledge = knowledge.filter(|_| extra_tools.contains(&KNOWLEDGE_TOOL));
        let effective_bug_sink = bug_sink.filter(|_| extra_tools.contains(&BUG_REPORT_TOOL));
        let inbox_tool = extra_tools.contains(&INBOX_TOOL);
        let effective_inbox = inbox.filter(|_| subagent_depth > 0 || inbox_tool);
        let client_cwd = guard.root().to_string_lossy().into_owned();
        let mut hello = json!({
            "type": "hello",
            "token": &target.token,
            "backend": backend_override,
            "cwd": &client_cwd,
        });
        if let Some(obj) = hello.as_object_mut() {
            if let Some(ref tools) = canonical_tools {
                obj.insert("tools".to_string(), json!(tools));
            }
            // `tools` only accepts built-in names; opt-in tools travel separately.
            if !extra_tools.is_empty() {
                obj.insert("extra_tools".to_string(), json!(extra_tools));
            }
            if let Some(ref ft) = target.fleet {
                obj.insert("fleet_task".to_string(), json!(ft.task_id));
                obj.insert("ticket".to_string(), json!(ft.ticket));
            }
            if let Some(ref role) = target.role {
                obj.insert("role".to_string(), json!(role));
            }
            if let Some(ref model) = config.model {
                obj.insert("model".to_string(), json!(model));
            }
            if let Some(ref reasoning) = config.reasoning {
                obj.insert("reasoning".to_string(), json!(reasoning));
            }
            if let Some(ref account) = config.account {
                obj.insert("account".to_string(), json!(account));
            }
            if let Some(ref parent_account) = target.parent_account {
                obj.insert("parent_account".to_string(), json!(parent_account));
            }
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
        #[derive(serde::Deserialize)]
        struct WelcomeMessage {
            #[serde(rename = "type")]
            msg_type: String,
            #[serde(default)]
            ok: Option<bool>,
            #[serde(default)]
            error: Option<String>,
            #[serde(default)]
            backend: Option<String>,
            #[serde(default)]
            model: Option<String>,
            #[serde(default)]
            reasoning: Option<String>,
            #[serde(default)]
            role: Option<String>,
            #[serde(default)]
            role_fallback: Option<String>,
            #[serde(default)]
            role_note: Option<String>,
            #[serde(default)]
            account: Option<String>,
        }
        let clean_opt = |v: Option<String>| -> Option<String> {
            v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        };
        let welcome: WelcomeMessage = serde_json::from_str(welcome_line.trim())
            .context("invalid welcome handshake JSON from remote server")?;
        if welcome.msg_type != "welcome" || welcome.ok != Some(true) {
            let err_msg = welcome.error.as_deref().unwrap_or("handshake rejected");
            return Err(anyhow!("remote handshake failed: {err_msg}"));
        }
        let welcome_backend = match clean_opt(welcome.backend) {
            Some(raw) => Some(
                crate::config::parse_backend_name(&raw)
                    .with_context(|| format!("invalid backend `{raw}` in remote welcome"))?,
            ),
            None => None,
        };
        let welcome_model = clean_opt(welcome.model);
        let welcome_reasoning = clean_opt(welcome.reasoning);
        let _welcome_role = clean_opt(welcome.role);
        let welcome_role_fallback = clean_opt(welcome.role_fallback);
        let welcome_role_note = clean_opt(welcome.role_note);
        let welcome_account = clean_opt(welcome.account);
        if let Some(note) = welcome_role_note {
            let _ = events.send(HarnessEvent::Status(note));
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
        let mut child_remote_target = target.clone();
        child_remote_target.role = None;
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
            .with_allowed_tools(canonical_tools.clone())
            .with_extra_tools(&extra_tools)
            .with_tg_reply(effective_tg_reply)
            .with_knowledge(effective_knowledge)
            .with_bug_report(effective_bug_sink)
            .with_session_inbox(effective_inbox, inbox_tool)
            .with_escalation_context(context)
            .with_remote_target(Some(child_remote_target))
            .with_advisor_policy(target.advisor.clone())
            .with_usage_stats(Arc::clone(&usage))
            .with_account(welcome_account),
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

        let backend = welcome_backend
            .or(backend_override)
            .unwrap_or(config.backend);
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
            account: handler.account_handle(),
            _account_lease: None,
            billed_cost: std::sync::Mutex::new(0.0),
            permission_mode,
            models,
            allow_agent_tools: config.allow_agent_tools,
            interactive,
            allowed_tools: canonical_tools,
            extra_tools,
            first_turn: AtomicBool::new(true),
            process: None,
            slot: Slot::Private,
            handler: Arc::clone(&handler),
            tasks,
            primer: std::sync::Mutex::new(None),
            skill_block: std::sync::Mutex::new(None),
            forked: false,
            in_flight: AtomicBool::new(false),
            subagent_usage: AtomicBool::new(false),
            auto_drain_inbox: AtomicBool::new(true),
            history,
            persist_history: config.persist_history,
            turn_assistant_buf,
            restored_entries: opened.restored_entries,
            resumed_mode: opened.resumed_mode,
            pending_replay_context: Mutex::new(opened.pending_replay),
            model_selection_error: None,
            model_fallback_note: None,
            reasoning_selection_error: None,
            remote_workspace: Some(client_cwd),
            events: events.clone(),
            was_plan: AtomicBool::new(false),
            advisor_runtime: handler.advisor_runtime(),
            modes: std::sync::Mutex::new(types::parse_session_modes(&opened.sess_res)),
            mode_before_plan: std::sync::Mutex::new(None),
            usage,
        };

        let requested_model = welcome_model.as_deref().or(config.model.as_deref());
        let requested_reasoning = welcome_reasoning.as_deref().or(config.reasoning.as_deref());
        let requested_role_fallback = welcome_role_fallback
            .as_deref()
            .or(config.role_fallback.as_deref());
        let effective_reasoning = Box::pin(apply_requested_model(
            &mut session,
            requested_model,
            requested_reasoning,
            requested_role_fallback,
            &events,
        ))
        .await;
        apply_requested_reasoning(&mut session, effective_reasoning.as_deref(), &events).await;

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

    pub fn allowed_tools(&self) -> Option<&[String]> {
        self.allowed_tools.as_deref()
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

    pub fn model_fallback_note(&self) -> Option<&str> {
        self.model_fallback_note.as_deref()
    }

    pub fn reasoning_selection_error(&self) -> Option<&str> {
        self.reasoning_selection_error.as_deref()
    }

    /// Name of the account this session is billed to, when one was selected.
    pub fn account(&self) -> Option<String> {
        self.account
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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

    /// Puts `block` in front of the next first-turn prompt (project primer, C15).
    pub fn set_primer(&self, block: String) {
        *self.primer.lock().unwrap_or_else(|e| e.into_inner()) = Some(block);
    }

    /// Serves `index` through `skill_read` and puts `block` after the primer on the first turn
    /// (pass an empty block when the prompt already carries it). Ignored unless the session was
    /// opened inside [`crate::skills::with_skill_index`], which is what advertises the tool.
    pub fn set_skill_index(&self, index: Arc<SkillIndex>, block: String) {
        if !self.has_skill_read() {
            return;
        }
        let (index, block) = if self.extra_tools.contains(&DESIGN_EDIT_TOOL) {
            let filtered = Arc::new(index.without_tier(SkillTier::Repo));
            let block = if block.is_empty() {
                block
            } else {
                crate::skills::render_index(&filtered, "")
            };
            (filtered, block)
        } else {
            (index, block)
        };
        self.handler.set_skill_index(index);
        *self.skill_block.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(block).filter(|b| !b.is_empty());
    }

    /// True when this session was offered `skill_read`.
    pub fn has_skill_read(&self) -> bool {
        self.extra_tools.contains(&SKILL_READ_TOOL)
    }

    /// True when this session exposes `telegram_reply`.
    pub fn has_tg_reply(&self) -> bool {
        self.extra_tools.contains(&TELEGRAM_REPLY_TOOL) && self.handler.has_tg_reply()
    }

    /// True when this session exposes `knowledge`.
    pub fn has_knowledge(&self) -> bool {
        self.extra_tools.contains(&KNOWLEDGE_TOOL) && self.handler.has_knowledge()
    }

    /// True when this session exposes `bug_report`.
    pub fn has_bug_report(&self) -> bool {
        self.extra_tools.contains(&BUG_REPORT_TOOL) && self.handler.has_bug_report()
    }

    /// Replaces the bug sink of a parked session, so it never reports with another task's ticket.
    pub(crate) fn set_bug_sink(&self, sink: Option<Arc<dyn crate::tools::BugSink>>) {
        self.handler.set_bug_sink(sink);
    }

    /// True when this session exposes `inbox` and mid-turn steer injection.
    pub fn has_inbox(&self) -> bool {
        self.extra_tools.contains(&INBOX_TOOL) && self.handler.has_inbox()
    }

    /// Returns the attached [`AgentInbox`], if any.
    pub fn inbox(&self) -> Option<Arc<AgentInbox>> {
        self.handler.inbox()
    }

    /// Controls whether `prompt_with_blocks` automatically drains unread inbox messages into
    /// continuation turns before returning.
    pub fn set_auto_drain_inbox(&self, enabled: bool) {
        self.auto_drain_inbox.store(enabled, Ordering::SeqCst);
    }

    /// Enables top-level (`broker_task == 0`) session inbox interrupt and delivery support.
    pub fn enable_inbox_interrupt(&self) {
        self.handler.enable_inbox_interrupt();
    }

    /// Disables top-level (`broker_task == 0`) session inbox interrupt and delivery support.
    pub fn disable_inbox_interrupt(&self) {
        self.handler.disable_inbox_interrupt();
    }

    /// Detaches any session [`AgentInbox`] and resets interrupt state before shutdown or pooling.
    pub fn clear_session_inbox(&self) {
        self.handler.clear_session_inbox();
    }

    /// Weak handle to this session's [`CallbackHandler`] for out-of-band session inbox delivery.
    pub fn handler_weak(&self) -> std::sync::Weak<CallbackHandler> {
        Arc::downgrade(&self.handler)
    }

    /// Provenance: ids of the skills loaded by this session.
    pub fn skills_read(&self) -> Vec<String> {
        self.handler.skills_read()
    }

    /// True when the session was created with `session/fork` from a primer-warmed base.
    pub fn forked(&self) -> bool {
        self.forked
    }

    /// Attributes subagent calls made by this session to broker task `id` (C13).
    pub fn set_broker_task(&self, id: u64) {
        self.handler.set_broker_task(id);
    }

    pub(crate) fn bind_broker_inbox(&self, task_id: u64, broker: &subagent_broker::Broker) {
        if let Some(inbox) = self.inbox() {
            broker.bind_session_inbox(task_id, inbox, Arc::downgrade(&self.handler));
        }
    }

    /// Workspace guard this session's tools run under.
    pub fn guard(&self) -> &WorkspaceGuard {
        self.handler.guard()
    }

    /// Routes this session's escalations as a subagent task.
    pub fn set_escalation(&self, binding: subagent_broker::EscalationBinding) {
        self.handler.set_escalation(binding);
    }

    /// Slot receiving this session's `design_review` / `design_edit` call.
    pub fn set_design_capture(&self, capture: Option<Arc<crate::tools::design::DesignCapture>>) {
        self.handler.set_design_capture(capture);
    }

    /// Accounts this session's usage as subagent usage.
    pub fn mark_subagent(&self) {
        self.subagent_usage.store(true, Ordering::SeqCst);
    }

    /// Stops this session's browser container, if one is running.
    pub async fn close_browser(&self) {
        self.handler.close_browser().await;
    }

    /// Frees the process slot while the session waits for a possible resume.
    pub fn park(&mut self) {
        self.disable_inbox_interrupt();
        if matches!(self.slot, Slot::Leased(_))
            && let Slot::Leased(lease) = std::mem::replace(&mut self.slot, Slot::Private)
        {
            self.slot = Slot::Parked(lease.park());
            // A parked session holds no account slot until it is resumed.
            self._account_lease = None;
        }
    }

    /// Re-takes a slot for a parked session; `false` means the session cannot be resumed here.
    pub fn unpark(&mut self) -> bool {
        match std::mem::replace(&mut self.slot, Slot::Private) {
            Slot::Parked(parked) => match parked.unpark() {
                Some(lease) => {
                    self.slot = Slot::Leased(lease);
                    true
                }
                None => {
                    // The process is shared: `shutdown` must not kill it.
                    self.detach();
                    self.process = None;
                    for task in self.tasks.drain(..) {
                        task.abort();
                    }
                    false
                }
            },
            other => {
                self.slot = other;
                self.process
                    .as_ref()
                    .is_none_or(|p| subagent_pool::Warm::is_alive(p.as_ref()))
            }
        }
    }

    /// Stops the pool from giving this session's process further work (after a failure).
    pub fn discard_process(&self) {
        if let Slot::Leased(lease) = &self.slot {
            lease.discard();
        }
    }

    /// Cancels a dropped in-flight turn and stops routing messages to this session.
    fn detach(&mut self) {
        if self.in_flight.swap(false, Ordering::SeqCst) {
            let _ = self
                .rpc
                .notify_sync("session/cancel", json!({ "sessionId": self.session_id }));
        }
        if let Some(process) = &self.process {
            process.router.unregister(&self.session_id, &self.handler);
        }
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
        self.prompt_with_blocks(text, Vec::new()).await
    }

    /// Like [`Self::prompt`] with extra ACP content blocks (images, audio, resources).
    pub async fn prompt_with_blocks(&self, text: &str, blocks: Vec<Value>) -> Result<String> {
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
        if was_plan != now_plan && self.backend != BackendPreset::Codex {
            self.sync_native_plan_mode(now_plan).await;
        }
        if self.first_turn.swap(false, Ordering::SeqCst) {
            if !self.allow_agent_tools {
                prompt_text.push_str(&strict_tools_directive_with_extras(
                    self.allowed_tools.as_deref(),
                    &self.extra_tools,
                ));
            }
            if let Some(primer) = self.primer.lock().unwrap_or_else(|e| e.into_inner()).take() {
                prompt_text.push_str(&primer);
            }
            if let Some(block) = self
                .skill_block
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                prompt_text.push_str(&block);
            }
            if let Some(ref client_ws) = self.remote_workspace
                && self.resumed_mode != Some("native session/load")
            {
                prompt_text.push_str(&remote_workspace_notice(
                    client_ws,
                    self.allowed_tools.as_deref(),
                    &self.extra_tools,
                ));
            }
            if let Some(directive) = progress_directive(
                self.interactive,
                self.allow_agent_tools,
                now_plan,
                self.forked,
            ) {
                prompt_text.push_str(directive);
            }
        }
        prompt_text.push_str(plan_prompt_prefix(was_plan, now_plan));
        if let Some(replay) = self.pending_replay_context.lock().await.take()
            && !replay.is_empty()
        {
            prompt_text.push_str(&replay);
        }
        prompt_text.push_str(text);
        let mut stop_reason = self.send_prompt(&prompt_text, blocks).await?;
        // Post-turn auto-drain hook: if the agent finished without reading newly arrived inbox
        // messages, automatically run a continuation turn so no message is lost.
        const MAX_AUTO_DRAIN_TURNS: usize = 8;
        if self.auto_drain_inbox.load(Ordering::SeqCst) {
            let mut drained = 0;
            while let Some(follow_up) = self.handler.take_inbox_follow_up(
                drained < MAX_AUTO_DRAIN_TURNS && !stop_reason.eq_ignore_ascii_case("cancelled"),
            ) {
                drained += 1;
                let current_model = self.models.read().await.current_model.clone();
                if self.persist_history {
                    let _ = self.history.append_turn(
                        &self.session_id,
                        "user",
                        &follow_up,
                        current_model.as_deref(),
                    );
                }
                *self.turn_assistant_buf.lock().await = String::new();
                stop_reason = self.send_prompt(&follow_up, Vec::new()).await?;
            }
        }
        Ok(stop_reason)
    }

    /// Sends an agent slash command (e.g. `/compact`) byte-for-byte: nothing may precede it.
    /// Fails when the session has no conversation of its own on the agent side yet.
    pub async fn run_agent_command(&self, command: &str) -> Result<String> {
        if !self.has_prior_turns() || self.pending_replay_context.lock().await.is_some() {
            anyhow::bail!("the agent holds no conversation for this session yet");
        }
        *self.turn_assistant_buf.lock().await = String::new();
        self.send_prompt(command, Vec::new()).await
    }

    /// One `session/prompt` turn with history and usage accounting.
    async fn send_prompt(&self, prompt_text: &str, blocks: Vec<Value>) -> Result<String> {
        self.in_flight.store(true, Ordering::SeqCst);
        let mut params = types::prompt_params(&self.session_id, prompt_text);
        if let Some(prompt) = params.get_mut("prompt").and_then(Value::as_array_mut) {
            prompt.extend(blocks);
        }
        let request = self.rpc.request("session/prompt", params);
        let rpc_res = if let Some(interrupt) = self.handler.open_inbox_turn() {
            tokio::pin!(request);
            tokio::select! {
                // Poll the prompt first so a concurrent interrupt cannot send cancel ahead of it.
                biased;
                result = &mut request => result,
                () = interrupt.notified() => match self.cancel().await {
                    Ok(()) => request.await,
                    Err(err) => Err(err),
                },
            }
        } else {
            request.await
        };
        self.in_flight.store(false, Ordering::SeqCst);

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

        let is_remote = self.remote_workspace.is_some();
        let res = match rpc_res {
            Ok(res) => res,
            Err(err) => {
                if !is_remote {
                    let account = self.account();
                    note_account_failure(account.as_deref(), &err);
                }
                return Err(err);
            }
        };
        let turn_usage = types::parse_prompt_usage(&res);
        let kind = if self.subagent_usage.load(Ordering::SeqCst) {
            UsageKind::Subagent
        } else {
            UsageKind::Session
        };
        let model = self.models.read().await.current_model.clone();
        usage::tracker().record_turn(
            &self.session_id,
            kind,
            self.backend_id(),
            model.as_deref().unwrap_or("default"),
            turn_usage,
        );
        if let Some(u) = turn_usage {
            self.usage
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_turn(u);
        }
        let account = self.account();
        if !is_remote && let Some(name) = account.as_deref() {
            let total = self
                .usage
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cost_usd
                .unwrap_or(0.0);
            let delta = {
                let mut billed = self.billed_cost.lock().unwrap_or_else(|e| e.into_inner());
                let delta = total - *billed;
                *billed = (*billed).max(total);
                (delta > 0.0).then_some(delta)
            };
            if let Ok(store) = AccountStore::open_default() {
                accounts::record_turn(&store, name, turn_usage, delta);
            }
        }

        // An agy quota warning arrives as a normal, successful turn: record the cooldown so the
        // next launch (a fresh process too) avoids this account, and surface it as an error.
        if accounts::AccountBackend::from_preset(self.backend)
            .is_some_and(|family| accounts::family_for(family).spec().in_band_quota_warnings)
            && let Some(warning) = accounts::in_band_quota_warning_text(&assistant_text)
        {
            if !is_remote
                && let (Some(name), Ok(store)) =
                    (account.as_deref(), AccountStore::open_for_runtime())
            {
                let active_model = self.models.read().await.current_model.clone();
                accounts::note_failure_for_model(&store, name, active_model.as_deref(), warning);
                if let Some(family) = accounts::AccountBackend::from_preset(self.backend) {
                    accounts::mark_session_quota_group_exhausted(
                        &store,
                        name,
                        family,
                        active_model.as_deref(),
                        accounts::parse_reset_time_now(warning),
                    );
                }
            }
            let status_msg = match (is_remote, account.as_deref()) {
                (true, Some(name)) => {
                    format!("Remote account `{name}` hit an in-band quota limit: {warning}")
                }
                (false, Some(name)) => format!(
                    "Account `{name}` hit an in-band quota limit; cooldown recorded: {warning}"
                ),
                (_, None) => format!("Agent hit an in-band quota limit: {warning}"),
            };
            let _ = self.events.send(HarnessEvent::Status(status_msg));
            return Err(anyhow::Error::new(accounts::InBandQuotaError {
                account,
                warning: warning.to_string(),
            }));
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

    /// Ends the session. A private process is killed; a pooled one stays warm.
    pub async fn shutdown(&mut self) {
        self.close_browser().await;
        self.shutdown_advisor().await;
        self.detach();
        for task in self.tasks.drain(..) {
            task.abort();
        }
        let process = self.process.take();
        let is_remote = process.is_none() && self.remote_workspace.is_some();
        match std::mem::replace(&mut self.slot, Slot::Private) {
            Slot::Leased(lease) => lease.release().await,
            Slot::Parked(parked) => drop(parked),
            Slot::Private => {
                if let Some(process) = process {
                    process.terminate().await;
                    self.rpc.close();
                } else if is_remote {
                    // Explicitly tear down the remote RPC transport and await task exit so the
                    // server observes EOF and releases the TicketSlotGuard before reconnect.
                    self.rpc.close_and_wait().await;
                }
            }
        }
    }
}

impl Drop for AcpSession {
    /// Covers aborted runs: cancel the turn and free the slot, keeping a pooled process warm.
    fn drop(&mut self) {
        // A handed-over fork base session has no process and no remote workspace and must stay routed.
        if self.process.is_some() {
            self.detach();
            for task in &self.tasks {
                task.abort();
            }
        } else if self.remote_workspace.is_some() {
            for task in &self.tasks {
                task.abort();
            }
            self.rpc.close();
        }
    }
}

/// Returns `true` when an error from [`AcpSession::connect_remote_target`] represents a transient
/// remote `busy` handshake rejection (e.g. while an aborted/previous remote slot is still settling).
pub fn is_transient_remote_busy_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("remote handshake failed: busy")
}

/// Returns the effective `allowed_tools` list for a session, collapsing `--no-mcp` to `Some([])`.
fn effective_allowed_tools(config: &HarnessConfig) -> Option<Vec<String>> {
    if config.disable_mcp {
        Some(Vec::new())
    } else {
        config.canonical_allowed_tools()
    }
}

fn requested_extra_tools(extra_env: &[(String, String)]) -> Vec<&'static str> {
    extra_env
        .iter()
        .find(|(k, _)| k == MCP_EXTRA_TOOLS_ENV)
        .map(|(_, v)| parse_extra_tools(v))
        .unwrap_or_default()
}

fn extra_descriptor_for_offer(offer: AgentOffer) -> Option<&'static AgentToolDescriptor> {
    AGENT_TOOL_DESCRIPTORS
        .iter()
        .find(|descriptor| descriptor.offer == offer && descriptor.is_extra())
}

fn has_offer(tools: &[&str], offer: AgentOffer) -> bool {
    tools
        .iter()
        .filter_map(|name| agent_tool_descriptor(name))
        .any(|descriptor| descriptor.offer == offer)
}

fn is_design_session(tools: &[&str]) -> bool {
    has_offer(tools, AgentOffer::RequestedDesignReview)
        || has_offer(tools, AgentOffer::RequestedDesignEdit)
}

fn extra_allowed_in_mode(descriptor: &AgentToolDescriptor, mode: PermissionMode) -> bool {
    match descriptor.access {
        AgentAccess::Extra { plan_allowed } => plan_allowed || mode != PermissionMode::Plan,
        _ => false,
    }
}

/// Initial extras come from the session environment or its escalation context. The remaining
/// offer kinds require additional session resources or project policy checks.
fn session_extra_tools(
    config: &HarnessConfig,
    extra_env: &[(String, String)],
    has_context: bool,
) -> Vec<&'static str> {
    if config.disable_mcp {
        return Vec::new();
    }
    let requested = requested_extra_tools(extra_env);
    let can_act = config.canonical_allowed_tools().is_none_or(|list| {
        list.iter()
            .any(|t| matches!(t.as_str(), "edit" | "shell" | "subagent"))
    });
    let is_design = is_design_session(&requested);
    AGENT_TOOL_DESCRIPTORS
        .iter()
        .filter(|descriptor| extra_allowed_in_mode(descriptor, config.permission))
        .filter(|descriptor| match descriptor.offer {
            AgentOffer::ScopeRequest => {
                can_act && !is_design && (has_context || requested.contains(&descriptor.name))
            }
            AgentOffer::RequestedDesignReview | AgentOffer::RequestedDesignEdit => {
                requested.contains(&descriptor.name)
            }
            _ => false,
        })
        .map(|descriptor| descriptor.name)
        .collect()
}

/// Attached session resources are independent of the environment requests.
fn offer_attached_tool(
    config: &HarnessConfig,
    tools: &mut Vec<&'static str>,
    offer: AgentOffer,
    attached: bool,
) {
    let Some(descriptor) = extra_descriptor_for_offer(offer) else {
        return;
    };
    tools.retain(|t| *t != descriptor.name);
    if attached
        && extra_allowed_in_mode(descriptor, config.permission)
        && !matches!(effective_allowed_tools(config).as_deref(), Some([]))
        && !is_design_session(tools)
    {
        tools.push(descriptor.name);
    }
}

fn offer_tg_reply(config: &HarnessConfig, tools: &mut Vec<&'static str>, has_tg_reply: bool) {
    offer_attached_tool(config, tools, AgentOffer::TelegramSink, has_tg_reply);
}

fn offer_knowledge(config: &HarnessConfig, tools: &mut Vec<&'static str>, has_knowledge: bool) {
    offer_attached_tool(config, tools, AgentOffer::KnowledgeSink, has_knowledge);
}

fn offer_bug_report(config: &HarnessConfig, tools: &mut Vec<&'static str>, has_bug_sink: bool) {
    offer_attached_tool(config, tools, AgentOffer::BugSink, has_bug_sink);
}

fn offer_inbox(config: &HarnessConfig, tools: &mut Vec<&'static str>, has_inbox: bool) {
    offer_attached_tool(config, tools, AgentOffer::SessionInbox, has_inbox);
}

/// Local sessions need shell access and a project policy that permits containers.
fn offer_container_run(
    config: &HarnessConfig,
    tools: &mut Vec<&'static str>,
    guard: &WorkspaceGuard,
) {
    let Some(descriptor) = extra_descriptor_for_offer(AgentOffer::LocalContainerPolicy) else {
        return;
    };
    let can_execute =
        effective_allowed_tools(config).is_none_or(|list| list.iter().any(|t| t == "shell"));
    if can_execute
        && !is_design_session(tools)
        && extra_allowed_in_mode(descriptor, config.permission)
        && guard.scope().podman_policy() != PodmanPolicy::Off
    {
        tools.push(descriptor.name);
    }
}

/// Local web offers require project network policy plus shell access or an explicit request.
/// Browser also requires the container policy and brings scope_request for obtaining its grant.
fn offer_web_tools(
    config: &HarnessConfig,
    extra_env: &[(String, String)],
    tools: &mut Vec<&'static str>,
    guard: &WorkspaceGuard,
) {
    offer_session_web_tools(
        config,
        tools,
        guard,
        &requested_extra_tools(extra_env),
        true,
    );
}

fn offer_remote_web_tools(
    config: &HarnessConfig,
    tools: &mut Vec<&'static str>,
    guard: &WorkspaceGuard,
    role: Option<&str>,
) {
    if guard.confined() {
        return;
    }
    let requested: &[&str] = if role.is_some_and(|role| split_role_spec(role).0 == ROLE_RESEARCH) {
        &[WEB_SEARCH_TOOL, WEB_FETCH_TOOL]
    } else {
        &[]
    };
    offer_session_web_tools(config, tools, guard, requested, false);
}

fn offer_session_web_tools(
    config: &HarnessConfig,
    tools: &mut Vec<&'static str>,
    guard: &WorkspaceGuard,
    requested: &[&str],
    offer_browser: bool,
) {
    let allowed = effective_allowed_tools(config);
    if matches!(allowed.as_deref(), Some([]))
        || is_design_session(tools)
        || guard.scope().net_policy() == NetPolicy::Off
    {
        return;
    }
    let can_execute = allowed.is_none_or(|list| list.iter().any(|t| t == SHELL_TOOL));
    for descriptor in AGENT_TOOL_DESCRIPTORS {
        if !extra_allowed_in_mode(descriptor, config.permission)
            || !(can_execute || requested.contains(&descriptor.name))
        {
            continue;
        }
        match descriptor.offer {
            AgentOffer::LocalWebPolicy => tools.push(descriptor.name),
            AgentOffer::LocalBrowserPolicy
                if offer_browser && guard.scope().podman_policy() != PodmanPolicy::Off =>
            {
                let Some(scope) = extra_descriptor_for_offer(AgentOffer::ScopeRequest) else {
                    continue;
                };
                if !tools.contains(&scope.name) {
                    tools.insert(0, scope.name);
                }
                tools.push(descriptor.name);
            }
            _ => {}
        }
    }
}

/// Adds the local skill offer and returns the index it may serve. A design-edit session sees only
/// non-repo skills, and a design-review session has no skill offer.
fn offer_skill_read(
    config: &HarnessConfig,
    tools: &mut Vec<&'static str>,
    index: Option<Arc<SkillIndex>>,
) -> Option<Arc<SkillIndex>> {
    let descriptor = extra_descriptor_for_offer(AgentOffer::SkillIndex)?;
    tools.retain(|t| *t != descriptor.name);
    if matches!(effective_allowed_tools(config).as_deref(), Some([]))
        || !extra_allowed_in_mode(descriptor, config.permission)
        || has_offer(tools, AgentOffer::RequestedDesignReview)
    {
        return None;
    }
    let mut index = index?;
    if has_offer(tools, AgentOffer::RequestedDesignEdit) {
        index = Arc::new(index.without_tier(SkillTier::Repo));
    }
    if index.is_empty() {
        return None;
    }
    tools.push(descriptor.name);
    Some(index)
}

/// A nonempty index may be advertised in the remote handshake when MCP is enabled.
fn offer_remote_skill_read(
    config: &HarnessConfig,
    tools: &mut Vec<&'static str>,
    index: Option<&SkillIndex>,
) {
    let Some(descriptor) = extra_descriptor_for_offer(AgentOffer::SkillIndex) else {
        return;
    };
    if !config.disable_mcp
        && extra_allowed_in_mode(descriptor, config.permission)
        && index.is_some_and(|index| !index.is_empty())
        && !tools.contains(&descriptor.name)
    {
        tools.push(descriptor.name);
    }
}

/// Codex launches are always bubblewrap-confined (bug 007).
fn confines_codex(backend: BackendPreset) -> bool {
    backend == BackendPreset::Codex
}

/// Whether a warm ACP process may be shared across sessions. Confined Codex processes are
/// private: their secret masks and workspace bind (read-only vs `AutoAll` writable) are fixed
/// at launch, so reuse could serve a stale mask set or the wrong writable boundary.
fn pool_reuse_allowed(backend: BackendPreset) -> bool {
    !confines_codex(backend)
}

/// Turns a confinement failure into a clear, redacted startup error. It is returned straight
/// from `account_launch`, so it never reaches `note_account_failure` (not quota exhaustion).
fn confinement_error(err: anyhow::Error) -> anyhow::Error {
    const PREFIX: &str = "Codex confinement requires working bubblewrap";
    let detail = harness_core::fleet::redact::redact_secrets(&format!("{err:#}"));
    if detail.starts_with(PREFIX) {
        anyhow!("{detail}")
    } else {
        anyhow!("{PREFIX} and a valid Codex profile/workspace: {detail}")
    }
}

/// Chooses the account for one launch and wraps the agent command for it. Without an account
/// store an unpinned launch runs the command unchanged; a pinned account is then an error.
/// Codex plans are then confined under bubblewrap; failure aborts the launch (never unconfined).
async fn account_launch(
    config: &HarnessConfig,
    guard: &WorkspaceGuard,
    program: String,
    args: Vec<String>,
    events: &mpsc::UnboundedSender<HarnessEvent>,
) -> Result<(HarnessConfig, LaunchPlan, Option<AccountLease>)> {
    let parent_account = accounts::current_parent_account();
    let planned = accounts::plan_account_launch(
        config.backend,
        config.model.as_deref(),
        config.account.as_deref(),
        config.resume_session.as_deref(),
        Some(config.cwd.as_path()),
        parent_account.as_deref(),
        program,
        args,
    )
    .await?;
    if let Some(old) = planned.rebound_from.as_deref() {
        let msg = if planned.rebound_cross_backend {
            match planned.account.as_deref() {
                Some(new) => format!(
                    "session was bound to account `{old}` on another backend; continuing on `{}` (`{new}`) with history replay",
                    config.backend
                ),
                None => format!(
                    "session was bound to account `{old}` on another backend; continuing on `{}` with history replay",
                    config.backend
                ),
            }
        } else if let Some(new) = planned.account.as_deref() {
            format!(
                "session was bound to account `{old}`, which is cooling down or out of quota; continuing on `{new}` with history replay"
            )
        } else {
            String::new()
        };
        if !msg.is_empty() {
            let _ = events.send(HarnessEvent::Status(msg));
        }
    }
    let mut plan = planned.plan;
    if confines_codex(config.backend) {
        plan = crate::backends::codex::confine_codex(plan, guard, config.permission)
            .await
            .map_err(confinement_error)?;
    }
    let mut config = config.clone();
    config.account = planned.account;
    Ok((config, plan, planned.lease))
}

/// Records a failed launch or open against the account it was attempted with.
fn note_account_failure(account: Option<&str>, err: &anyhow::Error) {
    if let (Some(name), Ok(store)) = (account, AccountStore::open_default()) {
        accounts::note_failure(&store, name, &format!("{err:#}"));
    }
}

/// Everything fixed when an ACP process is spawned or that must not differ between its sessions.
/// Process-level environment of a local agent CLI. In strict mode OpenCode's own tools are denied:
/// they run inside the CLI without a permission request, outside our guard and sandbox.
/// Project config is skipped because a repository's `opencode.json` could allow them again.
fn agent_process_env(
    config: &HarnessConfig,
    extra_env: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env = extra_env.to_vec();
    if config.backend == BackendPreset::OpenCode && !config.allow_agent_tools {
        // Later rules win. Agent rules outrank the global ones, so both modes are pinned too.
        const RULES: &str = r#"{"*":"deny","mini-harness_*":"allow"}"#;
        env.retain(|(k, _)| {
            k != "OPENCODE_CONFIG_CONTENT" && k != "OPENCODE_DISABLE_PROJECT_CONFIG"
        });
        env.push((
            "OPENCODE_CONFIG_CONTENT".to_string(),
            format!(
                r#"{{"permission":{RULES},"default_agent":"build","agent":{{"build":{{"permission":{RULES}}},"plan":{{"permission":{RULES}}}}}}}"#
            ),
        ));
        env.push((
            "OPENCODE_DISABLE_PROJECT_CONFIG".to_string(),
            "1".to_string(),
        ));
    }
    env
}

fn pool_key_for(
    config: &HarnessConfig,
    cwd: &std::path::Path,
    program: &str,
    args: &[String],
    extra_env: &[(String, String)],
) -> PoolKey {
    use std::hash::{Hash, Hasher};
    let mut env = extra_env.to_vec();
    env.sort();
    let canonical_tools = effective_allowed_tools(config);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (
        program,
        args,
        env,
        config.allow_agent_tools,
        config.allow_outside_workspace,
        config.disable_mcp,
        canonical_tools,
    )
        .hash(&mut hasher);
    PoolKey {
        backend: config.backend.to_string(),
        model: config.model.clone().unwrap_or_default(),
        reasoning: config.reasoning.clone(),
        cwd: std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()),
        permission: config.permission.to_string(),
        account: config.account.clone(),
        cfg_hash: hasher.finish(),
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

pub(crate) fn resolve_live_model_id(requested: &str, available: &[types::ModelInfo]) -> String {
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
    requested_reasoning: Option<&str>,
    role_fallback: Option<&str>,
    events: &mpsc::UnboundedSender<HarnessEvent>,
) -> Option<String> {
    let default_reasoning = requested_reasoning.map(str::to_string);
    let Some(model) = requested_model.filter(|m| !m.trim().is_empty()) else {
        return default_reasoning;
    };
    let Err(err) = session.set_model(model).await else {
        return default_reasoning;
    };

    let (available, current) = {
        let guard = session.models.read().await;
        (guard.available.clone(), guard.current_model.clone())
    };
    let model_in_catalog = !available.is_empty()
        && available
            .iter()
            .any(|m| m.id == resolve_live_model_id(model, &available));

    if let Some(role) = role_fallback
        && !available.is_empty()
        && !model_in_catalog
        && let Some((fallback_model, fallback_reasoning)) =
            crate::tools::role_catalog::select_role_model_from_catalog(
                role,
                session.backend_id(),
                model,
                requested_reasoning,
                &available,
                current.as_deref(),
            )
        && session.set_model(&fallback_model).await.is_ok()
    {
        let reasoning_changed = fallback_reasoning.as_deref() != requested_reasoning;
        if reasoning_changed && let Some(level) = fallback_reasoning.as_deref() {
            let _ = session.set_reasoning(level).await;
        }
        let mut note = format!(
            "role `{role}` model `{model}` not in catalog; fell back to `{fallback_model}`"
        );
        if reasoning_changed && let Some(level) = fallback_reasoning.as_deref() {
            note.push_str(&format!(" (reasoning={level})"));
        }
        let _ = events.send(HarnessEvent::Status(note.clone()));
        session.model_fallback_note = Some(note);
        return if reasoning_changed {
            None
        } else {
            fallback_reasoning
        };
    }

    let avail: Vec<String> = available.iter().map(|m| m.id.clone()).collect();
    let avail_hint = if avail.is_empty() {
        String::new()
    } else {
        format!(" Available: {}", avail.join(", "))
    };
    session.model_selection_error = Some(format!(
        "could not select model `{model}` ({err}).{avail_hint}"
    ));
    let msg = format!("Could not select model `{model}` ({err}); staying on default.{avail_hint}");
    let _ = events.send(HarnessEvent::Error(msg));
    default_reasoning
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
    fn codex_permission_modes() {
        assert_eq!(codex_mode_for(PermissionMode::AutoRead), "read-only");
        assert_eq!(codex_mode_for(PermissionMode::Plan), "read-only");
        assert_eq!(codex_mode_for(PermissionMode::Ask), "read-only");
        assert_eq!(codex_mode_for(PermissionMode::AutoAll), "workspace-write");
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

    fn extract_strict_tool_names(rendered: &str) -> Vec<&str> {
        let (_, after_open) = rendered
            .split_once("MCP tools (")
            .expect("strict directive missing MCP tools list");
        let (list, _) = after_open
            .split_once(") for all allowed operations.")
            .expect("strict directive missing list terminator");
        list.split(", ")
            .map(|item| {
                item.strip_prefix('`')
                    .and_then(|s| s.strip_suffix('`'))
                    .expect("strict directive tool should be backticked")
            })
            .collect()
    }

    fn extract_remote_notice_tool_names(rendered: &str) -> Vec<&str> {
        let (_, after_open) = rendered
            .split_once("tools (")
            .expect("remote notice missing tools list");
        let (list, _) = after_open
            .split_once(") execute directly")
            .expect("remote notice missing tools list terminator");
        list.split(", ").collect()
    }

    #[test]
    fn strict_tools_directive_adapts_to_allowed_tools() {
        use crate::tools::EXTRA_TOOL_NAMES;

        assert_eq!(
            strict_tools_directive(None).as_ref(),
            STRICT_TOOLS_DIRECTIVE
        );
        assert_eq!(
            strict_tools_directive_with_extras(None, &[]).as_ref(),
            STRICT_TOOLS_DIRECTIVE
        );
        assert_eq!(
            render_strict_tools_directive(HARNESS_TOOL_NAMES),
            STRICT_TOOLS_DIRECTIVE
        );
        assert_eq!(
            extract_strict_tool_names(STRICT_TOOLS_DIRECTIVE),
            HARNESS_TOOL_NAMES.to_vec()
        );
        assert!(STRICT_TOOLS_DIRECTIVE.contains(HARNESS_MCP_SERVER_NAME));
        assert!(STRICT_TOOLS_DIRECTIVE.contains("`fleet`"));
        assert!(STRICT_TOOLS_DIRECTIVE.contains(EXTERNAL_CLI_AGENT_POLICY));
        assert!(
            !STRICT_TOOLS_DIRECTIVE.contains('{') && !STRICT_TOOLS_DIRECTIVE.contains('}'),
            "{STRICT_TOOLS_DIRECTIVE}"
        );

        let with_extras = strict_tools_directive_with_extras(None, EXTRA_TOOL_NAMES);
        let expected_all: Vec<&str> = HARNESS_TOOL_NAMES
            .iter()
            .copied()
            .chain(EXTRA_TOOL_NAMES.iter().copied())
            .collect();
        assert_eq!(extract_strict_tool_names(&with_extras), expected_all);
        assert!(with_extras.contains(EXTERNAL_CLI_AGENT_POLICY));
        assert!(!with_extras.contains('{') && !with_extras.contains('}'));
        assert_eq!(
            with_extras,
            strict_tools_directive_with_extras(None, EXTRA_TOOL_NAMES)
        );

        let empty = strict_tools_directive(Some(&[]));
        assert_eq!(
            empty,
            strict_tools_directive_with_extras(Some(&[]), EXTRA_TOOL_NAMES)
        );
        assert!(
            empty.contains(&format!(
                "No `{HARNESS_MCP_SERVER_NAME}` MCP tools are enabled"
            )),
            "{empty}"
        );
        assert!(
            empty.contains("Do not attempt any tool calls; answer directly from the provided prompt and context."),
            "{empty}"
        );
        assert!(!empty.contains('{') && !empty.contains('}'));

        let ro_tools = ["ls", "read", "search"];
        let ro_owned: Vec<String> = ro_tools.iter().map(ToString::to_string).collect();
        let ro = strict_tools_directive(Some(&ro_owned));
        assert_eq!(extract_strict_tool_names(&ro), ro_tools);
        assert!(!ro.contains("`shell`"), "{ro}");
        assert!(!ro.contains("`edit`"), "{ro}");
        assert!(!ro.contains(EXTERNAL_CLI_AGENT_POLICY), "{ro}");
        assert_eq!(ro, strict_tools_directive(Some(&ro_owned)));

        let ro_extras = [EXTRA_TOOL_NAMES[0], EXTRA_TOOL_NAMES[5]];
        let ro_with_extras = strict_tools_directive_with_extras(Some(&ro_owned), &ro_extras);
        let expected_ro_extras: Vec<&str> = ro_tools.into_iter().chain(ro_extras).collect();
        assert_eq!(
            extract_strict_tool_names(&ro_with_extras),
            expected_ro_extras
        );
        assert!(!ro_with_extras.contains(EXTERNAL_CLI_AGENT_POLICY));
        assert_eq!(
            ro_with_extras,
            strict_tools_directive_with_extras(Some(&ro_owned), &ro_extras)
        );

        let with_shell_tools = ["ls", "read", "shell", "subagent"];
        let with_shell_owned: Vec<String> =
            with_shell_tools.iter().map(ToString::to_string).collect();
        let with_shell = strict_tools_directive(Some(&with_shell_owned));
        assert_eq!(extract_strict_tool_names(&with_shell), with_shell_tools);
        assert!(
            with_shell.contains(EXTERNAL_CLI_AGENT_POLICY),
            "{with_shell}"
        );
        assert!(!with_shell.contains('{') && !with_shell.contains('}'));
        assert_eq!(with_shell, strict_tools_directive(Some(&with_shell_owned)));
    }

    #[test]
    fn remote_workspace_notice_adapts_to_registry_and_extras_deterministically() {
        use crate::tools::EXTRA_TOOL_NAMES;

        let ws = "/tmp/client-repo";
        let default_notice = remote_workspace_notice(ws, None, &[]);
        assert!(default_notice.contains(ws), "{default_notice}");
        assert!(
            default_notice.contains(HARNESS_MCP_SERVER_NAME),
            "{default_notice}"
        );
        assert_eq!(
            extract_remote_notice_tool_names(&default_notice),
            HARNESS_TOOL_NAMES.to_vec()
        );
        assert!(!default_notice.contains('{') && !default_notice.contains('}'));
        assert_eq!(default_notice, remote_workspace_notice(ws, None, &[]));

        let with_extras = remote_workspace_notice(ws, None, EXTRA_TOOL_NAMES);
        let expected_all: Vec<&str> = HARNESS_TOOL_NAMES
            .iter()
            .copied()
            .chain(EXTRA_TOOL_NAMES.iter().copied())
            .collect();
        assert_eq!(extract_remote_notice_tool_names(&with_extras), expected_all);
        assert!(!with_extras.contains('{') && !with_extras.contains('}'));
        assert_eq!(
            with_extras,
            remote_workspace_notice(ws, None, EXTRA_TOOL_NAMES)
        );

        let subset = ["ls", "read", "search"];
        let subset_owned: Vec<String> = subset.iter().map(ToString::to_string).collect();
        let extras = [EXTRA_TOOL_NAMES[0]];
        let restricted = remote_workspace_notice(ws, Some(&subset_owned), &extras);
        let expected_restricted: Vec<&str> = subset.into_iter().chain(extras).collect();
        assert_eq!(
            extract_remote_notice_tool_names(&restricted),
            expected_restricted
        );
        assert_eq!(
            restricted,
            remote_workspace_notice(ws, Some(&subset_owned), &extras)
        );

        let empty = remote_workspace_notice(ws, Some(&[]), EXTRA_TOOL_NAMES);
        assert!(
            empty.contains(&format!(
                "all {HARNESS_MCP_SERVER_NAME} tools execute directly"
            )),
            "{empty}"
        );
        assert!(!empty.contains("tools ()"), "{empty}");
        assert_eq!(
            empty,
            remote_workspace_notice(ws, Some(&[]), EXTRA_TOOL_NAMES)
        );
    }

    #[test]
    fn effective_allowed_tools_collapses_disable_mcp_to_empty() {
        let mut cfg = HarnessConfig::default();
        assert_eq!(effective_allowed_tools(&cfg), None);

        cfg.disable_mcp = true;
        assert_eq!(effective_allowed_tools(&cfg), Some(Vec::new()));

        cfg = cfg.with_toolset(crate::tools::Toolset::ReadOnly);
        assert_eq!(effective_allowed_tools(&cfg), Some(Vec::new()));

        cfg.disable_mcp = false;
        assert_eq!(
            effective_allowed_tools(&cfg),
            Some(crate::tools::Toolset::ReadOnly.harness_tools())
        );
    }

    #[test]
    fn pool_key_for_isolates_different_allowed_tools() {
        let dir = tempfile::tempdir().unwrap();
        let base = HarnessConfig {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        };
        let ro = base.clone().with_toolset(crate::tools::Toolset::ReadOnly);
        let cli = base.clone().with_toolset(crate::tools::Toolset::Cli);

        let k_none = pool_key_for(&base, dir.path(), "agy", &[], &[]);
        let k_ro = pool_key_for(&ro, dir.path(), "agy", &[], &[]);
        let k_cli = pool_key_for(&cli, dir.path(), "agy", &[], &[]);
        assert_ne!(k_none, k_ro);
        assert_ne!(k_none, k_cli);
        assert_ne!(k_ro, k_cli);

        let ro_unordered = base.clone().with_allowed_tools(Some(vec![
            "search".into(),
            "read".into(),
            "ls".into(),
        ]));
        assert_eq!(
            k_ro,
            pool_key_for(&ro_unordered, dir.path(), "agy", &[], &[])
        );
    }

    #[test]
    fn opencode_builtins_are_denied_only_in_strict_mode() {
        let dir = tempfile::tempdir().unwrap();
        let extra = [
            ("KEEP".to_string(), "1".to_string()),
            ("OPENCODE_CONFIG_CONTENT".to_string(), "{}".to_string()),
        ];
        let strict = HarnessConfig {
            cwd: dir.path().to_path_buf(),
            backend: BackendPreset::OpenCode,
            allow_agent_tools: false,
            ..Default::default()
        };
        let env = agent_process_env(&strict, &extra);
        let values = |key: &str| -> Vec<&str> {
            env.iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .collect()
        };
        assert_eq!(values("KEEP"), ["1"]);
        assert_eq!(values("OPENCODE_DISABLE_PROJECT_CONFIG"), ["1"]);
        let content = values("OPENCODE_CONFIG_CONTENT");
        assert_eq!(content.len(), 1, "a caller value must not survive");
        // Compared as text: the order of the rules decides which one wins.
        let rules = r#""permission":{"*":"deny","mini-harness_*":"allow"}"#;
        assert_eq!(content[0].matches(rules).count(), 3);
        let parsed: Value = serde_json::from_str(content[0]).unwrap();
        assert_eq!(parsed["default_agent"], "build");
        for scope in [&parsed, &parsed["agent"]["build"], &parsed["agent"]["plan"]] {
            assert_eq!(scope["permission"]["*"], "deny");
        }

        let permissive = HarnessConfig {
            allow_agent_tools: true,
            ..strict.clone()
        };
        assert_eq!(agent_process_env(&permissive, &extra), extra);
        let claude = HarnessConfig {
            backend: BackendPreset::Claude,
            ..strict
        };
        assert_eq!(agent_process_env(&claude, &extra), extra);
    }

    #[test]
    fn codex_is_confined_and_never_pooled() {
        assert!(confines_codex(BackendPreset::Codex));
        assert!(!pool_reuse_allowed(BackendPreset::Codex));
        for backend in [
            BackendPreset::Claude,
            BackendPreset::Agy,
            BackendPreset::Custom,
        ] {
            assert!(!confines_codex(backend), "{backend}");
            assert!(pool_reuse_allowed(backend), "{backend}");
        }
    }

    #[test]
    fn pool_reuse_allowed_and_confines_codex_frozen_for_all_presets() {
        use BackendPreset::*;
        use clap::ValueEnum;

        let all = [Agy, Gemini, Claude, ClaudeAdapter, OpenCode, Codex, Custom];
        assert_eq!(BackendPreset::value_variants(), &all);
        for preset in all {
            let (want_confine, want_pool_reuse) = match preset {
                Codex => (true, false),
                Agy | Gemini | Claude | ClaudeAdapter | OpenCode | Custom => (false, true),
            };
            assert_eq!(confines_codex(preset), want_confine, "{preset}");
            assert_eq!(pool_reuse_allowed(preset), want_pool_reuse, "{preset}");
        }
    }

    #[test]
    fn pool_key_for_splits_codex_by_writable_boundary_in_confined_args() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = HarnessConfig {
            cwd: dir.path().to_path_buf(),
            backend: BackendPreset::Codex,
            ..Default::default()
        };
        let ro = vec!["--ro-bind".to_string(), "/w".into(), "/w".into()];
        let rw = vec!["--bind".to_string(), "/w".into(), "/w".into()];
        let k_ro = pool_key_for(&cfg, dir.path(), "bwrap", &ro, &[]);
        let k_rw = pool_key_for(&cfg, dir.path(), "bwrap", &rw, &[]);
        assert_ne!(k_ro, k_rw);
    }

    #[test]
    fn confinement_error_is_redacted_prefixed_and_not_a_quota_error() {
        let bare = confinement_error(anyhow!(
            "Codex confinement requires working bubblewrap (bwrap)"
        ));
        let text = format!("{bare:#}");
        assert!(text.starts_with("Codex confinement requires working bubblewrap"));
        assert_eq!(text.matches("requires working bubblewrap").count(), 1);
        assert!(!accounts::is_quota_error(&text), "{text}");

        let other = confinement_error(anyhow!("workspace overlaps a protected location"));
        let text = format!("{other:#}");
        assert!(text.starts_with("Codex confinement requires working bubblewrap"));
        assert!(text.contains("workspace overlaps"));
        assert!(!accounts::is_quota_error(&text), "{text}");
    }

    #[test]
    fn progress_directive_only_applies_to_interactive_strict_execution_sessions() {
        assert_eq!(
            progress_directive(true, false, false, false),
            Some(INTERACTIVE_PROGRESS_DIRECTIVE)
        );
        assert_eq!(progress_directive(false, false, false, false), None);
        assert_eq!(progress_directive(true, true, false, false), None);
        assert_eq!(progress_directive(true, false, true, false), None);
        assert_eq!(progress_directive(true, false, false, true), None);
    }
}

#[cfg(test)]
mod remote_handshake_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn connect_remote_target_sends_role_and_account_adopts_welcome_tracks_notification_and_skips_local_store()
     {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("client-accounts");
        let store = AccountStore::open(store_dir.clone());
        store
            .add(
                "acc-live",
                accounts::AccountBackend::Agy,
                Default::default(),
            )
            .unwrap();
        store.set_enabled("acc-live", true).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let (hello_tx, hello_rx) = tokio::sync::oneshot::channel::<Value>();
        let server_task = tokio::spawn(async move {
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
                "model": "gemini-3.1-pro-high",
                "reasoning": "high",
                "role": "coder",
                "role_fallback": "coder",
                "role_note": "rerouted from claude",
                "account": "acc-init",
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
                let id = req.get("id").cloned();
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let Some(id) = id else { continue };
                match method {
                    "initialize" => {
                        let notif = json!({
                            "jsonrpc": "2.0",
                            "method": "harness/account",
                            "params": { "account": "acc-live", "backend": "agy" },
                        });
                        writer
                            .write_all(format!("{notif}\n").as_bytes())
                            .await
                            .unwrap();
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "protocolVersion": 1, "agentInfo": { "name": "mock-remote" } }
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
                            "result": {
                                "sessionId": "remote-1",
                                "configOptions": [
                                    {
                                        "id": "model",
                                        "currentValue": "default",
                                        "options": [
                                            { "value": "default", "name": "default" },
                                            { "value": "gemini-3.1-pro-high", "name": "Gemini High" }
                                        ]
                                    },
                                    {
                                        "id": "reasoning",
                                        "currentValue": "low",
                                        "options": [
                                            { "value": "low", "name": "low" },
                                            { "value": "high", "name": "high" }
                                        ]
                                    }
                                ]
                            }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "session/set_config_option" | "session/set_model" => {
                        let resp = json!({ "jsonrpc": "2.0", "id": id, "result": {} });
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
                                "sessionId": "remote-1",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "⚠ Individual quota reached for Gemini. Resets in 1h." }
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
                    _ => {}
                }
                writer.flush().await.unwrap();
            }
        });

        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let target = RemoteSubagentTarget {
            server_addr: addr,
            token: Some("tok".to_string()),
            role: Some("coder".to_string()),
            parent_account: Some("parent-acc".to_string()),
            ..Default::default()
        };
        let cfg = HarnessConfig {
            backend: BackendPreset::Claude,
            model: Some("sonnet".to_string()),
            reasoning: Some("medium".to_string()),
            account: Some("acc-init".to_string()),
            persist_history: false,
            ..Default::default()
        };

        let mut session =
            AcpSession::connect_remote_target(&target, None, &cfg, guard, ev_tx, false, 0)
                .await
                .expect("connect_remote_target");

        let hello = hello_rx.await.unwrap();
        assert_eq!(hello["role"], "coder");
        assert_eq!(hello["model"], "sonnet");
        assert_eq!(hello["reasoning"], "medium");
        assert_eq!(hello["account"], "acc-init");
        assert_eq!(hello["parent_account"], "parent-acc");

        assert_eq!(session.backend(), BackendPreset::Agy);
        assert_eq!(session.account().as_deref(), Some("acc-live"));
        {
            let models = session.models();
            let m = models.read().await;
            assert_eq!(m.current_model.as_deref(), Some("gemini-3.1-pro-high"));
            assert_eq!(m.current_reasoning.as_deref(), Some("high"));
        }

        let mut statuses = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            if let HarnessEvent::Status(s) = ev {
                statuses.push(s);
            }
        }
        assert!(
            statuses.iter().any(|s| s == "rerouted from claude"),
            "{statuses:?}"
        );
        assert!(
            statuses
                .iter()
                .any(|s| s.contains("acc-init") && s.contains("acc-live")),
            "{statuses:?}"
        );

        let err = accounts::TEST_ACCOUNTS_DIR
            .scope(Some(store_dir.clone()), session.prompt("hello"))
            .await
            .expect_err("in-band quota surfaces client-side");
        let quota_err = err
            .downcast_ref::<accounts::InBandQuotaError>()
            .expect("InBandQuotaError triggers exit 75");
        assert_eq!(quota_err.account.as_deref(), Some("acc-live"));

        // Client's local AccountStore must never be modified on remote turns.
        assert_eq!(store.summaries().unwrap()[0].cooldown_until, None);
        assert!(!store_dir.join("usage.json").exists());

        session.shutdown().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn connect_remote_target_supports_legacy_minimal_welcome() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader);

            let mut line = String::new();
            lines.read_line(&mut line).await.unwrap();
            writer
                .write_all(b"{\"type\":\"welcome\",\"ok\":true}\n")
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
                let result = match method {
                    "initialize" => {
                        json!({ "protocolVersion": 1, "agentInfo": { "name": "legacy" } })
                    }
                    "session/new" => json!({ "sessionId": "leg-1" }),
                    _ => json!({}),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                writer
                    .write_all(format!("{resp}\n").as_bytes())
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
            }
        });

        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let target = RemoteSubagentTarget {
            server_addr: addr,
            ..Default::default()
        };
        let cfg = HarnessConfig {
            backend: BackendPreset::Claude,
            persist_history: false,
            ..Default::default()
        };
        let mut session = AcpSession::connect_remote_target(
            &target,
            Some(BackendPreset::Claude),
            &cfg,
            guard,
            ev_tx,
            false,
            0,
        )
        .await
        .expect("legacy minimal welcome must succeed");
        assert_eq!(session.backend(), BackendPreset::Claude);
        assert_eq!(session.account(), None);

        session.shutdown().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn open_or_resume_session_falls_back_to_jsonl_replay_when_session_load_fails() {
        let dir = tempfile::tempdir().unwrap();
        let history = HistoryStore::new(dir.path().join("history"));
        history
            .append_turn(
                "agy-other-home-sess",
                "user",
                "implement widget parser",
                None,
            )
            .unwrap();
        history
            .append_turn(
                "agy-other-home-sess",
                "assistant",
                "I parsed the widget format in src/widget.rs.",
                None,
            )
            .unwrap();

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (c_read, c_write) = tokio::io::split(client_io);
        let (s_read, mut s_write) = tokio::io::split(server_io);
        let (rpc, _req_rx, _notif_rx) = RpcClient::spawn(BufReader::new(c_read), c_write);

        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<Vec<(String, Option<String>)>>();
        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(s_read);
            let mut line = String::new();
            let mut seen = Vec::new();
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
                let method = req
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let req_sid = req
                    .get("params")
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                seen.push((method.clone(), req_sid));
                let resp = match method.as_str() {
                    "session/load" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32004,
                            "message": "session not found in this account home"
                        }
                    }),
                    "session/new" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "sessionId": "fresh-replay-sess-2" }
                    }),
                    _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                };
                s_write
                    .write_all(format!("{resp}\n").as_bytes())
                    .await
                    .unwrap();
                s_write.flush().await.unwrap();
                if method == "session/new" {
                    break;
                }
            }
            let _ = seen_tx.send(seen);
        });

        let init_res = json!({
            "protocolVersion": 1,
            "agentCapabilities": { "loadSession": true }
        });
        let opened = open_or_resume_session(
            &rpc,
            &history,
            Some("agy-other-home-sess"),
            &init_res,
            dir.path().to_str().unwrap(),
            Vec::new(),
            None,
        )
        .await
        .expect("session/load error must fall back to session/new + jsonl replay");

        let seen = seen_rx.await.unwrap();
        assert_eq!(
            seen,
            vec![
                (
                    "session/load".to_string(),
                    Some("agy-other-home-sess".to_string())
                ),
                ("session/new".to_string(), None),
            ]
        );
        assert_eq!(opened.session_id, "fresh-replay-sess-2");
        assert_eq!(opened.resumed_mode, Some("jsonl replay"));
        let replay = opened
            .pending_replay
            .as_deref()
            .expect("pending_replay must be populated from history");
        assert!(replay.contains("implement widget parser"), "{replay}");
        assert!(
            replay.contains("I parsed the widget format in src/widget.rs."),
            "{replay}"
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn open_or_resume_session_uses_native_load_when_session_load_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let history = HistoryStore::new(dir.path().join("history"));
        history
            .append_turn("agy-same-home-sess", "user", "hello", None)
            .unwrap();

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (c_read, c_write) = tokio::io::split(client_io);
        let (s_read, mut s_write) = tokio::io::split(server_io);
        let (rpc, _req_rx, _notif_rx) = RpcClient::spawn(BufReader::new(c_read), c_write);

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(s_read);
            let mut line = String::new();
            let _ = lines.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(line.trim()).unwrap();
            let id = req.get("id").cloned().unwrap();
            assert_eq!(req["method"], "session/load");
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "sessionId": "agy-same-home-sess" }
            });
            s_write
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            s_write.flush().await.unwrap();
        });

        let init_res = json!({
            "protocolVersion": 1,
            "agentCapabilities": { "loadSession": true }
        });
        let opened = open_or_resume_session(
            &rpc,
            &history,
            Some("agy-same-home-sess"),
            &init_res,
            dir.path().to_str().unwrap(),
            Vec::new(),
            None,
        )
        .await
        .expect("native session/load should succeed");

        assert_eq!(opened.session_id, "agy-same-home-sess");
        assert_eq!(opened.resumed_mode, Some("native session/load"));
        assert_eq!(opened.pending_replay, None);
        server_task.abort();
    }

    #[tokio::test]
    async fn acp_session_inbox_steer_and_interrupt_deliver_follow_up_turns() {
        use crate::tools::inbox::MessageMode;
        use harness_core::inbox::InboxKind;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "file body").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let inbox = Arc::new(AgentInbox::with_defaults());
        let inbox_for_server = Arc::clone(&inbox);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let (prompts_tx, prompts_rx) =
            tokio::sync::oneshot::channel::<(Value, Vec<String>, String)>();
        let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
        let mut busy_tx = Some(busy_tx);
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader);

            let mut line = String::new();
            lines.read_line(&mut line).await.unwrap();
            let hello: Value = serde_json::from_str(line.trim()).unwrap();

            let welcome = json!({
                "type": "welcome",
                "ok": true,
                "backend": "agy",
            });
            writer
                .write_all(format!("{welcome}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();

            let mut seen_prompts: Vec<String> = Vec::new();
            let mut tool_output = String::new();
            let mut turn_num = 0usize;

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
                        let resp = json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": { "protocolVersion": 1, "agentCapabilities": {} }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                        writer.flush().await.unwrap();
                    }
                    "session/new" => {
                        let resp = json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": { "sessionId": "sess-inbox-e2e" }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                        writer.flush().await.unwrap();
                    }
                    "session/prompt" => {
                        turn_num += 1;
                        let prompt_text = req["params"]["prompt"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        assert_eq!(req["params"]["sessionId"], "sess-inbox-e2e");
                        seen_prompts.push(prompt_text);
                        let mut stop_reason = "end_turn";

                        if turn_num == 1 {
                            // Mid-turn: user sends 1 steer + 2 queued messages.
                            inbox_for_server
                                .push("user", InboxKind::Steer, "check hello.txt first")
                                .unwrap();
                            inbox_for_server
                                .push("user", InboxKind::Queued, "follow-up A")
                                .unwrap();
                            inbox_for_server
                                .push("user", InboxKind::Queued, "follow-up B")
                                .unwrap();

                            // Agent invokes `read` tool -> must receive steer `<queued_messages>`.
                            let tool_req = json!({
                                "jsonrpc": "2.0",
                                "id": 900,
                                "method": "harness/tool_call",
                                "params": { "name": "read", "arguments": { "path": "hello.txt" } }
                            });
                            writer
                                .write_all(format!("{tool_req}\n").as_bytes())
                                .await
                                .unwrap();
                            writer.flush().await.unwrap();

                            line.clear();
                            lines.read_line(&mut line).await.unwrap();
                            let tool_resp: Value = serde_json::from_str(line.trim()).unwrap();
                            tool_output = tool_resp["result"]["output"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                        } else if turn_num == 2 {
                            busy_tx.take().unwrap().send(()).unwrap();
                            line.clear();
                            assert_ne!(lines.read_line(&mut line).await.unwrap(), 0);
                            let cancel: Value = serde_json::from_str(line.trim()).unwrap();
                            assert_eq!(cancel["method"], "session/cancel");
                            assert_eq!(cancel["params"]["sessionId"], "sess-inbox-e2e");
                            assert!(cancel.get("id").is_none());
                            stop_reason = "cancelled";
                        }

                        let resp = json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": { "stopReason": stop_reason }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                        writer.flush().await.unwrap();

                        if turn_num == 3 {
                            let _ = prompts_tx.send((hello, seen_prompts, tool_output));
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        let target = RemoteSubagentTarget {
            server_addr: addr,
            token: None,
            ..Default::default()
        };
        let config = HarnessConfig {
            cwd: dir.path().to_path_buf(),
            persist_history: false,
            ..Default::default()
        };
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let mut session = crate::tools::inbox::with_inbox(
            Some(Arc::clone(&inbox)),
            AcpSession::connect_remote_target(&target, None, &config, guard, events_tx, false, 0),
        )
        .await
        .unwrap();

        assert!(session.has_inbox());
        let broker = subagent_broker::Broker::new(subagent_broker::Budget {
            max_depth: 1,
            max_tasks: 0,
            max_tokens: 0,
            max_concurrent: 1,
        });
        let ticket = broker.admit(None, 0).await.unwrap();
        let task_id = ticket.id();
        session.set_broker_task(task_id);
        session.bind_broker_inbox(task_id, &broker);

        let deliver = async {
            busy_rx.await.unwrap();
            broker
                .deliver_inbox_message(
                    task_id,
                    None,
                    "parent",
                    MessageMode::Normal(InboxKind::Queued),
                    "later",
                )
                .unwrap();
            let (id, queued, mode) = broker
                .deliver_inbox_message(
                    task_id,
                    None,
                    "parent",
                    MessageMode::Interrupt,
                    "change direction",
                )
                .unwrap();
            assert_eq!(mode.as_str(), "interrupt");
            assert_eq!(queued, 2);
            let pending = inbox.peek();
            assert_eq!(pending[0].id, id);
            assert_eq!(pending[0].kind, InboxKind::Steer);
        };
        let (stop, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(session.prompt("initial task"), deliver)
        })
        .await
        .expect("interrupt should cancel the busy prompt and run its follow-up");
        assert_eq!(stop.unwrap(), "end_turn");

        let (hello, prompts, tool_output) = prompts_rx.await.unwrap();
        let extra_tools: Vec<&str> = hello["extra_tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(extra_tools.contains(&INBOX_TOOL), "{extra_tools:?}");

        assert_eq!(prompts.len(), 3);
        assert!(!prompts[0].contains("[Inbox protocol]"));
        assert!(prompts[0].contains("initial task"));
        assert!(tool_output.contains("file body"));
        assert!(tool_output.contains("<queued_messages>"));
        assert!(tool_output.contains("check hello.txt first"));
        assert!(prompts[1].contains("[queued 1/2 from=user]\nfollow-up A"));
        assert!(prompts[1].contains("[queued 2/2 from=user]\nfollow-up B"));
        assert_eq!(
            prompts[2],
            "[interrupt from=parent]\nchange direction\n\n[queued from=parent]\nlater"
        );
        assert!(inbox.is_empty());

        ticket.finish(TokenUsage::default()).await;
        session.shutdown().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn top_level_session_inbox_interrupt_and_clear_with_broker_task_zero() {
        use harness_core::fleet::proto::FleetSteerMode;
        use harness_core::inbox::InboxKind;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "file body").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let inbox = Arc::new(AgentInbox::with_defaults());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let (prompts_tx, prompts_rx) = tokio::sync::oneshot::channel::<(Vec<String>, String)>();
        let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
        let mut busy_tx = Some(busy_tx);
        let (steer_tx, steer_rx) = tokio::sync::oneshot::channel::<()>();
        let mut steer_tx = Some(steer_tx);
        let (steered_tx, steered_rx) = tokio::sync::oneshot::channel::<()>();
        let mut steered_rx = Some(steered_rx);
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader);

            let mut line = String::new();
            lines.read_line(&mut line).await.unwrap();
            let welcome = json!({
                "type": "welcome",
                "ok": true,
                "backend": "agy",
            });
            writer
                .write_all(format!("{welcome}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();

            let mut seen_prompts: Vec<String> = Vec::new();
            let mut tool_output = String::new();
            let mut turn_num = 0usize;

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
                        let resp = json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": { "protocolVersion": 1, "agentCapabilities": {} }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                        writer.flush().await.unwrap();
                    }
                    "session/new" => {
                        let resp = json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": { "sessionId": "sess-top-inbox" }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                        writer.flush().await.unwrap();
                    }
                    "session/prompt" => {
                        turn_num += 1;
                        let prompt_text = req["params"]["prompt"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        seen_prompts.push(prompt_text);
                        let mut stop_reason = "end_turn";

                        if turn_num == 1 {
                            if let Some(tx) = steer_tx.take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = steered_rx.take() {
                                let _ = rx.await;
                            }
                            let tool_req = json!({
                                "jsonrpc": "2.0",
                                "id": 901,
                                "method": "harness/tool_call",
                                "params": { "name": "read", "arguments": { "path": "hello.txt" } }
                            });
                            writer
                                .write_all(format!("{tool_req}\n").as_bytes())
                                .await
                                .unwrap();
                            writer.flush().await.unwrap();

                            line.clear();
                            lines.read_line(&mut line).await.unwrap();
                            let tool_resp: Value = serde_json::from_str(line.trim()).unwrap();
                            tool_output = tool_resp["result"]["output"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                        } else if turn_num == 2 {
                            busy_tx.take().unwrap().send(()).unwrap();
                            line.clear();
                            assert_ne!(lines.read_line(&mut line).await.unwrap(), 0);
                            let cancel: Value = serde_json::from_str(line.trim()).unwrap();
                            assert_eq!(cancel["method"], "session/cancel");
                            stop_reason = "cancelled";
                        }

                        let resp = json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": { "stopReason": stop_reason }
                        });
                        writer
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .unwrap();
                        writer.flush().await.unwrap();

                        if turn_num == 3 {
                            let _ = prompts_tx.send((seen_prompts, tool_output));
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        let target = RemoteSubagentTarget {
            server_addr: addr,
            token: None,
            ..Default::default()
        };
        let config = HarnessConfig {
            cwd: dir.path().to_path_buf(),
            persist_history: false,
            ..Default::default()
        };
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let mut session = crate::tools::inbox::with_inbox(
            Some(Arc::clone(&inbox)),
            AcpSession::connect_remote_target(&target, None, &config, guard, events_tx, false, 0),
        )
        .await
        .unwrap();

        let handler = session.handler_weak().upgrade().unwrap();
        // Disabled before `enable_inbox_interrupt()` even when `inbox` is attached.
        assert!(
            handler
                .deliver_session_inbox_message(FleetSteerMode::Steer, "tg", "too early")
                .is_err()
        );

        session.enable_inbox_interrupt();

        let h1 = Arc::clone(&handler);
        let h2 = Arc::clone(&handler);
        let deliver_turn1 = async move {
            steer_rx.await.unwrap();
            let (_, len, mode) = h1
                .deliver_session_inbox_message(FleetSteerMode::Steer, "tg:admin", "steer mid-turn")
                .unwrap();
            assert_eq!(mode, FleetSteerMode::Steer);
            assert_eq!(len, 1);
            let (_, len, mode) = h1
                .deliver_session_inbox_message(FleetSteerMode::Queue, "tg:admin", "queued follow")
                .unwrap();
            assert_eq!(mode, FleetSteerMode::Queue);
            assert_eq!(len, 2);
            let _ = steered_tx.send(());
        };
        let deliver_turn2 = async move {
            busy_rx.await.unwrap();
            let (id, len, mode) = h2
                .deliver_session_inbox_message(
                    FleetSteerMode::Interrupt,
                    "tg:admin",
                    "urgent pivot",
                )
                .unwrap();
            assert_eq!(mode, FleetSteerMode::Interrupt);
            assert_eq!(len, 1);
            let pending = inbox.peek();
            assert_eq!(pending[0].id, id);
            assert_eq!(pending[0].kind, InboxKind::Steer);
        };

        let (stop, (), ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                session.prompt("initial top task"),
                deliver_turn1,
                deliver_turn2
            )
        })
        .await
        .expect("top-level session inbox steer+queue+interrupt should complete");
        assert_eq!(stop.unwrap(), "end_turn");

        let (prompts, tool_output) = prompts_rx.await.unwrap();
        assert_eq!(prompts.len(), 3);
        assert!(tool_output.contains("<queued_messages>"));
        assert!(tool_output.contains("steer mid-turn"));
        assert!(prompts[1].contains("queued follow"));
        assert!(prompts[2].starts_with("[interrupt from=tg:admin]\nurgent pivot"));

        session.clear_session_inbox();
        assert!(session.inbox().is_none());
        assert!(!session.has_inbox());
        assert!(
            handler
                .deliver_session_inbox_message(FleetSteerMode::Steer, "tg", "after clear")
                .is_err()
        );

        session.shutdown().await;
        server_task.abort();
    }
}

#[cfg(test)]
#[path = "tests/descriptor_offers.rs"]
mod descriptor_offers;

#[cfg(all(test, unix))]
mod pool_tests;
