use std::io::{self, Write};
use std::time::Duration;

use anyhow::Context as _;
use tokio::sync::mpsc;

use crate::acp::AcpSession;
use crate::acp::callbacks::{HarnessEvent, PendingPermission, PermissionDecision};
use crate::acp::types::ModelInfo;
use crate::backends::{catalog_models_for, find_backend, merge_models, picker_backends};
use crate::config::{BackendPreset, HarnessConfig, PermissionMode, parse_backend_name};
use crate::history::{HistoryEntry, HistoryStore};
use crate::settings::{
    DEFAULT_COMPACT_MAX_CHARS, HarnessSettings, build_compact_prompt,
    format_compacted_replay_context, format_transcript_for_compact, load_settings,
};
use crate::tls::TlsClientOptions;
use crate::tools::WorkspaceGuard;

#[derive(Clone)]
pub struct SessionSwitcher {
    pub base_config: HarnessConfig,
    pub remote_addr: Option<String>,
    pub remote_token: Option<String>,
    pub remote_tls: Option<TlsClientOptions>,
    pub remote_backend_override: Option<BackendPreset>,
    pub events_tx: mpsc::UnboundedSender<HarnessEvent>,
    pub interactive: bool,
}

impl SessionSwitcher {
    pub async fn connect_initial(&self, guard: &WorkspaceGuard) -> anyhow::Result<AcpSession> {
        if let Some(addr) = &self.remote_addr {
            AcpSession::connect_remote_with_tls(
                addr,
                self.remote_token.clone(),
                self.remote_tls.clone(),
                self.remote_backend_override,
                &self.base_config,
                guard.clone(),
                self.events_tx.clone(),
                self.interactive,
            )
            .await
        } else {
            AcpSession::connect_local(
                &self.base_config,
                guard.clone(),
                self.events_tx.clone(),
                self.interactive,
            )
            .await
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
            AcpSession::connect_remote_with_tls(
                addr,
                self.remote_token.clone(),
                self.remote_tls.clone(),
                Some(cfg.backend),
                cfg,
                guard.clone(),
                events_tx,
                interactive,
            )
            .await
        } else {
            AcpSession::connect_local(cfg, guard.clone(), events_tx, interactive).await
        }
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
        self.connect_with_config(&cfg, guard, self.events_tx.clone(), self.interactive)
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
        self.connect_session(
            guard,
            backend,
            model,
            reasoning,
            permission,
            None,
            self.base_config.persist_history,
            self.base_config.disable_mcp,
        )
        .await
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
    // TODO(C9): when the active backend is Claude and the agent exposes a native `/compact`
    // slash command, sending that as the prompt would reuse the warm prompt cache instead of a
    // cold summarizer session. Not implemented yet.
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

    let _ = new_session
        .set_pending_replay_context(format_compacted_replay_context(&summary))
        .await;
    let _ = new_session
        .record_system_note(&format!(
            "[Compacted Summary via {summarizer_label}]\n{summary}"
        ))
        .await;
    for sub in &subagents {
        let _ = new_session.history_store().append_subagent_with_role(
            new_session.session_id(),
            &sub.session_id,
            &sub.backend,
            sub.model.as_deref(),
            sub.worker.as_deref(),
            &sub.task_summary,
            &sub.status,
            sub.role.as_deref(),
        );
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

pub async fn run_oneshot(
    mut session: AcpSession,
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    prompt: String,
    show_thoughts: bool,
) -> anyhow::Result<()> {
    let event_task = tokio::spawn(async move {
        let mut in_thought = false;
        while let Some(ev) = events.recv().await {
            match ev {
                HarnessEvent::AgentChunk(chunk) => {
                    if in_thought {
                        eprintln!("\x1b[0m");
                        in_thought = false;
                    }
                    print!("{chunk}");
                    let _ = io::stdout().flush();
                }
                HarnessEvent::ThoughtChunk(chunk) if show_thoughts => {
                    if !in_thought {
                        eprint!("\x1b[2m[thought] ");
                        in_thought = true;
                    }
                    eprint!("{chunk}");
                    let _ = io::stderr().flush();
                }
                HarnessEvent::ToolCall { title, status, .. } => {
                    if in_thought {
                        eprintln!("\x1b[0m");
                        in_thought = false;
                    }
                    eprintln!("[tool] {title} ({status})");
                }
                HarnessEvent::ToolUpdate { title, status, .. } => {
                    let status_str = status.as_deref().unwrap_or("");
                    if matches!(status_str, "completed" | "failed" | "error" | "cancelled") {
                        if in_thought {
                            eprintln!("\x1b[0m");
                            in_thought = false;
                        }
                        let title_str = title.as_deref().unwrap_or("tool");
                        eprintln!("[tool] {title_str} ({status_str})");
                    }
                }
                HarnessEvent::BlockedBuiltinTool { title, .. } => {
                    if in_thought {
                        eprintln!("\x1b[0m");
                        in_thought = false;
                    }
                    eprintln!("[blocked built-in tool] {title}");
                }
                HarnessEvent::HarnessToolExecuted {
                    name,
                    summary,
                    is_error,
                } => {
                    if in_thought {
                        eprintln!("\x1b[0m");
                        in_thought = false;
                    }
                    if is_error {
                        eprintln!("[err] [harness:{name}] {summary}");
                    } else {
                        eprintln!("[harness:{name}] {summary}");
                    }
                }
                HarnessEvent::PermissionPrompt(pending) => {
                    if in_thought {
                        eprintln!("\x1b[0m");
                        in_thought = false;
                    }
                    let title = pending.title.clone();
                    respond_permission(pending, PermissionDecision::Reject);
                    eprintln!("[permission rejected in non-interactive mode] {title}");
                }
                HarnessEvent::Status(status) => {
                    if in_thought {
                        eprintln!("\x1b[0m");
                        in_thought = false;
                    }
                    eprintln!("[status] {status}");
                }
                HarnessEvent::Error(err) => {
                    if in_thought {
                        eprintln!("\x1b[0m");
                        in_thought = false;
                    }
                    eprintln!("[error] {err}");
                }
                #[allow(unreachable_patterns)]
                _ => {}
            }
        }
        if in_thought {
            eprintln!("\x1b[0m");
        }
    });

    let prompt_result = tokio::select! {
        res = session.prompt(&prompt) => Some(res),
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\n[cancelling...]");
            let _ = session.cancel().await;
            None
        }
    };

    println!();
    let _ = session.shutdown().await;
    drop(session);
    let _ = event_task.await;

    if let Some(Err(err)) = prompt_result {
        return Err(err);
    }
    Ok(())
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
        let bounded = backend_switch_replay_from_entries(&entries, &tight)
            .expect("budgeted replay");
        assert!(bounded.chars().count() <= 64 * 4);
        // Most recent turn is kept when the budget is tight.
        assert!(bounded.contains("Assistant: hi!"));

        // Empty history -> no context even when enabled.
        assert!(
            backend_switch_replay_from_entries(&[], &HarnessSettings::default()).is_none()
        );
    }
}
