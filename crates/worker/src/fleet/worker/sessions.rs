use super::*;

impl WorkerRuntime {
    #[cfg(feature = "acp")]
    pub(super) async fn running_session_snapshots(&self) -> Vec<RunningSessionInfo> {
        let tasks = self.active_tasks.lock().await;
        let mut out = Vec::new();
        for (task_id, entry) in tasks.iter() {
            let sid = entry.session_id.lock().ok().and_then(|g| g.clone());
            if let Some(session_id) = sid {
                out.push(RunningSessionInfo {
                    task_id: task_id.clone(),
                    session_id,
                    started_ms: entry.started_ms,
                    summary: entry.summary.clone(),
                    backend: entry.backend.clone(),
                    model: entry.model.clone(),
                });
            }
        }
        out
    }

    #[cfg(feature = "acp")]
    pub(super) async fn handle_sessions_list(&self, req: IncomingRequest) {
        let limit = if req.params.is_null() {
            SESSIONS_LIST_MAX
        } else {
            let params: SessionsListParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            };
            params
                .limit
                .unwrap_or(SESSIONS_LIST_MAX)
                .clamp(1, SESSIONS_LIST_MAX)
        };
        let running = self.running_session_snapshots().await;
        let cwd = self.guard.root().to_path_buf();
        let res = tokio::task::spawn_blocking(move || {
            let store = HistoryStore::default_store();
            list_worker_sessions(&store, &cwd, &running, limit)
        })
        .await;
        match res {
            Ok(Ok(val)) => {
                let _ = req.responder.ok(val).await;
            }
            Ok(Err(err)) => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("failed to list sessions: {err:#}"),
                    )
                    .await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("sessions/list task failed: {err}"),
                    )
                    .await;
            }
        }
    }

    #[cfg(feature = "acp")]
    pub(super) async fn handle_sessions_history(&self, req: IncomingRequest) {
        let params: SessionHistoryParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if let Err(err) = validate_session_id(&params.session_id) {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, format!("invalid session_id: {err}"))
                .await;
            return;
        }
        let max_bytes = params
            .max_bytes
            .unwrap_or(SESSION_HISTORY_MAX_BYTES)
            .min(SESSION_HISTORY_MAX_BYTES);
        let cwd = self.guard.root().to_path_buf();
        let sid = params.session_id;
        let res = tokio::task::spawn_blocking(move || {
            let store = HistoryStore::default_store();
            get_worker_session_history(&store, &cwd, &sid, max_bytes)
        })
        .await;
        match res {
            Ok(Ok(val)) => {
                let _ = req.responder.ok(val).await;
            }
            Ok(Err((code, msg))) => {
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("sessions/history task failed: {err}"),
                    )
                    .await;
            }
        }
    }
}

#[cfg(feature = "acp")]
#[derive(Debug, Clone)]
pub(super) struct RunningSessionInfo {
    pub(super) task_id: String,
    pub(super) session_id: String,
    pub(super) started_ms: u64,
    pub(super) summary: String,
    pub(super) backend: String,
    pub(super) model: Option<String>,
}

#[cfg(feature = "acp")]
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub(super) struct SessionsListParams {
    #[serde(default)]
    limit: Option<usize>,
}

#[cfg(feature = "acp")]
#[derive(Debug, Clone, serde::Deserialize)]
pub(super) struct SessionHistoryParams {
    session_id: String,
    #[serde(default)]
    max_bytes: Option<usize>,
}

#[cfg(feature = "acp")]
pub(super) fn sanitize_session_text(s: &str, max_chars: usize) -> String {
    truncate_chars(&redact_secrets(s), max_chars)
}

#[cfg(feature = "acp")]
pub(super) fn session_in_worker_cwd(
    store: &HistoryStore,
    cwd: &Path,
    session_id: &str,
) -> anyhow::Result<bool> {
    let sessions = store.list_sessions(Some(cwd), usize::MAX)?;
    Ok(sessions.iter().any(|s| s.session_id == session_id))
}

#[cfg(feature = "acp")]
pub(super) fn file_meta_matches_cwd(path: &Path, cwd: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let canonical_filter = std::fs::canonicalize(cwd).ok();
    let reader = StdBufReader::new(file.take(64 * 1024));
    for line in reader.lines().take(16) {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(HistoryEntry::Meta {
            cwd: stored_cwd, ..
        }) = serde_json::from_str::<HistoryEntry>(trimmed)
        {
            return cwd_matches(&stored_cwd, cwd, canonical_filter.as_deref());
        }
    }
    false
}

#[cfg(feature = "acp")]
pub(super) fn list_worker_sessions(
    store: &HistoryStore,
    cwd: &Path,
    running: &[RunningSessionInfo],
    limit: usize,
) -> anyhow::Result<Value> {
    let limit = limit.clamp(1, SESSIONS_LIST_MAX);
    let mut active_by_sid: HashMap<&str, &RunningSessionInfo> = HashMap::new();
    for r in running {
        active_by_sid.entry(r.session_id.as_str()).or_insert(r);
    }

    let mut seen_sids: HashSet<String> = HashSet::new();
    let mut items: Vec<(u64, Value)> = Vec::new();
    for s in store.list_sessions(Some(cwd), usize::MAX)? {
        let active_task_id = active_by_sid
            .get(s.session_id.as_str())
            .map(|r| r.task_id.clone());
        let preview = sanitize_session_text(&s.preview, 200);
        let updated_at_secs = s.updated_at_secs;
        seen_sids.insert(s.session_id.clone());
        items.push((
            updated_at_secs,
            json!({
                "session_id": s.session_id,
                "backend": s.backend,
                "agent_name": s.agent_name,
                "model": s.model,
                "updated_at_secs": updated_at_secs,
                "turn_count": s.turn_count,
                "preview": preview,
                "active_task_id": active_task_id,
            }),
        ));
    }

    for r in running {
        if seen_sids.contains(&r.session_id) {
            continue;
        }
        let updated_at_secs = r.started_ms / 1000;
        let preview = sanitize_session_text(&r.summary, 200);
        items.push((
            updated_at_secs,
            json!({
                "session_id": r.session_id,
                "backend": r.backend,
                "agent_name": r.backend,
                "model": r.model,
                "updated_at_secs": updated_at_secs,
                "turn_count": 0usize,
                "preview": preview,
                "active_task_id": r.task_id,
            }),
        ));
    }

    items.sort_by(|(a_ts, a_val), (b_ts, b_val)| {
        b_ts.cmp(a_ts).then_with(|| {
            a_val["session_id"]
                .as_str()
                .cmp(&b_val["session_id"].as_str())
        })
    });
    items.truncate(limit);
    let sessions: Vec<Value> = items.into_iter().map(|(_, v)| v).collect();
    Ok(json!({ "sessions": sessions }))
}

#[cfg(feature = "acp")]
pub(super) fn get_worker_session_history(
    store: &HistoryStore,
    cwd: &Path,
    session_id: &str,
    max_bytes: usize,
) -> std::result::Result<Value, (i64, String)> {
    validate_session_id(session_id)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid session_id: {e}")))?;
    let budget = max_bytes.min(SESSION_HISTORY_MAX_BYTES);

    let path = store.session_path(session_id);
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > SESSION_HISTORY_FILE_MAX_BYTES
    {
        if file_meta_matches_cwd(&path, cwd) {
            return Err((ERR_INVALID_PARAMS, "history too large".to_string()));
        }
        return Err((
            ERR_DENIED,
            "session not in this worker's workspace".to_string(),
        ));
    }

    let in_cwd = session_in_worker_cwd(store, cwd, session_id).map_err(|e| {
        (
            ERR_INVALID_PARAMS,
            format!("failed to list sessions: {e:#}"),
        )
    })?;
    if !in_cwd {
        return Err((
            ERR_DENIED,
            "session not in this worker's workspace".to_string(),
        ));
    }

    let entries = store
        .load_entries(session_id)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to load history: {e:#}")))?;

    let sanitized: Vec<Value> = entries
        .into_iter()
        .map(|entry| match entry {
            HistoryEntry::Meta {
                backend,
                agent_name,
                model,
                created_at_secs,
                ..
            } => json!({
                "kind": "meta",
                "backend": sanitize_session_text(&backend, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "agent_name": sanitize_session_text(&agent_name, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "model": model
                    .as_deref()
                    .map(|m| sanitize_session_text(m, SESSION_HISTORY_ENTRY_MAX_CHARS)),
                "created_at_secs": created_at_secs,
            }),
            HistoryEntry::Turn {
                role,
                text,
                ts_secs,
                ..
            } => json!({
                "kind": "turn",
                "role": sanitize_session_text(&role, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "text": sanitize_session_text(&text, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "ts_secs": ts_secs,
            }),
            HistoryEntry::Tool {
                name,
                summary,
                is_error,
                ts_secs,
            } => json!({
                "kind": "tool",
                "name": sanitize_session_text(&name, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "summary": sanitize_session_text(&summary, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "is_error": is_error,
                "ts_secs": ts_secs,
            }),
            HistoryEntry::Subagent {
                session_id,
                backend,
                model,
                task_summary,
                status,
                ts_secs,
                ..
            } => json!({
                "kind": "subagent",
                "session_id": sanitize_session_text(&session_id, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "backend": sanitize_session_text(&backend, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "model": model
                    .as_deref()
                    .map(|m| sanitize_session_text(m, SESSION_HISTORY_ENTRY_MAX_CHARS)),
                "task_summary": sanitize_session_text(&task_summary, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "status": sanitize_session_text(&status, SESSION_HISTORY_ENTRY_MAX_CHARS),
                "ts_secs": ts_secs,
            }),
        })
        .collect();

    let total_entries = sanitized.len();
    let mut kept_rev = Vec::new();
    let mut used_bytes = 2usize; // JSON array `[]`
    for item in sanitized.into_iter().rev() {
        let item_bytes = serde_json::to_vec(&item).map(|b| b.len()).unwrap_or(0);
        let sep = if kept_rev.is_empty() { 0 } else { 1 };
        if used_bytes + sep + item_bytes > budget {
            break;
        }
        used_bytes += sep + item_bytes;
        kept_rev.push(item);
    }
    kept_rev.reverse();
    let truncated = kept_rev.len() < total_entries;

    Ok(json!({
        "session_id": session_id,
        "entries": kept_rev,
        "truncated": truncated,
        "total_entries": total_entries,
    }))
}
