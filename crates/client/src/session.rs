use std::io::{self, Write};
use std::time::Duration;

use anyhow::Context as _;
use clap::ValueEnum;
use tokio::sync::mpsc;

use harness_agent::accounts::{
    AccountBackend, AccountStore, AffinityHint, InBandQuotaError, is_quota_error,
    mark_session_quota_group_exhausted, parse_reset_time_now, select_with_hint, validate_name,
    with_excluded_accounts,
};
use harness_agent::tools::roles::{SubagentRole, split_role_spec};

use crate::acp::AcpSession;
use crate::acp::callbacks::{HarnessEvent, PendingPermission, PermissionDecision};
use crate::acp::types::ModelInfo;
use crate::backends::{
    all_backends, catalog_models_for, find_backend, merge_models, picker_backends, role_id,
};
use crate::config::{BackendPreset, HarnessConfig, PermissionMode, parse_backend_name};
use crate::history::{HistoryEntry, HistoryStore};
use crate::settings::{
    DEFAULT_COMPACT_MAX_CHARS, HarnessSettings, build_compact_prompt,
    format_compacted_replay_context, format_transcript_for_compact, load_settings,
    use_native_compact,
};
use crate::tls::TlsClientOptions;
use crate::tools::{RemoteSubagentTarget, Toolset, WorkspaceGuard, parse_harness_tool_spec};

#[derive(Clone)]
pub struct SessionSwitcher {
    pub base_config: HarnessConfig,
    pub remote_addr: Option<String>,
    pub remote_token: Option<String>,
    pub remote_tls: Option<TlsClientOptions>,
    pub remote_backend_override: Option<BackendPreset>,
    pub remote_role: Option<String>,
    pub events_tx: mpsc::UnboundedSender<HarnessEvent>,
    pub interactive: bool,
}

fn account_matches_backend(
    pinned_backend: Option<BackendPreset>,
    target_backend: BackendPreset,
) -> bool {
    matches!(
        (
            pinned_backend.and_then(AccountBackend::from_preset),
            AccountBackend::from_preset(target_backend),
        ),
        (Some(a), Some(b)) if a == b
    )
}

impl SessionSwitcher {
    fn account_for_switch(
        &self,
        target_backend: BackendPreset,
        explicit_switch: bool,
    ) -> Option<String> {
        if self.remote_addr.is_none() {
            return self.base_config.account.clone();
        }
        let keep = if explicit_switch {
            account_matches_backend(self.remote_backend_override, target_backend)
        } else {
            self.remote_backend_override.is_none()
                || account_matches_backend(self.remote_backend_override, target_backend)
        };
        if keep {
            self.base_config.account.clone()
        } else {
            None
        }
    }

    pub async fn connect_initial(&self, guard: &WorkspaceGuard) -> anyhow::Result<AcpSession> {
        self.connect_initial_with_events(guard, &self.base_config, self.events_tx.clone())
            .await
    }

    /// Connects a fresh session using an explicit config and event channel, preserving remote
    /// role/backend routing (used by oneshot quota failover retries).
    pub async fn connect_initial_with_events(
        &self,
        guard: &WorkspaceGuard,
        cfg: &HarnessConfig,
        events_tx: mpsc::UnboundedSender<HarnessEvent>,
    ) -> anyhow::Result<AcpSession> {
        if let Some(addr) = &self.remote_addr {
            let target = RemoteSubagentTarget {
                server_addr: addr.clone(),
                token: self.remote_token.clone(),
                tls: self.remote_tls.clone(),
                role: self.remote_role.clone(),
                ..Default::default()
            };
            AcpSession::connect_remote_target(
                &target,
                self.remote_backend_override,
                cfg,
                guard.clone(),
                events_tx,
                self.interactive,
                0,
            )
            .await
        } else {
            AcpSession::connect_local(cfg, guard.clone(), events_tx, self.interactive).await
        }
    }

    async fn connect_with_config(
        &self,
        cfg: &HarnessConfig,
        guard: &WorkspaceGuard,
        events_tx: mpsc::UnboundedSender<HarnessEvent>,
        interactive: bool,
    ) -> anyhow::Result<AcpSession> {
        if let Some(addr) = &self.remote_addr {
            // Explicit backend/session switches drop any initial role so the server pins `cfg.backend`.
            let target = RemoteSubagentTarget {
                server_addr: addr.clone(),
                token: self.remote_token.clone(),
                tls: self.remote_tls.clone(),
                role: None,
                ..Default::default()
            };
            AcpSession::connect_remote_target(
                &target,
                Some(cfg.backend),
                cfg,
                guard.clone(),
                events_tx,
                interactive,
                0,
            )
            .await
        } else {
            AcpSession::connect_local(cfg, guard.clone(), events_tx, interactive).await
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_session_with_account(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        permission: PermissionMode,
        resume_session: Option<String>,
        persist_history: bool,
        disable_mcp: bool,
        account: Option<String>,
    ) -> anyhow::Result<AcpSession> {
        let mut cfg = self.base_config.clone();
        cfg.backend = backend;
        if backend != BackendPreset::Custom {
            cfg.custom_cmd = None;
        }
        cfg.model = model;
        cfg.reasoning = reasoning;
        cfg.permission = permission;
        cfg.resume_session = resume_session;
        cfg.persist_history = persist_history;
        cfg.disable_mcp = disable_mcp;
        cfg.account = account;
        self.connect_with_config(&cfg, guard, self.events_tx.clone(), self.interactive)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_session(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        permission: PermissionMode,
        resume_session: Option<String>,
        persist_history: bool,
        disable_mcp: bool,
    ) -> anyhow::Result<AcpSession> {
        self.connect_session_with_account(
            guard,
            backend,
            model,
            reasoning,
            permission,
            resume_session,
            persist_history,
            disable_mcp,
            self.account_for_switch(backend, false),
        )
        .await
    }

    pub async fn connect_ephemeral_session(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        events_tx: mpsc::UnboundedSender<HarnessEvent>,
    ) -> anyhow::Result<AcpSession> {
        let mut cfg = self.base_config.clone();
        cfg.backend = backend;
        if backend != BackendPreset::Custom {
            cfg.custom_cmd = None;
        }
        cfg.model = model;
        cfg.reasoning = reasoning;
        cfg.permission = PermissionMode::AutoRead;
        cfg.resume_session = None;
        cfg.persist_history = false;
        cfg.disable_mcp = true;
        cfg.account = self.account_for_switch(backend, true);
        self.connect_with_config(&cfg, guard, events_tx, false)
            .await
    }

    pub async fn connect_backend(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        permission: PermissionMode,
    ) -> anyhow::Result<AcpSession> {
        self.connect_backend_with_reasoning(
            guard,
            backend,
            model,
            self.base_config.reasoning.clone(),
            permission,
        )
        .await
    }

    pub async fn connect_backend_with_reasoning(
        &self,
        guard: &WorkspaceGuard,
        backend: BackendPreset,
        model: Option<String>,
        reasoning: Option<String>,
        permission: PermissionMode,
    ) -> anyhow::Result<AcpSession> {
        self.connect_session_with_account(
            guard,
            backend,
            model,
            reasoning,
            permission,
            None,
            self.base_config.persist_history,
            self.base_config.disable_mcp,
            self.account_for_switch(backend, true),
        )
        .await
    }
}

/// Validates `--role` syntax for remote `connect` (`fast|coder|designer|research|middle-manager`
/// or `role/backend`) without resolving defaults locally.
pub fn parse_remote_role_arg(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--role cannot be empty");
    }
    let (role_part, spec_backend) = split_role_spec(trimmed);
    if trimmed.contains('/') && spec_backend.is_none() {
        anyhow::bail!("missing backend after `/` in role `{trimmed}`");
    }
    let parsed_role = SubagentRole::parse(&role_part)?;
    if let Some(ref b) = spec_backend {
        let preset = parse_backend_name(b)?;
        if role_id(preset).is_none() {
            let eligible: Vec<_> = all_backends()
                .into_iter()
                .filter(|provider| role_id(provider.preset()).is_some())
                .map(|provider| provider.id())
                .collect();
            let (last, leading) = eligible.split_last().expect("role catalog has backends");
            anyhow::bail!(
                "role-based connections need backend '{}' or '{last}'",
                leading.join("', '")
            );
        }
        Ok(format!("{}/{preset}", parsed_role.as_str()))
    } else {
        Ok(parsed_role.as_str().to_string())
    }
}

/// Validates `--account` syntax for remote `connect` (`1-32` of `[a-z0-9_-]`, starting with `[a-z0-9]`).
pub fn parse_remote_account_arg(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--account cannot be empty");
    }
    validate_name(trimmed)?;
    Ok(trimmed.to_string())
}

/// Combines validated `--role` and optional `--backend` pin for remote `connect` without
/// resolving role defaults locally.
///
/// Returns `(remote_role, remote_backend_override)` for [`SessionSwitcher`].
pub fn resolve_remote_role_and_backend(
    role: Option<String>,
    backend: Option<BackendPreset>,
) -> anyhow::Result<(Option<String>, Option<BackendPreset>)> {
    let Some(raw_role) = role else {
        return Ok((None, backend));
    };
    let normalized = parse_remote_role_arg(&raw_role)?;
    let (role_name, spec_backend_str) = split_role_spec(&normalized);
    let spec_backend = spec_backend_str
        .as_deref()
        .map(parse_backend_name)
        .transpose()?;
    if backend.is_some_and(|preset| role_id(preset).is_none()) {
        anyhow::bail!("--role cannot be combined with custom backend");
    }
    if let (Some(spec_b), Some(pin_b)) = (spec_backend, backend)
        && !backends_equivalent(spec_b, pin_b)
    {
        anyhow::bail!(
            "conflicting backends: --role specifies `{spec_b}` but --backend is `{pin_b}`"
        );
    }
    Ok((Some(role_name), backend.or(spec_backend)))
}

/// Resolves `--toolset` and `--tools` against a mode-specific default toolset.
pub fn resolve_allowed_tools(
    toolset: Option<Toolset>,
    tools_spec: Option<&str>,
    default_toolset: Toolset,
) -> anyhow::Result<Vec<String>> {
    if toolset.is_some() && tools_spec.is_some() {
        anyhow::bail!(
            "--toolset and --tools cannot be combined; pass toolset or group names inside --tools"
        );
    }
    if let Some(spec) = tools_spec {
        parse_harness_tool_spec(spec)
    } else if let Some(ts) = toolset {
        Ok(ts.harness_tools())
    } else {
        Ok(default_toolset.harness_tools())
    }
}

/// Resolves a 1-based session list index (`1..=50`) or session ID/prefix into a full session ID.
pub fn resolve_session_target(store: &HistoryStore, raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("session target cannot be empty");
    }
    if let Ok(idx) = trimmed.parse::<usize>()
        && (1..=50).contains(&idx)
    {
        let sessions = store.list_sessions(None, 50)?;
        let Some(summary) = sessions.get(idx - 1) else {
            anyhow::bail!("session index {idx} out of range (1..={})", sessions.len());
        };
        return Ok(summary.session_id.clone());
    }
    store.resolve_session_id(trimmed)
}

/// C9: compacts in place with the agent's own `/compact`, keeping the cached system and tool
/// prefix. `None` when disabled or unsupported; on `Some(Err)` the caller should fall back to
/// [`compact_active_session`].
pub async fn try_native_compact(
    session: &AcpSession,
    settings: &HarnessSettings,
    focus: Option<&str>,
) -> Option<anyhow::Result<()>> {
    if !use_native_compact(settings, session.backend()) {
        return None;
    }
    let command = match focus {
        Some(f) => format!("/compact {f}"),
        None => "/compact".to_string(),
    };
    let limit = crate::settings::compact_timeout(settings);
    let outcome = match tokio::time::timeout(limit, session.run_agent_command(&command)).await {
        Err(_) => {
            let _ = session.cancel().await;
            Err(anyhow::anyhow!("timed out after {}s", limit.as_secs()))
        }
        Ok(Err(err)) => Err(err),
        Ok(Ok(stop)) if stop != "end_turn" => Err(anyhow::anyhow!("agent stopped with `{stop}`")),
        Ok(Ok(_)) => {
            session
                .record_system_note("[Compacted with the agent's native /compact]")
                .await;
            Ok(())
        }
    };
    Some(outcome)
}

/// Output produced by [`compact_active_session`].
pub struct CompactResult {
    pub new_session: AcpSession,
    pub summary: String,
    pub summarizer_label: String,
    pub turn_count: usize,
}

/// Summarizes the active session using an ephemeral summarizer session and opens a fresh
/// active session preloaded with the compacted summary as replay context.
pub async fn compact_active_session(
    session: &AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    fallback_turns: &[(String, String)],
    focus: Option<&str>,
) -> anyhow::Result<CompactResult> {
    let loaded_entries = session
        .history_store()
        .load_entries(session.session_id())
        .unwrap_or_default();

    struct CompactedSubagent {
        session_id: String,
        backend: String,
        model: Option<String>,
        worker: Option<String>,
        task_summary: String,
        status: String,
        role: Option<String>,
    }

    let mut turns: Vec<(String, String)> = Vec::new();
    let mut subagents: Vec<CompactedSubagent> = Vec::new();
    for entry in loaded_entries {
        match entry {
            HistoryEntry::Turn { role, text, .. }
                if matches!(role.as_str(), "user" | "assistant") && !text.trim().is_empty() =>
            {
                turns.push((role, text));
            }
            HistoryEntry::Subagent {
                session_id,
                backend,
                model,
                worker,
                task_summary,
                status,
                role,
                ..
            } => {
                if let Some(existing) = subagents.iter_mut().find(|s| s.session_id == session_id) {
                    existing.backend = backend;
                    existing.model = model;
                    existing.worker = worker;
                    existing.task_summary = task_summary;
                    existing.status = status;
                    existing.role = role;
                } else {
                    subagents.push(CompactedSubagent {
                        session_id,
                        backend,
                        model,
                        worker,
                        task_summary,
                        status,
                        role,
                    });
                }
            }
            _ => {}
        }
    }

    if turns.is_empty() {
        turns = fallback_turns
            .iter()
            .filter(|(role, text)| {
                matches!(role.as_str(), "user" | "assistant") && !text.trim().is_empty()
            })
            .cloned()
            .collect();
    }

    if turns.is_empty() {
        anyhow::bail!("Nothing to compact yet (no conversation turns in this session).");
    }

    let settings = load_settings();
    let active_backend = session.backend();
    let (active_model, active_reasoning) = {
        let models_lock = session.models();
        let models = models_lock.read().await;
        (
            models
                .current_model
                .clone()
                .filter(|s| !s.trim().is_empty()),
            models
                .current_reasoning
                .clone()
                .filter(|s| !s.trim().is_empty()),
        )
    };
    let active_perm = *session.permission_mode().read().await;

    let (sum_backend, sum_model) =
        resolve_compact_target(&settings, active_backend, active_model.as_deref());

    let sum_reasoning = settings
        .compact_reasoning
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| active_reasoning.clone());

    let (sum_tx, mut sum_rx) = mpsc::unbounded_channel::<HarnessEvent>();
    let mut summarizer = switcher
        .connect_ephemeral_session(guard, sum_backend, sum_model.clone(), sum_reasoning, sum_tx)
        .await
        .context("failed to connect summarizer session for /compact")?;

    let actual_sum_model = {
        let models_lock = summarizer.models();
        let models = models_lock.read().await;
        models
            .current_model
            .clone()
            .filter(|s| !s.trim().is_empty())
    }
    .or(sum_model);
    let summarizer_label = match actual_sum_model {
        Some(m) => format!("{sum_backend}/{m}"),
        None => format!("{sum_backend}/default"),
    };

    let collector = tokio::spawn(async move {
        let mut buf = String::new();
        while let Some(ev) = sum_rx.recv().await {
            if let HarnessEvent::AgentChunk(chunk) = ev {
                buf.push_str(&chunk);
            }
        }
        buf
    });

    let mut transcript = format_transcript_for_compact(&turns, DEFAULT_COMPACT_MAX_CHARS);
    if !subagents.is_empty() {
        transcript.push_str("\n\n[Spawned Subagents]");
        for sub in &subagents {
            let model_part = sub
                .model
                .as_deref()
                .filter(|m| !m.trim().is_empty())
                .map(|m| format!("/{m}"))
                .unwrap_or_default();
            let worker_part = sub
                .worker
                .as_deref()
                .filter(|w| !w.trim().is_empty())
                .map(|w| format!(", worker: {w}"))
                .unwrap_or_default();
            let preview = compact_preview(&sub.task_summary, 120);
            transcript.push_str(&format!(
                "\n- {} ({}{model_part}{worker_part}, status: {}): {}",
                sub.session_id, sub.backend, sub.status, preview
            ));
        }
    }
    let compact_prompt = build_compact_prompt(&transcript, focus);

    let compact_timeout = crate::settings::compact_timeout(&settings);
    let prompt_res =
        tokio::time::timeout(compact_timeout, summarizer.prompt(&compact_prompt)).await;
    if prompt_res.is_err() {
        let _ = summarizer.cancel().await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    summarizer.shutdown().await;
    drop(summarizer);

    let summary = collector.await.unwrap_or_default().trim().to_string();
    match prompt_res {
        Err(_) => anyhow::bail!(
            "Compaction timed out after {}s (set `compact_timeout_secs` in settings.json to raise it).",
            compact_timeout.as_secs()
        ),
        Ok(Err(err)) => return Err(err).context("Compaction prompt failed"),
        Ok(Ok(_)) => {}
    }
    if summary.is_empty() {
        anyhow::bail!("Summarizer returned an empty summary.");
    }

    let new_session = switcher
        .connect_session(
            guard,
            active_backend,
            active_model,
            active_reasoning,
            active_perm,
            None,
            switcher.base_config.persist_history,
            switcher.base_config.disable_mcp,
        )
        .await
        .context("failed to open fresh session after compaction")?;

    new_session
        .set_pending_replay_context(format_compacted_replay_context(&summary))
        .await;
    new_session
        .record_system_note(&format!(
            "[Compacted Summary via {summarizer_label}]\n{summary}"
        ))
        .await;
    for sub in &subagents {
        if let Err(err) = new_session.history_store().append_subagent_with_role(
            new_session.session_id(),
            &sub.session_id,
            &sub.backend,
            sub.model.as_deref(),
            sub.worker.as_deref(),
            &sub.task_summary,
            &sub.status,
            sub.role.as_deref(),
        ) {
            tracing::warn!(
                target: "mh::session",
                session_id = %sub.session_id,
                "failed to record subagent in compacted history: {err:#}"
            );
        }
    }

    Ok(CompactResult {
        new_session,
        summary,
        summarizer_label,
        turn_count: turns.len(),
    })
}

pub fn backends_equivalent(a: BackendPreset, b: BackendPreset) -> bool {
    a == b
        || matches!(
            (a, b),
            (BackendPreset::Agy, BackendPreset::Gemini)
                | (BackendPreset::Gemini, BackendPreset::Agy)
        )
}

pub fn parse_backend_switch_args(rest: &str) -> anyhow::Result<(BackendPreset, Option<String>)> {
    const USAGE: &str = "Usage: /backend <name> [--model <id>|--model=<id>]";
    let trimmed = rest.trim();
    let Some((backend_token, after_backend)) = split_first_token(trimmed) else {
        anyhow::bail!("{USAGE}");
    };
    let preset = if let Some(provider) = find_backend(backend_token) {
        provider.preset()
    } else {
        parse_backend_name(backend_token)?
    };
    let rem = after_backend.trim_start();
    if rem.is_empty() {
        return Ok((preset, None));
    }
    let (model_id, trailing) = if let Some(after_eq) = rem.strip_prefix("--model=") {
        if after_eq.is_empty() || after_eq.starts_with(char::is_whitespace) {
            anyhow::bail!("{USAGE}");
        }
        let Some((id, rest_after)) = split_first_token(after_eq) else {
            anyhow::bail!("{USAGE}");
        };
        (id, rest_after)
    } else if let Some(after_flag) = rem
        .strip_prefix("--model")
        .filter(|s| s.starts_with(char::is_whitespace))
    {
        let Some((id, rest_after)) = split_first_token(after_flag.trim_start()) else {
            anyhow::bail!("{USAGE}");
        };
        (id, rest_after)
    } else {
        anyhow::bail!("{USAGE}");
    };
    if !trailing.trim().is_empty() {
        anyhow::bail!("{USAGE}");
    }
    Ok((preset, Some(model_id.to_string())))
}

pub fn reasoning_levels_for_session(
    preset: BackendPreset,
    model_id: Option<&str>,
    live_available: &[ModelInfo],
    has_live_config: bool,
) -> Vec<ModelInfo> {
    if !live_available.is_empty() {
        return live_available.to_vec();
    }
    if has_live_config {
        return Vec::new();
    }
    crate::backends::reasoning_levels_for(preset, model_id)
}

pub fn resolve_compact_target(
    settings: &HarnessSettings,
    active_backend: BackendPreset,
    active_model: Option<&str>,
) -> (BackendPreset, Option<String>) {
    let sum_backend = settings
        .compact_backend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| parse_backend_name(s).ok())
        .unwrap_or(active_backend);

    let sum_model = settings
        .compact_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            if backends_equivalent(sum_backend, active_backend) {
                active_model.map(ToString::to_string)
            } else {
                None
            }
        });

    (sum_backend, sum_model)
}

pub fn compact_reasoning_levels(
    settings: &HarnessSettings,
    active_backend: BackendPreset,
    active_model: Option<&str>,
    live_available: &[ModelInfo],
    has_live_config: bool,
) -> Vec<ModelInfo> {
    let (target_backend, target_model) =
        resolve_compact_target(settings, active_backend, active_model);
    if backends_equivalent(target_backend, active_backend)
        && target_model.as_deref() == active_model
    {
        reasoning_levels_for_session(
            target_backend,
            target_model.as_deref(),
            live_available,
            has_live_config,
        )
    } else {
        reasoning_levels_for_session(target_backend, target_model.as_deref(), &[], false)
    }
}

pub fn resolve_model_target_by_name(
    arg: &str,
    current_preset: BackendPreset,
    live_models: &[ModelInfo],
) -> Result<(Option<BackendPreset>, String), String> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Err("Model id cannot be empty.".to_string());
    }
    if let Some((backend_part, model_part)) = trimmed.split_once('/') {
        let model_id = model_part.trim();
        if model_id.is_empty() {
            return Err("Usage: /model <backend>/<model>".to_string());
        }
        let preset = if let Some(provider) = find_backend(backend_part) {
            provider.preset()
        } else {
            parse_backend_name(backend_part).map_err(|e| e.to_string())?
        };
        let target_backend = (!backends_equivalent(preset, current_preset)).then_some(preset);
        return Ok((target_backend, model_id.to_string()));
    }

    let current_models = merge_models(live_models.to_vec(), current_preset);
    if current_models.iter().any(|m| m.id == trimmed) {
        return Ok((None, trimmed.to_string()));
    }

    let mut matches: Vec<BackendPreset> = Vec::new();
    for provider in picker_backends() {
        let preset = provider.preset();
        if backends_equivalent(preset, current_preset) {
            continue;
        }
        if catalog_models_for(preset).iter().any(|m| m.id == trimmed) {
            matches.push(preset);
        }
    }

    match matches.as_slice() {
        [single] => Ok((Some(*single), trimmed.to_string())),
        [] => Ok((None, trimmed.to_string())),
        _ if matches
            .iter()
            .all(|p| matches!(p, BackendPreset::Claude | BackendPreset::ClaudeAdapter)) =>
        {
            Ok((Some(BackendPreset::Claude), trimmed.to_string()))
        }
        _ => Err(format!(
            "Model `{trimmed}` exists on multiple backends; specify `<backend>/{trimmed}`."
        )),
    }
}

/// How much of the event stream a one-shot (`-p`) run prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum OutputFilter {
    /// Status lines, tool calls, previews and agent text (legacy behavior).
    #[default]
    Raw,
    /// Agent text and errors only; suppress status/tool/preview noise.
    Clean,
    /// Only the final assistant text, printed once on stdout.
    Final,
}

/// What one event contributes to one-shot output.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OneshotEventOutput {
    Stdout(String),
    Stderr(String),
    /// Final mode: accumulate and print only after the turn completes.
    FinalText(String),
    None,
}

pub(crate) fn oneshot_event_output(
    ev: &HarnessEvent,
    filter: OutputFilter,
    show_thoughts: bool,
) -> OneshotEventOutput {
    match ev {
        HarnessEvent::AgentChunk(chunk) => match filter {
            OutputFilter::Raw | OutputFilter::Clean => OneshotEventOutput::Stdout(chunk.clone()),
            OutputFilter::Final => OneshotEventOutput::FinalText(chunk.clone()),
        },
        HarnessEvent::Error(err) if filter != OutputFilter::Final => {
            OneshotEventOutput::Stderr(format!("[error] {err}"))
        }
        HarnessEvent::ThoughtChunk(chunk) if filter == OutputFilter::Raw && show_thoughts => {
            OneshotEventOutput::Stderr(format!("[thought] {chunk}"))
        }
        HarnessEvent::ToolCall { title, status, .. } if filter == OutputFilter::Raw => {
            OneshotEventOutput::Stderr(format!("[tool] {title} ({status})"))
        }
        HarnessEvent::ToolUpdate { title, status, .. } if filter == OutputFilter::Raw => {
            let status_str = status.as_deref().unwrap_or("");
            if matches!(status_str, "completed" | "failed" | "error" | "cancelled") {
                let title_str = title.as_deref().unwrap_or("tool");
                OneshotEventOutput::Stderr(format!("[tool] {title_str} ({status_str})"))
            } else {
                OneshotEventOutput::None
            }
        }
        HarnessEvent::BlockedBuiltinTool { title } if filter == OutputFilter::Raw => {
            OneshotEventOutput::Stderr(format!("[blocked built-in tool] {title}"))
        }
        HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error,
        } if filter == OutputFilter::Raw => {
            if *is_error {
                OneshotEventOutput::Stderr(format!("[err] [harness:{name}] {summary}"))
            } else {
                OneshotEventOutput::Stderr(format!("[harness:{name}] {summary}"))
            }
        }
        HarnessEvent::Status(status) if filter == OutputFilter::Raw => {
            OneshotEventOutput::Stderr(format!("[status] {status}"))
        }
        _ => OneshotEventOutput::None,
    }
}

/// Formats the concise one-shot status line for a connected remote session.
pub fn format_remote_status_line(
    backend: BackendPreset,
    model: Option<&str>,
    account: Option<&str>,
) -> String {
    let model = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let account = account
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("none");
    format!("[remote] backend={backend} model={model} account={account}")
}

/// Emits the concise `[remote]` status line to stderr before a remote one-shot turn when
/// `output_filter == OutputFilter::Raw`.
pub async fn emit_remote_oneshot_status(session: &AcpSession, output_filter: OutputFilter) {
    if output_filter != OutputFilter::Raw {
        return;
    }
    let model = session.models().read().await.current_model.clone();
    let account = session.account();
    eprintln!(
        "{}",
        format_remote_status_line(session.backend(), model.as_deref(), account.as_deref())
    );
    let _ = io::stderr().flush();
}

pub async fn run_oneshot(
    mut session: AcpSession,
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    prompt: String,
    show_thoughts: bool,
    output_filter: OutputFilter,
) -> anyhow::Result<()> {
    let event_task = tokio::spawn(async move {
        let mut final_text = String::new();
        while let Some(ev) = events.recv().await {
            if let HarnessEvent::PermissionPrompt(pending) = ev {
                let title = pending.title.clone();
                respond_permission(pending, PermissionDecision::Reject);
                if output_filter == OutputFilter::Raw {
                    eprintln!("[permission rejected in non-interactive mode] {title}");
                }
                continue;
            }
            match oneshot_event_output(&ev, output_filter, show_thoughts) {
                OneshotEventOutput::Stdout(text) => {
                    print!("{text}");
                    let _ = io::stdout().flush();
                }
                OneshotEventOutput::Stderr(text) => {
                    eprintln!("{text}");
                    let _ = io::stderr().flush();
                }
                OneshotEventOutput::FinalText(text) => final_text.push_str(&text),
                OneshotEventOutput::None => {}
            }
        }
        final_text
    });

    let prompt_result = tokio::select! {
        res = session.prompt(&prompt) => Some(res),
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\n[cancelling...]");
            let _ = session.cancel().await;
            None
        }
    };

    let _ = session.shutdown().await;
    drop(session);
    let final_text = event_task.await.unwrap_or_default();

    let is_in_band_quota = matches!(
        &prompt_result,
        Some(Err(err)) if err.downcast_ref::<InBandQuotaError>().is_some()
    );
    if !is_in_band_quota {
        if output_filter == OutputFilter::Final {
            if !final_text.is_empty() {
                print!("{final_text}");
                if !final_text.ends_with('\n') {
                    println!();
                }
                let _ = io::stdout().flush();
            }
        } else {
            println!();
        }
    }

    if let Some(Err(err)) = prompt_result {
        return Err(err);
    }
    Ok(())
}

/// Maximum number of connection/turn attempts in a single `-p` one-shot run when an in-band
/// quota warning triggers account failover.
pub const MAX_ONESHOT_QUOTA_ATTEMPTS: usize = 4;

/// True when a reconnect error indicates the account pool is exhausted/cooling down, so callers
/// should preserve the prior [`InBandQuotaError`] (keeping exit code 75) rather than masking it.
pub fn is_account_pool_exhausted_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    (msg.contains("all ") && msg.contains("accounts are unavailable")) || is_quota_error(&msg)
}

/// Checks whether a local account store still has another eligible account outside `seen_accounts`.
pub fn local_has_eligible_account_outside(
    store: &AccountStore,
    cfg: &HarnessConfig,
    seen_accounts: &[String],
) -> bool {
    let strategy = load_settings().account_strategy;
    select_with_hint(
        store,
        cfg.backend,
        None,
        cfg.resume_session.as_deref(),
        strategy,
        seen_accounts,
        Some(&AffinityHint {
            cwd: Some(cfg.cwd.clone()),
            model: cfg.model.clone(),
            parent_account: None,
        }),
    )
    .ok()
    .and_then(|sel| sel.account)
    .is_some_and(|acc| !seen_accounts.iter().any(|seen| seen == &acc.name))
}

/// Runs a one-shot `-p` turn via `switcher`, automatically retrying on the next eligible account
/// within the same invocation when an [`InBandQuotaError`] occurs (instead of immediately exiting
/// 75).
///
/// Retries are bounded by [`MAX_ONESHOT_QUOTA_ATTEMPTS`], skipped when an explicit `--account`
/// pin or custom command is active, and stop immediately if no unseen healthy account remains
/// (preserving the [`InBandQuotaError`] so the process exits with code 75).
pub async fn run_oneshot_with_quota_failover(
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    prompt: String,
    show_thoughts: bool,
    output_filter: OutputFilter,
) -> anyhow::Result<()> {
    let cfg = &switcher.base_config;
    let explicit_account = cfg.account.is_some();
    let is_remote = switcher.remote_addr.is_some();
    let mut seen_accounts: Vec<String> = Vec::new();
    let mut attempt = 0usize;
    let mut last_quota_err: Option<anyhow::Error> = None;

    loop {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut session = match with_excluded_accounts(
            seen_accounts.clone(),
            switcher.connect_initial_with_events(guard, cfg, tx),
        )
        .await
        {
            Ok(s) => s,
            Err(connect_err) => {
                if attempt > 0
                    && is_account_pool_exhausted_error(&connect_err)
                    && let Some(quota_err) = last_quota_err.take()
                {
                    return Err(quota_err);
                }
                return Err(connect_err);
            }
        };
        let used_account = session.account();
        if attempt > 0
            && let Some(ref acct) = used_account
            && seen_accounts.iter().any(|s| s == acct)
        {
            // Server or local router handed back an already-exhausted account; stop without
            // sending another prompt to it.
            session.shutdown().await;
            if let Some(quota_err) = last_quota_err.take() {
                return Err(quota_err);
            }
        }
        if is_remote {
            emit_remote_oneshot_status(&session, output_filter).await;
        }
        let used_backend = session.backend().to_string();
        let res = run_oneshot(session, rx, prompt.clone(), show_thoughts, output_filter).await;
        let err = match res {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        let Some(in_band) = err.downcast_ref::<InBandQuotaError>() else {
            return Err(err);
        };
        attempt += 1;
        if explicit_account || cfg.custom_cmd.is_some() || attempt >= MAX_ONESHOT_QUOTA_ATTEMPTS {
            return Err(err);
        }
        let failed_account = in_band.account.clone().or(used_account);
        if let Some(ref acct) = failed_account
            && !seen_accounts.iter().any(|s| s == acct)
        {
            seen_accounts.push(acct.clone());
        }
        let warning = in_band.warning.clone();

        if !is_remote {
            let Some(ref acct) = failed_account else {
                return Err(err);
            };
            let store = AccountStore::open_for_runtime().ok();
            if let (Some(store), Some(family)) =
                (store.as_ref(), AccountBackend::from_preset(cfg.backend))
            {
                mark_session_quota_group_exhausted(
                    store,
                    acct,
                    family,
                    cfg.model.as_deref(),
                    parse_reset_time_now(&warning),
                );
            }
            let has_other = store.as_ref().is_some_and(|store| {
                local_has_eligible_account_outside(store, cfg, &seen_accounts)
            });
            if !has_other {
                return Err(err);
            }
            eprintln!(
                "[quota] {used_backend} hit quota ({warning}); retrying on next eligible account..."
            );
        } else {
            eprintln!(
                "[quota] {used_backend} hit quota ({warning}); retrying on next eligible remote account..."
            );
        }
        last_quota_err = Some(err);
    }
}

pub fn split_first_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(idx) => Some((&s[..idx], &s[idx..])),
        None => Some((s, "")),
    }
}

pub fn respond_permission(pending: PendingPermission, decision: PermissionDecision) {
    let _ = pending.reply.send(decision);
}

pub fn compact_preview(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = collapsed.chars().take(keep).collect();
    out.push_str("...");
    out
}

pub const MODEL_CHANGE_CACHE_NOTICE: &str =
    "Note: prompt cache will be rebuilt on the next request (full input price).";
pub const REASONING_CHANGE_CACHE_NOTICE: &str =
    "Note: thinking change may invalidate part of the cache.";

/// Returns the notice to show when switching model and/or reasoning mid-session, or None.
/// `has_turns`: session already has turns; `*_changed`: requested value differs from the current one.
pub fn cache_change_notice(
    has_turns: bool,
    model_changed: bool,
    reasoning_changed: bool,
) -> Option<&'static str> {
    if !has_turns {
        return None;
    }
    if model_changed {
        Some(MODEL_CHANGE_CACHE_NOTICE)
    } else if reasoning_changed {
        Some(REASONING_CHANGE_CACHE_NOTICE)
    } else {
        None
    }
}

/// Returns `true` when `requested` differs from `current` (case-insensitive, trimmed).
/// A missing (`None`) or empty `current` value counts as changed.
pub fn setting_value_changed(current: Option<&str>, requested: &str) -> bool {
    let req = requested.trim();
    match current.map(str::trim) {
        Some(cur) if !cur.is_empty() => !cur.eq_ignore_ascii_case(req),
        _ => true,
    }
}

/// Builds the replay context carried from the old session into a fresh session opened by
/// a backend switch (D1). Honors the `backend_switch_replay` setting (default on) and the
/// resume replay budget (`replay_budget_tokens` / `replay_resume_chars`, D2).
///
/// Returns `None` when the feature is disabled or the session has no recorded turns
/// (e.g. history persistence is off or the session is brand new).
pub fn backend_switch_replay_from_entries(
    entries: &[HistoryEntry],
    settings: &HarnessSettings,
) -> Option<String> {
    if !settings.backend_switch_replay_enabled() {
        return None;
    }
    let replay = HistoryStore::format_replay_context(entries, settings.replay_resume_chars());
    (!replay.is_empty()).then_some(replay)
}

/// [`backend_switch_replay_from_entries`] for the currently active session: loads the
/// session's persisted history and builds the replay context.
pub fn backend_switch_replay_context(session: &AcpSession) -> Option<String> {
    let entries = session
        .history_store()
        .load_entries(session.session_id())
        .unwrap_or_default();
    backend_switch_replay_from_entries(&entries, &load_settings())
}

#[cfg(test)]
mod cache_notice_tests {
    use super::*;

    #[test]
    fn no_notice_without_prior_turns() {
        assert_eq!(cache_change_notice(false, false, false), None);
        assert_eq!(cache_change_notice(false, true, false), None);
        assert_eq!(cache_change_notice(false, false, true), None);
        assert_eq!(cache_change_notice(false, true, true), None);
    }

    #[test]
    fn no_notice_when_nothing_changed() {
        assert_eq!(cache_change_notice(true, false, false), None);
    }

    #[test]
    fn model_change_notice_subsumes_reasoning() {
        assert_eq!(
            cache_change_notice(true, true, false),
            Some(MODEL_CHANGE_CACHE_NOTICE)
        );
        assert_eq!(
            cache_change_notice(true, true, true),
            Some(MODEL_CHANGE_CACHE_NOTICE)
        );
    }

    #[test]
    fn reasoning_change_notice_when_only_reasoning_changed() {
        assert_eq!(
            cache_change_notice(true, false, true),
            Some(REASONING_CHANGE_CACHE_NOTICE)
        );
    }

    #[test]
    fn setting_value_changed_compares_case_insensitively_and_trimmed() {
        assert!(setting_value_changed(None, "opus"));
        assert!(setting_value_changed(Some(""), "opus"));
        assert!(setting_value_changed(Some("   "), "opus"));
        assert!(!setting_value_changed(Some("opus"), "opus"));
        assert!(!setting_value_changed(Some("  Opus "), "opus "));
        assert!(setting_value_changed(Some("opus"), "sonnet"));
    }

    #[test]
    fn backend_switch_replay_honors_setting_and_budget() {
        use crate::history::HistoryEntry;

        let entries = vec![
            HistoryEntry::Turn {
                role: "user".to_string(),
                text: "hello there".to_string(),
                ts_secs: 1,
                model: None,
            },
            HistoryEntry::Turn {
                role: "assistant".to_string(),
                text: "hi!".to_string(),
                ts_secs: 2,
                model: None,
            },
        ];

        // Default: replay enabled, wrapped in the standard replay header.
        let replay = backend_switch_replay_from_entries(&entries, &HarnessSettings::default())
            .expect("replay context by default");
        assert!(replay.starts_with("[Previous Conversation History]"));
        assert!(replay.contains("User: hello there"));
        assert!(replay.contains("Assistant: hi!"));

        // Disabled via settings -> no context.
        let disabled = HarnessSettings {
            backend_switch_replay: Some(false),
            ..Default::default()
        };
        assert!(backend_switch_replay_from_entries(&entries, &disabled).is_none());

        // Token budget (D2): chars ≈ tokens * 4 bounds the produced context.
        let tight = HarnessSettings {
            replay_budget_tokens: Some(64),
            ..Default::default()
        };
        let bounded =
            backend_switch_replay_from_entries(&entries, &tight).expect("budgeted replay");
        assert!(bounded.chars().count() <= 64 * 4);
        // Most recent turn is kept when the budget is tight.
        assert!(bounded.contains("Assistant: hi!"));

        // Empty history -> no context even when enabled.
        assert!(backend_switch_replay_from_entries(&[], &HarnessSettings::default()).is_none());
    }
}

/// F27 client-side helpers for the serve/connect file transfer channel.
///
/// The explicit approval gate is enforced here, before any chunk is read or written:
/// plan mode denies transfers, auto-read allows downloads only, ask mode calls the
/// supplied confirmation callback, and auto-all allows both directions. Files are
/// sanitized and confined with WorkspaceGuard.
pub mod file_transfer {
    use std::fs;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};

    use anyhow::{Context, bail};

    use crate::config::PermissionMode;
    use crate::tools::{WorkspaceGuard, content_hash};

    /// Chunk size used on the wire (matches F26 and the file RPCs).
    pub const CHUNK_BYTES: usize = 128 * 1024;
    /// Maximum client transfer size.
    pub const MAX_BYTES: u64 = 32 * 1024 * 1024;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Direction {
        Upload,
        Download,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TransferRequest {
        pub direction: Direction,
        pub name: String,
        pub size: u64,
        pub sha256: String,
    }

    /// True when the mode cannot proceed without asking the user.
    pub fn requires_prompt(mode: PermissionMode, direction: Direction) -> bool {
        match mode {
            PermissionMode::Plan => false,
            PermissionMode::AutoRead => direction == Direction::Upload,
            PermissionMode::Ask => true,
            PermissionMode::AutoAll => false,
        }
    }

    /// Enforces the permission mode. In Ask mode the callback must return true.
    pub fn check_approval(
        mode: PermissionMode,
        req: &TransferRequest,
        mut confirm: impl FnMut(&TransferRequest) -> bool,
    ) -> anyhow::Result<()> {
        match mode {
            PermissionMode::Plan => bail!("file transfers are disabled in plan mode"),
            PermissionMode::AutoAll => Ok(()),
            PermissionMode::AutoRead if req.direction == Direction::Download => Ok(()),
            PermissionMode::AutoRead => {
                bail!("auto-read mode does not allow outgoing file transfers")
            }
            PermissionMode::Ask => {
                if confirm(req) {
                    Ok(())
                } else {
                    bail!("file transfer rejected by the user")
                }
            }
        }
    }

    /// Strips directories, rejects dot names and replaces dangerous characters.
    pub fn sanitize_name(raw: &str) -> anyhow::Result<String> {
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
        if base.is_empty() || base == "." || base == ".." {
            bail!("invalid file name");
        }
        let mut out = String::with_capacity(base.len());
        for ch in base.chars() {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                out.push('_');
            } else {
                out.push(ch);
            }
        }
        let out = out.trim_matches('.').to_string();
        if out.is_empty() || out.len() > 200 {
            bail!("invalid file name");
        }
        Ok(out)
    }

    /// Streaming upload source: hashes once up front (the server needs the digest in start),
    /// then yields at most CHUNK_BYTES per call.
    pub struct UploadSource {
        file: fs::File,
        pub name: String,
        pub size: u64,
        pub sha256: String,
        offset: u64,
    }

    impl UploadSource {
        pub fn open(guard: &WorkspaceGuard, path: &str) -> anyhow::Result<Self> {
            let resolved = guard
                .resolve_existing(path)
                .with_context(|| format!("cannot open upload source {path}"))?;
            let meta = fs::metadata(&resolved)
                .with_context(|| format!("cannot stat {}", resolved.display()))?;
            if !meta.is_file() {
                bail!("upload source is not a regular file");
            }
            if meta.len() > MAX_BYTES {
                bail!("file exceeds maximum transfer size of {MAX_BYTES} bytes");
            }
            let mut file = fs::File::open(&resolved)
                .with_context(|| format!("cannot open {}", resolved.display()))?;
            let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
            let mut buf = vec![0u8; CHUNK_BYTES];
            loop {
                let n = file
                    .read(&mut buf)
                    .context("failed to hash upload source")?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            file.seek(SeekFrom::Start(0))?;
            let name = sanitize_name(
                resolved
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file"),
            )?;
            Ok(Self {
                file,
                name,
                size: meta.len(),
                sha256: harness_core::fleet::proto::digest_hex(&hasher.finish()),
                offset: 0,
            })
        }

        /// Next chunk (None at EOF).
        pub fn next_chunk(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
            if self.offset >= self.size {
                return Ok(None);
            }
            let remaining = (self.size - self.offset) as usize;
            let mut buf = vec![0u8; remaining.min(CHUNK_BYTES)];
            let n = self
                .file
                .read(&mut buf)
                .context("failed to read upload chunk")?;
            if n == 0 {
                return Ok(None);
            }
            buf.truncate(n);
            self.offset += n as u64;
            Ok(Some(buf))
        }

        pub fn reset(&mut self) -> anyhow::Result<()> {
            self.file.seek(SeekFrom::Start(0))?;
            self.offset = 0;
            Ok(())
        }
    }

    /// Receives download chunks with size + SHA-256 verification, writing to a temp file
    /// inside the workspace and renaming only after both checks pass. Existing names get
    /// a " (1)" suffix (no overwrite).
    pub fn receive_chunks(
        guard: &WorkspaceGuard,
        name: &str,
        size: u64,
        sha256: &str,
        chunks: impl IntoIterator<Item = Vec<u8>>,
    ) -> anyhow::Result<PathBuf> {
        if size > MAX_BYTES {
            bail!("file exceeds maximum transfer size of {MAX_BYTES} bytes");
        }
        let name = sanitize_name(name)?;
        let target = unique_target(guard, &name)?;
        let temp = guard.resolve_for_write(&format!(
            ".mh-recv-{}-{}.part",
            std::process::id(),
            content_hash(name.as_bytes())
        ))?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temp)
            .with_context(|| format!("cannot create {}", temp.display()))?;
        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        let mut total = 0u64;
        for chunk in chunks {
            if chunk.len() > CHUNK_BYTES {
                let _ = fs::remove_file(&temp);
                bail!("oversized transfer chunk");
            }
            total += chunk.len() as u64;
            if total > size || total > MAX_BYTES {
                let _ = fs::remove_file(&temp);
                bail!("received more bytes than declared");
            }
            file.write_all(&chunk)?;
            hasher.update(&chunk);
        }
        let actual = harness_core::fleet::proto::digest_hex(&hasher.finish());
        if total != size || !actual.eq_ignore_ascii_case(sha256) {
            let _ = fs::remove_file(&temp);
            bail!("download verification failed (size or SHA-256 mismatch)");
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &target)
            .with_context(|| format!("cannot publish {}", target.display()))?;
        Ok(target)
    }

    /// Adds " (1)", " (2)" ... and confines the result to the workspace.
    pub fn unique_target(guard: &WorkspaceGuard, name: &str) -> anyhow::Result<PathBuf> {
        let path = Path::new(name);
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
        let ext = path.extension().and_then(|s| s.to_str());
        for i in 0..10_000 {
            let candidate = if i == 0 {
                name.to_string()
            } else {
                match ext {
                    Some(ext) => format!("{stem} ({i}).{ext}"),
                    None => format!("{stem} ({i})"),
                }
            };
            let resolved = guard.resolve_for_write(&candidate)?;
            if !resolved.exists() {
                return Ok(resolved);
            }
        }
        bail!("cannot find a free destination name");
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn req(direction: Direction) -> TransferRequest {
            TransferRequest {
                direction,
                name: "a.txt".into(),
                size: 5,
                sha256: harness_core::update::sha256_hex(b"hello"),
            }
        }

        #[test]
        fn approval_gate_respects_every_permission_mode() {
            assert!(
                check_approval(PermissionMode::Plan, &req(Direction::Download), |_| true).is_err()
            );
            assert!(
                check_approval(PermissionMode::AutoAll, &req(Direction::Upload), |_| false).is_ok()
            );
            assert!(
                check_approval(PermissionMode::AutoRead, &req(Direction::Download), |_| {
                    false
                })
                .is_ok()
            );
            assert!(
                check_approval(PermissionMode::AutoRead, &req(Direction::Upload), |_| true)
                    .is_err()
            );
            assert!(
                check_approval(PermissionMode::Ask, &req(Direction::Upload), |_| false).is_err()
            );
            assert!(check_approval(PermissionMode::Ask, &req(Direction::Upload), |_| true).is_ok());
            assert!(requires_prompt(PermissionMode::Ask, Direction::Download));
            assert!(!requires_prompt(
                PermissionMode::AutoAll,
                Direction::Download
            ));
        }

        #[test]
        fn upload_source_streams_chunks_and_hashes() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.bin");
            let data: Vec<u8> = (0..(CHUNK_BYTES + 17)).map(|i| (i % 251) as u8).collect();
            fs::write(&path, &data).unwrap();
            let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
            let mut src = UploadSource::open(&guard, "a.bin").unwrap();
            assert_eq!(src.size, data.len() as u64);
            assert_eq!(src.sha256, harness_core::update::sha256_hex(&data));
            let mut collected = Vec::new();
            while let Some(chunk) = src.next_chunk().unwrap() {
                assert!(chunk.len() <= CHUNK_BYTES);
                collected.extend_from_slice(&chunk);
            }
            assert_eq!(collected, data);
            assert!(src.next_chunk().unwrap().is_none());
        }

        #[test]
        fn receive_chunks_verifies_and_avoids_overwrite() {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("a.txt"), b"old").unwrap();
            let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
            let data = b"hello";
            let dest = receive_chunks(
                &guard,
                "a.txt",
                data.len() as u64,
                &harness_core::update::sha256_hex(data),
                vec![data.to_vec()],
            )
            .unwrap();
            assert!(dest.ends_with("a (1).txt"));
            assert_eq!(fs::read(&dest).unwrap(), data);
            assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), b"old");

            let err = receive_chunks(
                &guard,
                "b.txt",
                5,
                &harness_core::update::sha256_hex(b"other"),
                vec![b"hello".to_vec()],
            )
            .unwrap_err();
            assert!(err.to_string().contains("verification failed"));
            assert!(!dir.path().join("b.txt").exists());
        }

        #[test]
        fn names_are_sanitized_and_confined() {
            assert_eq!(sanitize_name("../a/b.txt").unwrap(), "b.txt");
            assert_eq!(sanitize_name("a:b?.txt").unwrap(), "a_b_.txt");
            assert!(sanitize_name("..").is_err());
            assert!(sanitize_name("").is_err());
        }
    }
}

#[cfg(test)]
mod native_compact_tests {
    use super::*;

    const MOCK: &str = r#"
import json, sys
fail = sys.argv[1] == "fail"
def send(m):
    sys.stdout.write(json.dumps(m) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    req = json.loads(line)
    method, rid, params = req.get("method"), req.get("id"), req.get("params") or {}
    ok = lambda result: send({"jsonrpc": "2.0", "id": rid, "result": result})
    if rid is None:
        continue
    if method == "initialize":
        ok({"protocolVersion": 1, "agentCapabilities": {}})
    elif method == "session/new":
        ok({"sessionId": "s1"})
    elif method == "session/prompt":
        text = params["prompt"][0]["text"]
        if fail and text.startswith("/compact"):
            send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32000, "message": "no such command"}})
            continue
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
              "update": {"sessionUpdate": "agent_message_chunk",
                         "content": {"type": "text", "text": text}}}})
        ok({"stopReason": "end_turn"})
"#;

    async fn open(
        dir: &std::path::Path,
        mode: &str,
    ) -> (AcpSession, mpsc::UnboundedReceiver<HarnessEvent>) {
        let script = dir.join("mock.py");
        std::fs::write(&script, MOCK).unwrap();
        let config = HarnessConfig {
            backend: BackendPreset::Claude,
            custom_cmd: Some(format!("python3 -I {} {mode}", script.display())),
            cwd: dir.to_path_buf(),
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
        let guard = WorkspaceGuard::new(dir.to_path_buf(), false).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let session = AcpSession::connect_local(&config, guard, tx, false)
            .await
            .unwrap();
        (session, rx)
    }

    async fn chunk(rx: &mut mpsc::UnboundedReceiver<HarnessEvent>) -> String {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(HarnessEvent::AgentChunk(text))) => return text,
                Ok(Some(_)) => {}
                other => panic!("no agent chunk: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn native_compact_is_sent_verbatim_on_the_active_session() {
        let dir = tempfile::tempdir().unwrap();
        let (session, mut rx) = open(dir.path(), "ok").await;
        let on = HarnessSettings {
            native_compact: true,
            ..Default::default()
        };
        assert!(
            try_native_compact(&session, &HarnessSettings::default(), None)
                .await
                .is_none(),
            "disabled by default"
        );
        let fresh = try_native_compact(&session, &on, None).await.unwrap();
        assert!(fresh.is_err(), "nothing to compact yet");

        session.prompt("hello").await.unwrap();
        chunk(&mut rx).await;
        try_native_compact(&session, &on, Some("keep tests"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(chunk(&mut rx).await, "/compact keep tests");
    }

    #[tokio::test]
    async fn native_compact_failure_asks_for_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (session, mut rx) = open(dir.path(), "fail").await;
        session.prompt("hello").await.unwrap();
        chunk(&mut rx).await;
        let on = HarnessSettings {
            native_compact: true,
            ..Default::default()
        };
        let res = try_native_compact(&session, &on, None).await.unwrap();
        assert!(res.unwrap_err().to_string().contains("no such command"));
    }

    fn sample_events() -> Vec<HarnessEvent> {
        vec![
            HarnessEvent::AgentChunk("answer".into()),
            HarnessEvent::ThoughtChunk("thinking".into()),
            HarnessEvent::Status("connected".into()),
            HarnessEvent::ToolCall {
                id: "1".into(),
                title: "read".into(),
                status: "running".into(),
            },
            HarnessEvent::ToolUpdate {
                id: "1".into(),
                title: Some("read".into()),
                status: Some("completed".into()),
                output: None,
            },
            HarnessEvent::HarnessToolExecuted {
                name: "read".into(),
                summary: "a.txt".into(),
                is_error: false,
            },
            HarnessEvent::BlockedBuiltinTool {
                title: "Bash".into(),
            },
            HarnessEvent::Error("boom".into()),
        ]
    }

    #[test]
    fn output_filter_raw_keeps_status_tools_and_agent_text() {
        let events = sample_events();
        assert_eq!(
            oneshot_event_output(&events[0], OutputFilter::Raw, false),
            OneshotEventOutput::Stdout("answer".into())
        );
        assert_eq!(
            oneshot_event_output(&events[2], OutputFilter::Raw, false),
            OneshotEventOutput::Stderr("[status] connected".into())
        );
        assert_eq!(
            oneshot_event_output(&events[3], OutputFilter::Raw, false),
            OneshotEventOutput::Stderr("[tool] read (running)".into())
        );
        assert_eq!(
            oneshot_event_output(&events[4], OutputFilter::Raw, false),
            OneshotEventOutput::Stderr("[tool] read (completed)".into())
        );
        assert_eq!(
            oneshot_event_output(&events[5], OutputFilter::Raw, false),
            OneshotEventOutput::Stderr("[harness:read] a.txt".into())
        );
        assert_eq!(
            oneshot_event_output(&events[6], OutputFilter::Raw, false),
            OneshotEventOutput::Stderr("[blocked built-in tool] Bash".into())
        );
        assert_eq!(
            oneshot_event_output(&events[7], OutputFilter::Raw, false),
            OneshotEventOutput::Stderr("[error] boom".into())
        );
        assert_eq!(
            oneshot_event_output(&events[1], OutputFilter::Raw, true),
            OneshotEventOutput::Stderr("[thought] thinking".into())
        );
        assert_eq!(
            oneshot_event_output(&events[1], OutputFilter::Raw, false),
            OneshotEventOutput::None
        );
    }

    #[test]
    fn output_filter_clean_keeps_agent_text_and_errors_only() {
        let events = sample_events();
        assert_eq!(
            oneshot_event_output(&events[0], OutputFilter::Clean, false),
            OneshotEventOutput::Stdout("answer".into())
        );
        assert_eq!(
            oneshot_event_output(&events[7], OutputFilter::Clean, false),
            OneshotEventOutput::Stderr("[error] boom".into())
        );
        for event in &events[1..7] {
            assert_eq!(
                oneshot_event_output(event, OutputFilter::Clean, true),
                OneshotEventOutput::None,
                "clean must suppress {event:?}"
            );
        }
    }

    #[test]
    fn output_filter_final_keeps_only_final_agent_text() {
        let events = sample_events();
        assert_eq!(
            oneshot_event_output(&events[0], OutputFilter::Final, false),
            OneshotEventOutput::FinalText("answer".into())
        );
        for event in &events[1..] {
            assert_eq!(
                oneshot_event_output(event, OutputFilter::Final, true),
                OneshotEventOutput::None,
                "final must suppress {event:?}"
            );
        }
    }

    #[test]
    fn resolve_allowed_tools_defaults_explicit_and_conflict() {
        let interactive = resolve_allowed_tools(None, None, Toolset::Interactive).unwrap();
        assert_eq!(
            interactive,
            vec!["ls", "read", "edit", "shell", "search", "subagent", "fleet"]
        );

        let cli = resolve_allowed_tools(None, None, Toolset::Cli).unwrap();
        assert_eq!(
            cli,
            vec!["ls", "read", "edit", "shell", "search", "subagent"]
        );

        let ro =
            resolve_allowed_tools(Some(Toolset::ReadOnly), None, Toolset::Interactive).unwrap();
        assert_eq!(ro, vec!["ls", "read", "search"]);

        let spec = resolve_allowed_tools(None, Some("workspace-read,exec"), Toolset::Cli).unwrap();
        assert_eq!(spec, vec!["ls", "read", "shell", "search"]);

        let err =
            resolve_allowed_tools(Some(Toolset::ReadOnly), Some("read"), Toolset::Interactive)
                .unwrap_err();
        assert!(
            err.to_string()
                .contains("--toolset and --tools cannot be combined")
        );
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;

    #[test]
    fn parse_remote_role_arg_accepts_roles_aliases_and_role_slash_backend() {
        for (raw, expected) in [
            ("fast", "fast"),
            ("FAST", "fast"),
            ("coder", "coder"),
            ("designer", "designer"),
            ("research", "research"),
            ("middle-manager", "coder"),
            ("Middle_Manager", "coder"),
            ("coder/claude", "coder/claude"),
            ("Middle-Manager/Claude", "coder/claude"),
            ("fast/agy", "fast/agy"),
            ("designer/opencode", "designer/opencode"),
            ("coder/gemini", "coder/gemini"),
            ("coder/claude-adapter", "coder/claude-adapter"),
            ("coder/codex", "coder/codex"),
            ("coder/codex-acp", "coder/codex"),
        ] {
            assert_eq!(
                parse_remote_role_arg(raw).unwrap(),
                expected,
                "role `{raw}`"
            );
        }

        for bad in [
            "",
            "   ",
            "wizard",
            "custom",
            "coder/",
            "/claude",
            "coder/custom",
            "coder/bogus",
            "coder/claude/extra",
        ] {
            assert!(
                parse_remote_role_arg(bad).is_err(),
                "expected rejection for `{bad}`"
            );
        }
    }

    #[test]
    fn remote_role_backend_error_lists_eligible_presets_in_catalog_order() {
        assert_eq!(
            parse_remote_role_arg("coder/custom")
                .unwrap_err()
                .to_string(),
            concat!(
                "role-based connections need backend ",
                "'agy', 'gemini', 'claude', 'claude-adapter', 'opencode' or 'codex'"
            )
        );
    }

    #[test]
    fn parse_remote_account_arg_validates_name_and_rejects_invalid() {
        for ok in ["efe-claude-1", "acc_2", "0work"] {
            assert_eq!(parse_remote_account_arg(ok).unwrap(), ok);
        }
        assert_eq!(
            parse_remote_account_arg("  efe-claude-1  ").unwrap(),
            "efe-claude-1"
        );
        for bad in ["", "   ", "default", "tag", "all", "../escape", "Bad"] {
            assert!(
                parse_remote_account_arg(bad).is_err(),
                "expected rejection for `{bad}`"
            );
        }
    }

    #[test]
    fn resolve_remote_role_and_backend_handles_pins_and_conflicts() {
        assert_eq!(
            resolve_remote_role_and_backend(None, None).unwrap(),
            (None, None)
        );
        assert_eq!(
            resolve_remote_role_and_backend(None, Some(BackendPreset::Claude)).unwrap(),
            (None, Some(BackendPreset::Claude))
        );
        assert_eq!(
            resolve_remote_role_and_backend(Some("coder".into()), None).unwrap(),
            (Some("coder".into()), None)
        );
        assert_eq!(
            resolve_remote_role_and_backend(Some("middle-manager".into()), None).unwrap(),
            (Some("coder".into()), None)
        );
        assert_eq!(
            resolve_remote_role_and_backend(Some("coder".into()), Some(BackendPreset::Claude))
                .unwrap(),
            (Some("coder".into()), Some(BackendPreset::Claude))
        );
        assert_eq!(
            resolve_remote_role_and_backend(Some("coder/claude".into()), None).unwrap(),
            (Some("coder".into()), Some(BackendPreset::Claude))
        );
        assert_eq!(
            resolve_remote_role_and_backend(
                Some("coder/claude".into()),
                Some(BackendPreset::Claude)
            )
            .unwrap(),
            (Some("coder".into()), Some(BackendPreset::Claude))
        );
        assert_eq!(
            resolve_remote_role_and_backend(Some("coder/agy".into()), Some(BackendPreset::Gemini))
                .unwrap(),
            (Some("coder".into()), Some(BackendPreset::Gemini))
        );

        assert!(
            resolve_remote_role_and_backend(Some("coder/claude".into()), Some(BackendPreset::Agy))
                .is_err()
        );
        assert!(
            resolve_remote_role_and_backend(
                Some("coder/claude-adapter".into()),
                Some(BackendPreset::Claude)
            )
            .is_err()
        );
        assert!(
            resolve_remote_role_and_backend(Some("coder".into()), Some(BackendPreset::Custom))
                .is_err()
        );
    }

    #[test]
    fn format_remote_status_line_formats_backend_model_and_account() {
        assert_eq!(
            format_remote_status_line(
                BackendPreset::Claude,
                Some("claude-sonnet-4-6"),
                Some("efe-claude-1")
            ),
            "[remote] backend=claude model=claude-sonnet-4-6 account=efe-claude-1"
        );
        assert_eq!(
            format_remote_status_line(BackendPreset::Agy, None, None),
            "[remote] backend=agy model=default account=none"
        );
        assert_eq!(
            format_remote_status_line(BackendPreset::OpenCode, Some("  "), Some("")),
            "[remote] backend=opencode model=default account=none"
        );
    }

    #[test]
    fn switcher_account_for_switch_clears_mismatched_remote_account() {
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let make =
            |override_backend: Option<BackendPreset>, account: Option<&str>| SessionSwitcher {
                base_config: HarnessConfig {
                    backend: override_backend.unwrap_or(BackendPreset::Agy),
                    account: account.map(str::to_string),
                    ..Default::default()
                },
                remote_addr: Some("127.0.0.1:7878".into()),
                remote_token: None,
                remote_tls: None,
                remote_backend_override: override_backend,
                remote_role: Some("coder".into()),
                events_tx: events_tx.clone(),
                interactive: true,
            };

        // Explicit backend switch from claude pin to agy drops claude account.
        let pinned = make(Some(BackendPreset::Claude), Some("efe-claude-1"));
        assert_eq!(
            pinned
                .account_for_switch(BackendPreset::Claude, true)
                .as_deref(),
            Some("efe-claude-1")
        );
        assert_eq!(pinned.account_for_switch(BackendPreset::Agy, true), None);
        assert_eq!(pinned.account_for_switch(BackendPreset::Agy, false), None);

        // Role-based session without backend override preserves account for /session & /compact,
        // but drops it on explicit /backend switch or cross-backend ephemeral summarizer.
        let role_only = make(None, Some("efe-claude-1"));
        assert_eq!(
            role_only
                .account_for_switch(BackendPreset::Claude, false)
                .as_deref(),
            Some("efe-claude-1")
        );
        assert_eq!(role_only.account_for_switch(BackendPreset::Agy, true), None);
    }

    async fn spawn_mock_quota_remote_server(
        script: Vec<(&'static str, Result<&'static str, &'static str>)>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use serde_json::{Value, json};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let prompts_seen = Arc::new(AtomicUsize::new(0));
        let prompts_seen_srv = Arc::clone(&prompts_seen);

        let handle = tokio::spawn(async move {
            for (idx, (acct, outcome)) in script.into_iter().enumerate() {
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
                    match outcome {
                        Err(handshake_err) => {
                            let welcome = json!({
                                "type": "welcome",
                                "ok": false,
                                "error": handshake_err,
                            });
                            let _ = writer.write_all(format!("{welcome}\n").as_bytes()).await;
                            let _ = writer.flush().await;
                        }
                        Ok(answer_text) => {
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
                                let n = lines.read_line(&mut line).await.unwrap_or(0);
                                if n == 0 {
                                    break;
                                }
                                let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                                    break;
                                };
                                let Some(id) = req.get("id").cloned() else {
                                    continue;
                                };
                                let method =
                                    req.get("method").and_then(Value::as_str).unwrap_or("");
                                match method {
                                    "initialize" => {
                                        let resp = json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": { "protocolVersion": 1, "agentInfo": { "name": "mock" } }
                                        });
                                        let _ =
                                            writer.write_all(format!("{resp}\n").as_bytes()).await;
                                    }
                                    "session/new" => {
                                        let resp = json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": { "sessionId": format!("mock-sess-{idx}") }
                                        });
                                        let _ =
                                            writer.write_all(format!("{resp}\n").as_bytes()).await;
                                    }
                                    "session/prompt" => {
                                        prompts_seen_conn.fetch_add(1, Ordering::SeqCst);
                                        let chunk = json!({
                                            "jsonrpc": "2.0",
                                            "method": "session/update",
                                            "params": {
                                                "sessionId": format!("mock-sess-{idx}"),
                                                "update": {
                                                    "sessionUpdate": "agent_message_chunk",
                                                    "content": { "type": "text", "text": answer_text }
                                                }
                                            }
                                        });
                                        let _ =
                                            writer.write_all(format!("{chunk}\n").as_bytes()).await;
                                        let resp = json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": { "stopReason": "end_turn" }
                                        });
                                        let _ =
                                            writer.write_all(format!("{resp}\n").as_bytes()).await;
                                    }
                                    _ => {
                                        let resp =
                                            json!({ "jsonrpc": "2.0", "id": id, "result": {} });
                                        let _ =
                                            writer.write_all(format!("{resp}\n").as_bytes()).await;
                                    }
                                }
                                let _ = writer.flush().await;
                            }
                        }
                    }
                });
            }
        });
        (addr, prompts_seen, handle)
    }

    #[tokio::test]
    async fn run_oneshot_with_quota_failover_retries_on_next_account_and_succeeds() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let (addr, prompts_seen, srv) = spawn_mock_quota_remote_server(vec![
            (
                "acc-1",
                Ok("⚠ Individual quota reached for Gemini. Resets in 2h9m7s."),
            ),
            ("acc-2", Ok("completed cleanly on acc-2")),
        ])
        .await;

        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let switcher = SessionSwitcher {
            base_config: HarnessConfig {
                backend: BackendPreset::Agy,
                cwd: guard.root().to_path_buf(),
                persist_history: false,
                ..Default::default()
            },
            remote_addr: Some(addr),
            remote_token: None,
            remote_tls: None,
            remote_backend_override: Some(BackendPreset::Agy),
            remote_role: None,
            events_tx,
            interactive: false,
        };

        run_oneshot_with_quota_failover(
            &switcher,
            &guard,
            "hello".to_string(),
            false,
            OutputFilter::Final,
        )
        .await
        .expect("should succeed after failing over to acc-2");
        assert_eq!(prompts_seen.load(Ordering::SeqCst), 2);
        srv.abort();
    }

    #[tokio::test]
    async fn run_oneshot_with_quota_failover_stops_on_same_account_exhausted_pool_and_pinned() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        // 1. Server returns the same exhausted account on reconnect -> stops without a 2nd prompt
        // and preserves InBandQuotaError.
        let (addr, prompts_seen, srv) = spawn_mock_quota_remote_server(vec![
            (
                "acc-1",
                Ok("⚠ Individual quota reached for Gemini. Resets in 1h."),
            ),
            ("acc-1", Ok("should never be prompted")),
        ])
        .await;
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let switcher = SessionSwitcher {
            base_config: HarnessConfig {
                backend: BackendPreset::Agy,
                cwd: guard.root().to_path_buf(),
                persist_history: false,
                ..Default::default()
            },
            remote_addr: Some(addr),
            remote_token: None,
            remote_tls: None,
            remote_backend_override: Some(BackendPreset::Agy),
            remote_role: None,
            events_tx,
            interactive: false,
        };
        let err = run_oneshot_with_quota_failover(
            &switcher,
            &guard,
            "hello".to_string(),
            false,
            OutputFilter::Final,
        )
        .await
        .expect_err("must stop when server repeats exhausted account");
        assert!(err.downcast_ref::<InBandQuotaError>().is_some());
        assert_eq!(prompts_seen.load(Ordering::SeqCst), 1);
        srv.abort();

        // 2. Reconnect fails because all remote accounts are cooling down -> preserves
        // InBandQuotaError so exit code 75 still triggers.
        let (addr, prompts_seen, srv) = spawn_mock_quota_remote_server(vec![
            (
                "acc-1",
                Ok("⚠ Individual quota reached for Gemini. Resets in 1h."),
            ),
            (
                "",
                Err("all agy accounts are unavailable; earliest cooldown reset in 3600s"),
            ),
        ])
        .await;
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let switcher = SessionSwitcher {
            base_config: HarnessConfig {
                backend: BackendPreset::Agy,
                cwd: guard.root().to_path_buf(),
                persist_history: false,
                ..Default::default()
            },
            remote_addr: Some(addr),
            remote_token: None,
            remote_tls: None,
            remote_backend_override: Some(BackendPreset::Agy),
            remote_role: None,
            events_tx,
            interactive: false,
        };
        let err = run_oneshot_with_quota_failover(
            &switcher,
            &guard,
            "hello".to_string(),
            false,
            OutputFilter::Final,
        )
        .await
        .expect_err("must return InBandQuotaError when pool is exhausted");
        assert!(err.downcast_ref::<InBandQuotaError>().is_some());
        assert_eq!(prompts_seen.load(Ordering::SeqCst), 1);
        srv.abort();

        // 3. Pinned --account never retries.
        let (addr, prompts_seen, srv) = spawn_mock_quota_remote_server(vec![
            (
                "acc-1",
                Ok("⚠ Individual quota reached for Gemini. Resets in 1h."),
            ),
            ("acc-2", Ok("must not be reached")),
        ])
        .await;
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let switcher = SessionSwitcher {
            base_config: HarnessConfig {
                backend: BackendPreset::Agy,
                cwd: guard.root().to_path_buf(),
                account: Some("acc-1".to_string()),
                persist_history: false,
                ..Default::default()
            },
            remote_addr: Some(addr),
            remote_token: None,
            remote_tls: None,
            remote_backend_override: Some(BackendPreset::Agy),
            remote_role: None,
            events_tx,
            interactive: false,
        };
        let err = run_oneshot_with_quota_failover(
            &switcher,
            &guard,
            "hello".to_string(),
            false,
            OutputFilter::Final,
        )
        .await
        .expect_err("pinned account must not retry");
        assert!(err.downcast_ref::<InBandQuotaError>().is_some());
        assert_eq!(prompts_seen.load(Ordering::SeqCst), 1);
        srv.abort();
    }

    #[test]
    fn local_has_eligible_account_outside_tracks_remaining_healthy_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let store = AccountStore::open(dir.path().join("accounts"));
        store
            .add("acc-a", AccountBackend::Agy, Default::default())
            .unwrap();
        store
            .add("acc-b", AccountBackend::Agy, Default::default())
            .unwrap();
        store.set_enabled("acc-a", true).unwrap();
        store.set_enabled("acc-b", true).unwrap();

        let cfg = HarnessConfig {
            backend: BackendPreset::Agy,
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        };
        assert!(local_has_eligible_account_outside(
            &store,
            &cfg,
            &["acc-a".to_string()]
        ));
        assert!(!local_has_eligible_account_outside(
            &store,
            &cfg,
            &["acc-a".to_string(), "acc-b".to_string()]
        ));
    }
}
