use super::*;

pub(super) struct PromptRenderState {
    pub(super) in_thought: bool,
    pub(super) saw_agent_text: bool,
    pub(super) last_ended_nl: bool,
}

impl Default for PromptRenderState {
    fn default() -> Self {
        Self {
            in_thought: false,
            saw_agent_text: false,
            last_ended_nl: true,
        }
    }
}

impl PromptRenderState {
    pub(super) fn close_thought(&mut self) {
        if self.in_thought {
            eprintln!("\x1b[0m");
            self.in_thought = false;
        }
    }

    pub(super) fn render_event(
        &mut self,
        params: &Value,
        show_thoughts: bool,
        json_out: bool,
        rpc: &RpcClient,
        stdin_lock: &Arc<tokio::sync::Mutex<()>>,
    ) {
        if json_out {
            if let Ok(line) = serde_json::to_string(params) {
                println!("{line}");
                let _ = io::stdout().flush();
            }
            return;
        }

        let worker = params
            .get("worker")
            .and_then(Value::as_str)
            .or_else(|| params.get("worker_id").and_then(Value::as_str))
            .unwrap_or("worker");
        let ev = params
            .get("event")
            .filter(|v| v.is_object())
            .unwrap_or(params);
        let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");

        match ev_type {
            "agent" => {
                self.close_thought();
                if let Some(text) = ev.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.saw_agent_text = true;
                    self.last_ended_nl = text.ends_with('\n');
                    print!("{text}");
                    let _ = io::stdout().flush();
                }
            }
            "thought" => {
                if show_thoughts
                    && let Some(text) = ev.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    if !self.in_thought {
                        eprint!("\x1b[2m[{worker} thought] ");
                        self.in_thought = true;
                    }
                    eprint!("{text}");
                    let _ = io::stderr().flush();
                }
            }
            "tool_call" => {
                self.close_thought();
                let title = ev.get("title").and_then(Value::as_str).unwrap_or("tool");
                let status = ev.get("status").and_then(Value::as_str).unwrap_or("");
                eprintln!("[{worker}] tool {title} ({status})");
            }
            "tool_update" => {
                let status = ev.get("status").and_then(Value::as_str).unwrap_or("");
                if matches!(status, "completed" | "failed" | "error" | "cancelled") {
                    self.close_thought();
                    let title = ev.get("title").and_then(Value::as_str).unwrap_or("tool");
                    eprintln!("[{worker}] tool {title} ({status})");
                }
            }
            "tool" => {
                self.close_thought();
                let name = ev.get("name").and_then(Value::as_str).unwrap_or("tool");
                let summary = ev.get("summary").and_then(Value::as_str).unwrap_or("");
                let is_error = ev.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                if is_error {
                    eprintln!("[{worker}] [err] [harness:{name}] {summary}");
                } else {
                    eprintln!("[{worker}] [harness:{name}] {summary}");
                }
            }
            "blocked" => {
                self.close_thought();
                let title = ev.get("title").and_then(Value::as_str).unwrap_or("tool");
                eprintln!("[{worker}] blocked built-in tool: {title}");
            }
            "status" => {
                self.close_thought();
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                eprintln!("[{worker}] {text}");
            }
            "error" => {
                self.close_thought();
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                eprintln!("[{worker}] error: {text}");
            }
            "permission_request" => {
                self.close_thought();
                let title = ev.get("title").and_then(Value::as_str).unwrap_or("tool");
                let kind = ev.get("tool_kind").and_then(Value::as_str).unwrap_or("-");
                let approval_id = ev.get("approval_id").and_then(Value::as_str).unwrap_or("");
                let timeout_secs = ev
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(120);
                let summary = ev.get("summary").and_then(Value::as_str).unwrap_or("");
                eprintln!(
                    "[approval] {title} ({kind}) id={approval_id} expires in {timeout_secs}s"
                );
                if !summary.is_empty() {
                    let mut lines = summary.lines();
                    for line in lines.by_ref().take(20) {
                        eprintln!("  {line}");
                    }
                    if lines.next().is_some() {
                        eprintln!("  ...");
                    }
                }
                if io::stdin().is_terminal() && !approval_id.is_empty() {
                    let approve_rpc = rpc.clone();
                    let id = approval_id.to_string();
                    let lock = Arc::clone(stdin_lock);
                    tokio::spawn(async move {
                        let _guard = lock.lock().await;
                        eprint!("Allow? [y/N] ");
                        let _ = io::stderr().flush();
                        let line_res = tokio::task::spawn_blocking(|| {
                            let mut line = String::new();
                            io::stdin().read_line(&mut line).map(|_| line)
                        })
                        .await;
                        let allow = matches!(
                            line_res,
                            Ok(Ok(ref s)) if matches!(s.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                        );
                        let _ = approve_rpc
                            .request(
                                "fleet/approve",
                                json!({ "approval_id": id, "allow": allow }),
                            )
                            .await;
                    });
                } else {
                    eprintln!("(no TTY: request will be denied on timeout)");
                }
            }
            "permission_resolved" => {
                self.close_thought();
                let approval_id = ev.get("approval_id").and_then(Value::as_str).unwrap_or("");
                let decision = ev.get("decision").and_then(Value::as_str).unwrap_or("deny");
                eprintln!("[approval] {approval_id} -> {decision}");
            }
            _ => {}
        }
    }

    pub(super) fn finish(&mut self, json_out: bool) {
        if !json_out {
            self.close_thought();
            if self.saw_agent_text && !self.last_ended_nl {
                println!();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_fleet_prompt(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    selector: String,
    prompt: String,
    backend: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
    timeout_secs: u64,
    queue_secs: u64,
    show_thoughts: bool,
    json_out: bool,
    advisor: Option<AdvisorPolicy>,
    resume_session: Option<String>,
) -> i32 {
    if let Err(err) = Selector::parse(&selector) {
        eprintln!("invalid selector `{selector}`: {err}");
        return EXIT_CTL_ERR;
    }

    let (rpc, mut notif_rx, _server_info) = match connect_ctl(server, token, tls.as_ref()).await {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("error: {err:#}");
            return EXIT_CTL_ERR;
        }
    };

    let mut params = json!({
        "selector": selector,
        "prompt": prompt,
        "timeout_secs": timeout_secs,
        "queue_secs": queue_secs,
        "show_thoughts": show_thoughts,
    });
    if let Some(b) = backend {
        params["backend"] = Value::String(b);
    }
    if let Some(m) = model {
        params["model"] = Value::String(m);
    }
    if let Some(r) = reasoning {
        params["reasoning"] = Value::String(r);
    }
    if let Some(adv) = advisor {
        params["advisor"] = json!(adv);
    }
    if let Some(sid) = resume_session
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        params["resume_session"] = Value::String(sid);
    }

    let active_task_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let active_task_clone = Arc::clone(&active_task_id);
    let (done_tx, mut done_rx) = oneshot::channel::<()>();
    let printer_rpc = rpc.clone();
    let stdin_lock = Arc::new(tokio::sync::Mutex::new(()));

    let printer_handle = tokio::spawn(async move {
        let mut state = PromptRenderState::default();
        let mut record_and_render = |notif: IncomingNotification| {
            if notif.method != "fleet/event" {
                return;
            }
            if let Some(tid) = notif.params.get("task_id").and_then(Value::as_str)
                && let Ok(mut guard) = active_task_clone.lock()
                && guard.is_none()
            {
                *guard = Some(tid.to_string());
            }
            state.render_event(
                &notif.params,
                show_thoughts,
                json_out,
                &printer_rpc,
                &stdin_lock,
            );
        };

        loop {
            tokio::select! {
                biased;
                maybe_notif = notif_rx.recv() => {
                    match maybe_notif {
                        Some(notif) => record_and_render(notif),
                        None => break,
                    }
                }
                _ = &mut done_rx => {
                    while let Ok(notif) = notif_rx.try_recv() {
                        record_and_render(notif);
                    }
                    break;
                }
            }
        }
        state.finish(json_out);
    });

    let mut req_fut = Box::pin(rpc.request("fleet/prompt", params));
    let mut interrupted = false;
    let mut rpc_res: Option<Result<Value>> = None;

    tokio::select! {
        res = &mut req_fut => {
            rpc_res = Some(res);
        }
        sig = tokio::signal::ctrl_c() => {
            if sig.is_ok() {
                interrupted = true;
                let tid = active_task_id.lock().ok().and_then(|g| g.clone());
                let tid_note = tid
                    .as_deref()
                    .map(|t| format!(" task {t}"))
                    .unwrap_or_default();
                eprintln!(
                    "\n[fleet] cancelling{tid_note} (press Ctrl+C again to exit immediately)..."
                );
                if let Some(task_id) = tid {
                    let cancel_rpc = rpc.clone();
                    tokio::spawn(async move {
                        let _ = cancel_rpc
                            .request("fleet/cancel", json!({ "task_id": task_id }))
                            .await;
                    });
                }
                let deadline = tokio::time::sleep(Duration::from_secs(5));
                tokio::pin!(deadline);
                tokio::select! {
                    _ = &mut req_fut => {}
                    _ = &mut deadline => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
        }
    }

    let _ = done_tx.send(());
    let _ = printer_handle.await;

    if interrupted {
        return EXIT_INTERRUPTED;
    }

    let res = match rpc_res.expect("rpc_res set when not interrupted") {
        Ok(v) => v,
        Err(err) => {
            eprintln!("fleet/prompt failed: {err:#}");
            return map_rpc_error_to_exit(&err);
        }
    };

    if let Some(err_val) = res.get("error").filter(|v| !v.is_null()) {
        if let Some(msg) = err_val.as_str() {
            eprintln!("fleet/prompt error: {msg}");
        } else {
            eprintln!("fleet/prompt error: {err_val}");
        }
        return EXIT_FAILED;
    }

    EXIT_OK
}

#[derive(Default)]
pub(super) struct CollectedFleetPromptEvents {
    pub(super) worker: Option<String>,
    pub(super) agent_output: String,
    pub(super) tools: Vec<String>,
    pub(super) blocked: Vec<String>,
    pub(super) errors: Vec<String>,
}

impl CollectedFleetPromptEvents {
    pub(super) fn record_notif(&mut self, notif: IncomingNotification) {
        if notif.method != "fleet/event" {
            return;
        }
        if self.worker.is_none()
            && let Some(w) = notif
                .params
                .get("worker")
                .and_then(Value::as_str)
                .or_else(|| notif.params.get("worker_id").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
        {
            self.worker = Some(w.to_string());
        }
        let ev = notif
            .params
            .get("event")
            .filter(|v| v.is_object())
            .unwrap_or(&notif.params);
        let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
        match ev_type {
            "agent" => {
                if let Some(text) = ev.get("text").and_then(Value::as_str) {
                    self.agent_output.push_str(text);
                }
            }
            "tool" => {
                let name = ev.get("name").and_then(Value::as_str).unwrap_or("tool");
                let summary = ev.get("summary").and_then(Value::as_str).unwrap_or("");
                let is_error = ev.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let tag = if is_error { "err" } else { "ok" };
                let entry = if summary.is_empty() {
                    format!("{name}[{tag}]")
                } else {
                    format!("{name}[{tag}]: {summary}")
                };
                self.tools.push(entry);
            }
            "blocked" => {
                let title = ev.get("title").and_then(Value::as_str).unwrap_or("tool");
                self.blocked.push(title.to_string());
            }
            "error" => {
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    self.errors.push(text.to_string());
                }
            }
            _ => {}
        }
    }
}

/// Runs an agent prompt on a single matched fleet worker and returns the formatted output.
#[allow(clippy::too_many_arguments)]
pub async fn call_fleet_prompt(
    target: &FleetClientTarget,
    selector: &str,
    prompt: &str,
    backend: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    timeout_secs: u64,
    queue_secs: u64,
    advisor: Option<AdvisorPolicy>,
) -> Result<String> {
    Selector::parse(selector)?;

    let (rpc, mut notif_rx, _server_info) =
        connect_ctl(&target.server, target.token.clone(), target.tls.as_ref()).await?;

    let mut params = json!({
        "selector": selector,
        "prompt": prompt,
        "timeout_secs": timeout_secs,
        "queue_secs": queue_secs,
        "show_thoughts": false,
    });
    if let Some(b) = backend.map(str::trim).filter(|s| !s.is_empty()) {
        params["backend"] = Value::String(b.to_string());
    }
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        params["model"] = Value::String(m.to_string());
    }
    if let Some(r) = reasoning.map(str::trim).filter(|s| !s.is_empty()) {
        params["reasoning"] = Value::String(r.to_string());
    }
    if let Some(adv) = advisor {
        params["advisor"] = json!(adv);
    }

    let (done_tx, mut done_rx) = oneshot::channel::<()>();
    let collector = tokio::spawn(async move {
        let mut collected = CollectedFleetPromptEvents::default();
        loop {
            tokio::select! {
                biased;
                maybe_notif = notif_rx.recv() => {
                    match maybe_notif {
                        Some(notif) => collected.record_notif(notif),
                        None => break,
                    }
                }
                _ = &mut done_rx => {
                    while let Ok(notif) = notif_rx.try_recv() {
                        collected.record_notif(notif);
                    }
                    break;
                }
            }
        }
        collected
    });

    let rpc_res = rpc.request("fleet/prompt", params).await;
    let _ = done_tx.send(());
    let collected = collector.await.unwrap_or_default();

    let res = rpc_res.context("fleet/prompt failed")?;
    if let Some(err_val) = res.get("error").filter(|v| !v.is_null()) {
        let msg = err_val
            .as_str()
            .map(ToString::to_string)
            .unwrap_or_else(|| err_val.to_string());
        let mut extra = String::new();
        if !collected.errors.is_empty() {
            extra.push_str(&format!("\n[errors: {}]", collected.errors.join("; ")));
        }
        let body = collected.agent_output.trim();
        if !body.is_empty() {
            extra.push_str(&format!("\n\n{body}"));
        }
        bail!("fleet/prompt error: {msg}{extra}");
    }

    let worker = res
        .get("worker")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(collected.worker.as_deref())
        .unwrap_or(selector);
    let backend_label = backend
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let stop_reason = res
        .get("stop_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("end_turn");

    let mut out = format!("[fleet worker={worker} backend={backend_label} stop={stop_reason}]");
    if !collected.tools.is_empty() {
        out.push_str("\n[tools: ");
        out.push_str(&collected.tools.join("; "));
        out.push(']');
    }
    if !collected.blocked.is_empty() {
        out.push_str("\n[blocked_builtins: ");
        out.push_str(&collected.blocked.join(", "));
        out.push(']');
    }
    if !collected.errors.is_empty() {
        out.push_str("\n[errors: ");
        out.push_str(&collected.errors.join("; "));
        out.push(']');
    }

    let body = collected.agent_output.trim();
    if !body.is_empty() {
        out.push_str("\n\n");
        out.push_str(body);
    } else {
        out.push_str("\n\n(no output)");
    }

    Ok(out)
}

pub async fn run_fleet_cancel(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    task_id: String,
) -> i32 {
    let (rpc, _notif_rx, _server_info) = match connect_ctl(server, token, tls.as_ref()).await {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("error: {err:#}");
            return EXIT_CTL_ERR;
        }
    };

    match rpc
        .request("fleet/cancel", json!({ "task_id": task_id }))
        .await
    {
        Ok(res) => {
            let cancelled = res
                .get("cancelled")
                .and_then(Value::as_bool)
                .or_else(|| res.get("ok").and_then(Value::as_bool))
                .unwrap_or(false);
            if cancelled {
                println!("Cancelled task {task_id}.");
                EXIT_OK
            } else {
                eprintln!("Task {task_id} was not cancelled (not found or already finished).");
                EXIT_FAILED
            }
        }
        Err(err) => {
            eprintln!("fleet/cancel failed: {err:#}");
            map_rpc_error_to_exit(&err)
        }
    }
}
