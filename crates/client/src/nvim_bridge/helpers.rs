use super::*;

// ---------------------------------------------------------------------------
// Multi-tab protocol
// ---------------------------------------------------------------------------

pub(super) async fn next_log(logs: &mut Option<LogForwarder>) {
    match logs {
        Some(logs) => logs.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(invalid_params(format!("`{key}` must be a string"))),
    }
}

pub(super) fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    opt_str(params, key)?.ok_or_else(|| invalid_params(format!("missing `{key}`")))
}

pub(super) fn u64_param(params: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| {
        let v = params.get(*k)?;
        v.as_u64().or_else(|| v.as_str()?.parse().ok())
    })
}

pub(super) fn fresh_tab_guard(
    root: &Path,
    allow_outside: bool,
    template: Option<&SessionSpec>,
    is_remote: bool,
) -> anyhow::Result<WorkspaceGuard> {
    let guard = WorkspaceGuard::new(root.to_path_buf(), allow_outside)?;
    if !is_remote {
        let net = template
            .filter(|s| s.remote_addr.is_none())
            .map_or(NetPolicy::Ask, |s| s.guard.scope().net_policy());
        guard.scope().set_net_policy(net);
    }
    Ok(guard)
}

pub(super) fn catalog_json(tab: &str, catalog: &Catalog) -> Value {
    // The Lua completer reads `value`/`name`, not `id`.
    let items = |values: &[CatalogItem]| -> Vec<Value> {
        values
            .iter()
            .map(|v| json!({"id": v.id, "value": v.id, "description": v.description}))
            .collect()
    };
    json!({
        "tab": tab,
        "commands": catalog.commands,
        "backends": items(&catalog.backends),
        "models": items(&catalog.models),
        "reasoning": items(&catalog.reasoning),
        "modes": items(&catalog.modes),
        "sessions": items(&catalog.sessions),
        "roles": items(&catalog.roles),
    })
}

pub(super) fn wire_op(op: TranscriptOp, active_model: Option<&str>) -> Value {
    match op {
        TranscriptOp::Append { block } => {
            let mut text = block.text;
            if text.is_empty()
                && let Some(title) = &block.title
            {
                text = format!("{title}\n");
            }
            let mut obj = json!({
                "op": "begin",
                "id": block.id,
                "block_kind": block.kind,
                "title": block.title,
                "text": text,
            });
            if block.kind == BlockKind::Tool
                && let Some(map) = obj.as_object_mut()
            {
                map.insert("prefenced".into(), json!(true));
            }
            if block.kind == BlockKind::Assistant
                && let Some(model) = active_model.map(str::trim).filter(|m| !m.is_empty())
                && let Some(map) = obj.as_object_mut()
            {
                map.insert("model".into(), json!(model));
            }
            obj
        }
        TranscriptOp::Delta { id, text } => json!({"op": "delta", "id": id, "text": text}),
        TranscriptOp::UpdateTitle { id, title } => json!({"op": "title", "id": id, "title": title}),
        TranscriptOp::Finish { id, status } => {
            json!({"op": "finish", "id": id, "status": status})
        }
        TranscriptOp::Clear => json!({"op": "clear"}),
    }
}

pub(super) fn approval_wire_id(tab: &str, id: u64) -> String {
    format!("ap_{tab}_{id}")
}

pub(super) fn approval_json(tab: &str, a: &TabApproval) -> Value {
    let wire = approval_wire_id(tab, a.view.id);
    json!({
        "tab": tab,
        "approval_id": wire,
        "id": wire,
        "tool": a.view.tool,
        "summary": a.view.summary,
        "path": a.diff.path,
        "filetype": a.diff.filetype,
        "old": a.diff.old,
        "new": a.diff.new,
        "hash": a.view.diff_hash,
    })
}

pub(super) fn diff_hash(diff: &DiffData) -> String {
    sha256_hex(format!("{}\0{}\0{}", diff.path, diff.old, diff.new).as_bytes())
}

pub(super) fn parse_model_slash_args(args: &str) -> Result<(String, Option<String>), &'static str> {
    let mut parts = args.split_whitespace();
    let model = parts.next().unwrap_or_default().to_string();
    let reasoning = parts.next().map(str::to_string);
    if parts.next().is_some() {
        return Err("usage: /model <model_id> [reasoning]");
    }
    Ok((model, reasoning))
}

pub(super) fn parse_model_slash_args_with_backend(
    args: &str,
) -> Result<(Option<String>, String, Option<String>), &'static str> {
    let trimmed = args.trim();
    if let Some(rest) = trimmed.strip_prefix("backend:") {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let backend = parts.next().unwrap_or_default().trim();
        let tail = parts.next().unwrap_or_default().trim();
        if backend.is_empty() || tail.is_empty() {
            return Err("usage: /model [backend:<id>] <model_id> [reasoning]");
        }
        let (model, reasoning) = parse_model_slash_args(tail)?;
        if model.is_empty() {
            return Err("usage: /model [backend:<id>] <model_id> [reasoning]");
        }
        Ok((Some(backend.to_string()), model, reasoning))
    } else {
        let (model, reasoning) = parse_model_slash_args(trimmed)?;
        if model.is_empty() {
            return Err("usage: /model <model_id> [reasoning]");
        }
        Ok((None, model, reasoning))
    }
}

pub(super) async fn session_info(session: &AcpSession) -> SessionInfo {
    let models = session.models();
    let models = models.read().await;
    SessionInfo {
        backend: session.backend().to_string(),
        session_id: session.session_id().to_string(),
        model: models.current_model.clone(),
        reasoning: models.current_reasoning.clone(),
        models: models.available.iter().map(|m| m.id.clone()).collect(),
        reasoning_levels: models
            .available_reasoning
            .iter()
            .map(|m| m.id.clone())
            .collect(),
        usage: session.usage_stats().report_lines(),
    }
}

/// Forwards one tab's session events. Completion of a prompt is delivered only after every
/// event queued before it, so the tail of an answer is never dropped as stale.
pub(super) async fn pump_tab_events(
    tab: String,
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    mut done: mpsc::UnboundedReceiver<(u64, Result<String, String>)>,
    guard: WorkspaceGuard,
    inbound: mpsc::Sender<Inbound>,
) {
    let convert = async |ev: HarnessEvent| match ev {
        HarnessEvent::PermissionPrompt(pending) => {
            let guard = guard.clone();
            let (title, summary, input) = (
                pending.title.clone(),
                pending.summary.clone(),
                pending.input.clone(),
            );
            let diff =
                tokio::task::spawn_blocking(move || build_diff(&guard, &title, &summary, &input))
                    .await
                    .unwrap_or_default();
            TabEvent::Permission { pending, diff }
        }
        other => TabEvent::Harness(other),
    };
    let send = async |event: TabEvent| {
        let event = Event::Tab {
            tab: tab.clone(),
            event,
        };
        inbound.send(Inbound::event(event)).await.is_ok()
    };
    loop {
        tokio::select! {
            biased;
            ev = events.recv() => {
                let Some(ev) = ev else { break };
                if !send(convert(ev).await).await {
                    break;
                }
            }
            finished = done.recv() => {
                let Some((turn, result)) = finished else { break };
                while let Ok(ev) = events.try_recv() {
                    send(convert(ev).await).await;
                }
                if !send(TabEvent::PromptDone { turn, result }).await {
                    break;
                }
            }
        }
    }
}

/// Cancels, then closes, a session that no tab refers to any more.
pub(super) async fn close_session(
    session: Arc<AcpSession>,
    tasks: Vec<JoinHandle<()>>,
    busy: bool,
) {
    if busy {
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, session.cancel()).await;
    }
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
    if let Some(mut session) = Arc::into_inner(session) {
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, session.shutdown()).await;
    }
}

pub(super) fn format_settings_lines(
    settings: &HarnessSettings,
    show_thoughts: Option<bool>,
) -> Vec<String> {
    let mut val = serde_json::to_value(settings).unwrap_or_else(|_| json!({}));
    if let Some(thoughts) = show_thoughts
        && let Some(obj) = val.as_object_mut()
    {
        obj.insert("show_thoughts".into(), json!(thoughts));
    }
    if let Some(obj) = val.as_object_mut() {
        let ttl = settings.compact_stale_ttl_secs();
        let shown = if ttl == 0 {
            json!("0 (disabled)")
        } else if settings.compact_stale_ttl_secs.is_none() {
            json!(format!("{ttl} (default 48h)"))
        } else {
            json!(ttl)
        };
        obj.insert("compact_stale_ttl_secs".into(), shown);
    }
    serde_json::to_string_pretty(&val)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

pub(super) fn load_settings_with_ui(path: &Path) -> (HarnessSettings, Option<bool>, Vec<String>) {
    let settings = load_settings_from(path);
    let show_thoughts = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("show_thoughts").and_then(Value::as_bool));
    let lines = format_settings_lines(&settings, show_thoughts);
    (settings, show_thoughts, lines)
}

pub(super) fn save_settings_with_ui(
    path: &Path,
    settings: &HarnessSettings,
    show_thoughts: Option<bool>,
) -> anyhow::Result<()> {
    crate::design::preserving_design(path, || {
        write_settings_with_ui(path, settings, show_thoughts)
    })
}

pub(super) fn write_settings_with_ui(
    path: &Path,
    settings: &HarnessSettings,
    show_thoughts: Option<bool>,
) -> anyhow::Result<()> {
    use std::io::Write as _;
    let Some(thoughts) = show_thoughts else {
        return save_settings_to(path, settings);
    };
    let mut val = serde_json::to_value(settings).context("failed to serialize harness settings")?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("show_thoughts".into(), json!(thoughts));
    }
    let mut json =
        serde_json::to_string_pretty(&val).context("failed to serialize harness settings")?;
    json.push('\n');
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let tmp = parent.join(format!(".settings-tmp-{}", random_hex_secure(8)?));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.with_context(|| format!("failed to save settings to {}", path.display()))
}

pub(super) fn recording_lines() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME") else {
        return vec!["# HOME is not set".into()];
    };
    let dir = PathBuf::from(home).join(".mini_harness/recordings");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".cast"))
        .collect();
    names.sort();
    names.truncate(200);
    if names.is_empty() {
        names.push(format!("# no recordings in {}", dir.display()));
    }
    names
}

/// Saved fleet profiles. Tokens are never rendered.
pub(super) fn server_lines() -> Vec<String> {
    match load_profiles(&default_profiles_path()) {
        Ok(store) if store.profiles.is_empty() => {
            vec!["# no saved servers; add one with `fleet login`".into()]
        }
        Ok(store) => store
            .profiles
            .iter()
            .map(|(name, p)| {
                let mark = if store.default.as_ref() == Some(name) {
                    "*"
                } else {
                    " "
                };
                let tls = if p.tls || p.ca_cert.is_some() {
                    "  tls"
                } else {
                    ""
                };
                format!("{mark} {name}  {}{tls}", p.server)
            })
            .collect(),
        Err(err) => vec![format!("# {err:#}")],
    }
}

// ---------------------------------------------------------------------------
// Diff construction (runs off the actor)
// ---------------------------------------------------------------------------

pub(super) async fn pump_events(
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    guard: WorkspaceGuard,
    inbound: mpsc::Sender<Inbound>,
) {
    while let Some(ev) = events.recv().await {
        let event = match ev {
            HarnessEvent::PermissionPrompt(pending) => {
                let guard = guard.clone();
                let (title, summary, input) = (
                    pending.title.clone(),
                    pending.summary.clone(),
                    pending.input.clone(),
                );
                let diff = tokio::task::spawn_blocking(move || {
                    build_diff(&guard, &title, &summary, &input)
                })
                .await
                .unwrap_or_default();
                Event::Permission { pending, diff }
            }
            other => Event::Harness(other),
        };
        if inbound.send(Inbound::event(event)).await.is_err() {
            break;
        }
    }
}

pub(super) fn truncate_diff(mut text: String) -> String {
    if text.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[truncated by mini-harness: content continues]\n");
    }
    text
}

pub(super) fn read_current(guard: &WorkspaceGuard, path: &str) -> Option<String> {
    let resolved = guard.resolve_existing(path).ok()?;
    if !std::fs::metadata(&resolved).ok()?.is_file() {
        return None;
    }
    let mut buf = String::new();
    std::fs::File::open(resolved)
        .ok()?
        .take(4 * 1024 * 1024)
        .read_to_string(&mut buf)
        .ok()?;
    Some(buf)
}

pub(super) fn filetype_for(path: &str) -> &'static str {
    match Path::new(path).extension().and_then(|e| e.to_str()) {
        Some("rs") => "rust",
        Some("lua") => "lua",
        Some("py") => "python",
        Some("js") => "javascript",
        Some("ts") => "typescript",
        Some("json") => "json",
        Some("toml") => "toml",
        Some("md") => "markdown",
        Some("sh") => "sh",
        Some("c" | "h") => "c",
        Some("html") => "html",
        Some("css") => "css",
        Some("yml" | "yaml") => "yaml",
        _ => "",
    }
}

pub(super) fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

pub(super) fn apply_edit(text: &str, edit: &Value) -> Option<String> {
    let old = str_field(edit, &["old_text", "old_string", "oldText"])?;
    let new = str_field(edit, &["new_text", "new_string", "newText"])?;
    if old.is_empty() || !text.contains(old) {
        return None;
    }
    let all = edit.get("replace_all").and_then(Value::as_bool) == Some(true);
    Some(if all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    })
}

/// Derives old/new text from an ACP tool call or from harness tool arguments. Falls back to
/// showing the raw request so the user never approves something unseen.
pub fn build_diff(guard: &WorkspaceGuard, title: &str, summary: &str, input: &Value) -> DiffData {
    let make = |path: &str, old: String, new: String| DiffData {
        path: path.to_string(),
        filetype: filetype_for(path).to_string(),
        old: truncate_diff(old),
        new: truncate_diff(new),
    };
    if let Some(block) = input
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| {
            c.iter()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("diff"))
        })
        && let Some(new) = str_field(block, &["newText"])
    {
        return make(
            str_field(block, &["path"]).unwrap_or(title),
            str_field(block, &["oldText"])
                .unwrap_or_default()
                .to_string(),
            new.to_string(),
        );
    }
    let args = input.get("rawInput").unwrap_or(input);
    if let Some(path) = str_field(args, &["path", "file_path"]) {
        let current = read_current(guard, path);
        let base = current.clone().unwrap_or_default();
        let edited = if let Some(edits) = args.get("edits").and_then(Value::as_array)
            && !edits.is_empty()
        {
            edits
                .iter()
                .try_fold(base.clone(), |text, e| apply_edit(&text, e))
        } else if let Some(applied) = apply_edit(&base, args) {
            Some(applied)
        } else if args.get("overwrite").and_then(Value::as_bool) == Some(true)
            || args.get("content").is_some()
        {
            str_field(args, &["content", "new_text"]).map(str::to_string)
        } else {
            None
        };
        if let Some(new) = edited {
            return make(path, base, new);
        }
    }
    // Not a recognisable file edit: show the full request.
    let full = if args.is_null() {
        summary.to_string()
    } else {
        serde_json::to_string_pretty(args).unwrap_or_else(|_| summary.to_string())
    };
    DiffData {
        path: title.to_string(),
        filetype: "json".to_string(),
        old: String::new(),
        new: truncate_diff(format!("{title}\n{full}")),
    }
}

// ---------------------------------------------------------------------------
// Slash commands and saved sessions
// ---------------------------------------------------------------------------

pub(super) fn record_event(tab: &mut TabState, event: &ReplEvent) {
    if let Some(rec) = tab.recorder.as_mut()
        && let Err(err) = rec.recorder.record(event)
    {
        tracing::warn!(target: "mh::bridge", "recording stopped: {err:#}");
        tab.recorder = None;
    }
}

/// Closes a recording and renders it as an asciicast next to it.
pub(super) fn finish_recording(rec: TabRecorder) -> anyhow::Result<(PathBuf, PathBuf)> {
    use std::io::Write as _;
    let TabRecorder { recorder, path } = rec;
    recorder.finish()?;
    let events = read_recording(std::io::BufReader::new(std::fs::File::open(&path)?))?;
    let name = path.to_string_lossy();
    let cast = PathBuf::from(format!(
        "{}.cast",
        name.strip_suffix(".mhrec.jsonl").unwrap_or(&name)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = std::io::BufWriter::new(options.open(&cast)?);
    export_cast(&events, 100, 30, &mut out)?;
    out.flush()?;
    Ok((path, cast))
}

/// Core blocks with the bridge's own blocks placed where they were added.
pub(super) fn merged_blocks<'a>(
    core: &'a [TranscriptBlock],
    local: &'a [(Option<u64>, TranscriptBlock)],
) -> Vec<&'a TranscriptBlock> {
    let known = |anchor: u64| core.iter().any(|b| b.id.0 == anchor);
    let mut out: Vec<&TranscriptBlock> = local
        .iter()
        .filter(|(anchor, _)| !anchor.is_some_and(known))
        .map(|(_, b)| b)
        .collect();
    for block in core {
        out.push(block);
        out.extend(
            local
                .iter()
                .filter(|(anchor, _)| *anchor == Some(block.id.0))
                .map(|(_, b)| b),
        );
    }
    out
}

/// A Markdown fence longer than any backtick run in `text`, with oversized output cut.
pub(super) fn fenced(lang: &str, text: &str) -> String {
    let mut end = text.len().min(MAX_OUTPUT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let clean = repl_core::reducer::strip_controls(&text[..end]);
    let longest = clean.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    let cut = if end < text.len() {
        "\n… [output truncated]"
    } else {
        ""
    };
    format!(
        "{fence}{lang}\n{}{cut}\n{fence}\n",
        clean.trim_end_matches('\n')
    )
}

pub(super) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(super) fn relative_time(then: u64, now: u64) -> String {
    match now.saturating_sub(then) {
        0..60 => "just now".into(),
        s @ 60..3600 => format!("{}m ago", s / 60),
        s @ 3600..86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

/// `YYYY-MM-DD HH:MM UTC` (Howard Hinnant's civil-from-days).
pub(super) fn utc_time(secs: u64) -> String {
    let z = secs / 86400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let rem = secs % 86400;
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// Whether any frontend, this one included, holds the session.
pub(super) fn session_locked(url: &str, session_id: &str) -> bool {
    matches!(
        SessionLock::try_acquire_as(url, session_id, "nvim"),
        Err(LockError::AlreadyLocked { .. })
    )
}

pub(super) fn session_json(s: &SessionSummary, url: &str, now: u64) -> Value {
    let locked = session_locked(url, &s.session_id);
    let model = s.model.as_deref().filter(|m| !m.is_empty());
    let first_prompt = compact_preview(&s.preview, 80);
    let marker = if locked { "🔒 " } else { "" };
    json!({
        "id": s.session_id,
        "label": format!(
            "{marker}{}  {}",
            relative_time(s.updated_at_secs, now),
            if first_prompt.is_empty() { s.session_id.as_str() } else { first_prompt.as_str() }
        ),
        "detail": format!(
            "{}/{} · {} messages · {}",
            s.backend,
            model.unwrap_or("default"),
            s.turn_count,
            s.session_id
        ),
        "backend": s.backend,
        "model": model,
        "message_count": s.turn_count,
        "updated_at": s.updated_at_secs,
        "locked": locked,
        "first_prompt": first_prompt,
    })
}

/// Splits `/subagent` arguments; without a leading backend or role the whole text is the task.
pub(super) fn parse_subagent_slash(args: &str) -> Result<SubagentArgs, &'static str> {
    let first = args.split_whitespace().next().unwrap_or("");
    let head = first.split('/').next().unwrap_or("");
    let names_target = parse_backend_name(head).is_ok()
        || matches!(head, "coder" | "designer" | "fast" | "research" | "custom");
    if names_target || first.is_empty() {
        return crate::repl::parse_subagent_args(args);
    }
    Ok(SubagentArgs {
        prompt: args.trim().to_string(),
        ..Default::default()
    })
}
