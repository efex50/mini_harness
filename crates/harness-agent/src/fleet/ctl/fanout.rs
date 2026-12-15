use super::*;

#[derive(Default)]
pub(super) struct FanoutStats {
    pub(super) total: u64,
    pub(super) ok: u64,
    pub(super) failed: u64,
    pub(super) timeout: u64,
    pub(super) offline: u64,
    pub(super) denied: u64,
    pub(super) busy: u64,
}

impl FanoutStats {
    pub(super) fn record_result(&mut self, params: &Value) {
        self.total += 1;
        let status = params.get("status").and_then(Value::as_str);
        let exit_code = params
            .get("exitCode")
            .and_then(Value::as_i64)
            .or_else(|| params.get("exit_code").and_then(Value::as_i64));
        let is_error = params.get("isError").and_then(Value::as_bool);
        let ok = params
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                is_error != Some(true)
                    && params.get("error").is_none_or(Value::is_null)
                    && exit_code.unwrap_or(0) == 0
                    && status.is_none_or(|s| s == "ok")
            });
        if ok {
            self.ok += 1;
            return;
        }
        match status {
            Some("timeout") => self.timeout += 1,
            Some("offline") | Some("disconnected") => self.offline += 1,
            Some("denied") => self.denied += 1,
            Some("busy") => self.busy += 1,
            _ => self.failed += 1,
        }
    }

    pub(super) fn resolve_counts(&self, res: &Value) -> FanoutCounts {
        let summary_obj = res.get("summary").unwrap_or(res);
        FanoutCounts {
            total: summary_obj
                .get("total")
                .and_then(Value::as_u64)
                .unwrap_or(self.total),
            ok: summary_obj
                .get("ok")
                .and_then(Value::as_u64)
                .unwrap_or(self.ok),
            failed: summary_obj
                .get("failed")
                .and_then(Value::as_u64)
                .unwrap_or(self.failed),
            timeout: summary_obj
                .get("timeout")
                .and_then(Value::as_u64)
                .unwrap_or(self.timeout),
            offline: summary_obj
                .get("offline")
                .and_then(Value::as_u64)
                .unwrap_or(self.offline),
            denied: summary_obj
                .get("denied")
                .and_then(Value::as_u64)
                .unwrap_or(self.denied),
            busy: summary_obj
                .get("busy")
                .and_then(Value::as_u64)
                .unwrap_or(self.busy),
        }
    }
}

pub(super) struct FanoutCounts {
    pub(super) total: u64,
    pub(super) ok: u64,
    pub(super) failed: u64,
    pub(super) timeout: u64,
    pub(super) offline: u64,
    pub(super) denied: u64,
    pub(super) busy: u64,
}

impl FanoutCounts {
    pub(super) fn any_failed(&self) -> bool {
        self.total == 0
            || self.timeout > 0
            || self.failed > 0
            || self.denied > 0
            || self.busy > 0
            || self.offline > 0
            || self.ok < self.total
    }

    pub(super) fn summary_line(&self) -> String {
        let mut extra = String::new();
        if self.denied > 0 {
            extra.push_str(&format!(" · {} denied", self.denied));
        }
        if self.busy > 0 {
            extra.push_str(&format!(" · {} busy", self.busy));
        }
        format!(
            "{}/{} ok · {} failed · {} timeout · {} offline{extra}",
            self.ok, self.total, self.failed, self.timeout, self.offline
        )
    }
}

pub(super) fn format_fanout_block(params: &Value) -> String {
    let worker_id = params
        .get("worker")
        .and_then(Value::as_str)
        .or_else(|| params.get("worker_id").and_then(Value::as_str))
        .or_else(|| params.get("id").and_then(Value::as_str))
        .unwrap_or("unknown");
    let status = params.get("status").and_then(Value::as_str);
    let exit_code = params
        .get("exitCode")
        .and_then(Value::as_i64)
        .or_else(|| params.get("exit_code").and_then(Value::as_i64));
    let duration_ms = params.get("duration_ms").and_then(Value::as_u64);
    let error = params.get("error").and_then(Value::as_str);
    let output = params.get("output").and_then(Value::as_str);
    let is_error = params.get("isError").and_then(Value::as_bool);

    let ok = params
        .get("ok")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            is_error != Some(true)
                && status == Some("ok")
                && exit_code.unwrap_or(0) == 0
                && error.is_none()
        });

    let status_label = if let Some(code) = exit_code {
        format!("exit {code}")
    } else if let Some(s) = status {
        s.to_string()
    } else if ok {
        "ok".to_string()
    } else {
        "failed".to_string()
    };

    let icon = if ok { "✓" } else { "✗" };
    let dur = duration_ms
        .map(|ms| format!(" · {ms}ms"))
        .unwrap_or_default();
    let mut block = format!("── {worker_id} {icon} {status_label}{dur} ──\n");
    if let Some(out) = output.filter(|s| !s.is_empty()) {
        block.push_str(out);
        if !out.ends_with('\n') {
            block.push('\n');
        }
    } else if let Some(err) = error.filter(|s| !s.is_empty()) {
        block.push_str(err);
        if !err.ends_with('\n') {
            block.push('\n');
        }
    }
    block
}

pub(super) fn render_fanout_result(params: &Value, format: OutputFormat) {
    if format == OutputFormat::Json {
        if let Ok(line) = serde_json::to_string(params) {
            println!("{line}");
            let _ = io::stdout().flush();
        }
        return;
    }

    let worker_id = params
        .get("worker")
        .and_then(Value::as_str)
        .or_else(|| params.get("worker_id").and_then(Value::as_str))
        .or_else(|| params.get("id").and_then(Value::as_str))
        .unwrap_or("unknown");
    let status = params.get("status").and_then(Value::as_str);
    let exit_code = params
        .get("exitCode")
        .and_then(Value::as_i64)
        .or_else(|| params.get("exit_code").and_then(Value::as_i64));
    let duration_ms = params.get("duration_ms").and_then(Value::as_u64);
    let error = params.get("error").and_then(Value::as_str);
    let output = params.get("output").and_then(Value::as_str);

    let ok = params
        .get("ok")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| status == Some("ok") && exit_code.unwrap_or(0) == 0 && error.is_none());

    let status_label = if let Some(code) = exit_code {
        format!("exit {code}")
    } else if let Some(s) = status {
        s.to_string()
    } else if ok {
        "ok".to_string()
    } else {
        "failed".to_string()
    };

    match format {
        OutputFormat::Block => {
            let _ = duration_ms;
            print!("{}", format_fanout_block(params));
            let _ = io::stdout().flush();
        }
        OutputFormat::Prefix => {
            if let Some(out) = output.filter(|s| !s.is_empty()) {
                for line in out.lines() {
                    println!("{worker_id} | {line}");
                }
            } else if let Some(err) = error.filter(|s| !s.is_empty()) {
                for line in err.lines() {
                    println!("{worker_id} | {line}");
                }
            } else if !ok {
                println!("{worker_id} | {status_label}");
            }
            let _ = io::stdout().flush();
        }
        OutputFormat::Json => unreachable!(),
    }
}

pub(super) async fn run_fleet_fanout(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    selector: String,
    method: &str,
    params: Value,
    format: OutputFormat,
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

    let (done_tx, mut done_rx) = oneshot::channel::<()>();
    let printer_handle = tokio::spawn(async move {
        let mut stats = FanoutStats::default();
        loop {
            tokio::select! {
                biased;
                maybe_notif = notif_rx.recv() => {
                    match maybe_notif {
                        Some(notif) => {
                            if notif.method == "fleet/result" {
                                stats.record_result(&notif.params);
                                render_fanout_result(&notif.params, format);
                            }
                        }
                        None => break,
                    }
                }
                _ = &mut done_rx => {
                    while let Ok(notif) = notif_rx.try_recv() {
                        if notif.method == "fleet/result" {
                            stats.record_result(&notif.params);
                            render_fanout_result(&notif.params, format);
                        }
                    }
                    break;
                }
            }
        }
        stats
    });

    let rpc_res = rpc.request(method, params).await;
    let _ = done_tx.send(());
    let stats = printer_handle.await.unwrap_or_default();

    let res = match rpc_res {
        Ok(v) => v,
        Err(err) => {
            eprintln!("{method} failed: {err:#}");
            return map_rpc_error_to_exit(&err);
        }
    };

    let summary_obj = res.get("summary").unwrap_or(&res);
    let total = summary_obj
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(stats.total);
    let ok = summary_obj
        .get("ok")
        .and_then(Value::as_u64)
        .unwrap_or(stats.ok);
    let failed = summary_obj
        .get("failed")
        .and_then(Value::as_u64)
        .unwrap_or(stats.failed);
    let timeout = summary_obj
        .get("timeout")
        .and_then(Value::as_u64)
        .unwrap_or(stats.timeout);
    let offline = summary_obj
        .get("offline")
        .and_then(Value::as_u64)
        .unwrap_or(stats.offline);
    let denied = summary_obj
        .get("denied")
        .and_then(Value::as_u64)
        .unwrap_or(stats.denied);
    let busy = summary_obj
        .get("busy")
        .and_then(Value::as_u64)
        .unwrap_or(stats.busy);

    if format == OutputFormat::Json {
        let json_summary = if summary_obj.is_object() && summary_obj.get("total").is_some() {
            summary_obj.clone()
        } else {
            json!({
                "total": total,
                "ok": ok,
                "failed": failed,
                "timeout": timeout,
                "offline": offline,
                "denied": denied,
                "busy": busy,
            })
        };
        if let Ok(line) = serde_json::to_string(&json_summary) {
            eprintln!("{line}");
        }
    } else {
        let mut extra = String::new();
        if denied > 0 {
            extra.push_str(&format!(" · {denied} denied"));
        }
        if busy > 0 {
            extra.push_str(&format!(" · {busy} busy"));
        }
        eprintln!(
            "{ok}/{total} ok · {failed} failed · {timeout} timeout · {offline} offline{extra}"
        );
    }

    if total == 0 {
        return EXIT_NO_TARGETS;
    }

    let mut code = EXIT_OK;
    if timeout > 0 {
        code = combine_exit_codes(code, EXIT_TIMEOUT);
    }
    if failed > 0 || denied > 0 || busy > 0 || offline > 0 || ok < total {
        code = combine_exit_codes(code, EXIT_FAILED);
    }
    code
}

#[allow(clippy::too_many_arguments)]
pub async fn run_fleet_exec(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    selector: String,
    command: String,
    cwd: Option<String>,
    timeout_ms: u64,
    parallel: usize,
    format: OutputFormat,
) -> i32 {
    let mut params = json!({
        "selector": selector,
        "command": command,
        "timeout_ms": timeout_ms,
        "parallel": parallel,
    });
    if let Some(dir) = cwd {
        params["cwd"] = Value::String(dir);
    }
    run_fleet_fanout(server, token, tls, selector, "fleet/exec", params, format).await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_fleet_tool(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    selector: String,
    name: String,
    arguments: Value,
    timeout_ms: u64,
    parallel: usize,
    format: OutputFormat,
) -> i32 {
    let params = json!({
        "selector": selector,
        "name": name,
        "arguments": arguments,
        "timeout_ms": timeout_ms,
        "parallel": parallel,
    });
    run_fleet_fanout(server, token, tls, selector, "fleet/tool", params, format).await
}

pub(super) async fn call_fleet_fanout(
    target: &FleetClientTarget,
    selector: &str,
    method: &str,
    params: Value,
) -> Result<(String, bool)> {
    Selector::parse(selector)?;
    call_fleet_fanout_raw(target, method, params).await
}

pub(super) async fn call_fleet_fanout_raw(
    target: &FleetClientTarget,
    method: &str,
    params: Value,
) -> Result<(String, bool)> {
    let (rpc, mut notif_rx, _server_info) =
        connect_ctl(&target.server, target.token.clone(), target.tls.as_ref()).await?;

    let (done_tx, mut done_rx) = oneshot::channel::<()>();
    let collector = tokio::spawn(async move {
        let mut stats = FanoutStats::default();
        let mut blocks: Vec<String> = Vec::new();
        loop {
            tokio::select! {
                biased;
                maybe_notif = notif_rx.recv() => {
                    match maybe_notif {
                        Some(notif) => {
                            if notif.method == "fleet/result" {
                                stats.record_result(&notif.params);
                                blocks.push(format_fanout_block(&notif.params));
                            }
                        }
                        None => break,
                    }
                }
                _ = &mut done_rx => {
                    while let Ok(notif) = notif_rx.try_recv() {
                        if notif.method == "fleet/result" {
                            stats.record_result(&notif.params);
                            blocks.push(format_fanout_block(&notif.params));
                        }
                    }
                    break;
                }
            }
        }
        (blocks, stats)
    });

    let rpc_res = rpc.request(method, params).await;
    let _ = done_tx.send(());
    let (blocks, stats) = collector.await.unwrap_or_default();

    let res = rpc_res.with_context(|| format!("{method} failed"))?;
    let counts = stats.resolve_counts(&res);
    let any_failed =
        counts.any_failed() || res.get("any_failed").and_then(Value::as_bool) == Some(true);

    let mut out = blocks.join("");
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&counts.summary_line());

    Ok((out, any_failed))
}

/// Executes a shell command across fleet workers matching `selector` and returns `(report, any_failed)`.
#[allow(clippy::too_many_arguments)]
pub async fn call_fleet_exec(
    target: &FleetClientTarget,
    selector: &str,
    command: &str,
    cwd: Option<&str>,
    timeout_ms: u64,
    parallel: usize,
) -> Result<(String, bool)> {
    let mut params = json!({
        "selector": selector,
        "command": command,
        "timeout_ms": timeout_ms,
        "parallel": parallel,
    });
    if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        params["cwd"] = Value::String(dir.to_string());
    }
    call_fleet_fanout(target, selector, "fleet/exec", params).await
}

/// Invokes a harness tool across fleet workers matching `selector` and returns `(report, any_failed)`.
#[allow(clippy::too_many_arguments)]
pub async fn call_fleet_tool(
    target: &FleetClientTarget,
    selector: &str,
    name: &str,
    arguments: Value,
    timeout_ms: u64,
    parallel: usize,
) -> Result<(String, bool)> {
    let params = json!({
        "selector": selector,
        "name": name,
        "arguments": arguments,
        "timeout_ms": timeout_ms,
        "parallel": parallel,
    });
    call_fleet_fanout(target, selector, "fleet/tool", params).await
}

/// Invokes a server-bound, pre-authorized fleet tool dispatch by opaque `dispatch_id`
/// and returns `(report, any_failed)`.
///
/// Carries only the opaque `dispatch_id` on the wire; targets, tool name, validated arguments,
/// project confinement, grants, and leases are bound server-side.
pub async fn call_fleet_tool_bound(
    target: &FleetClientTarget,
    dispatch_id: &str,
) -> Result<(String, bool)> {
    let trimmed = dispatch_id.trim();
    if trimmed.is_empty() {
        bail!("dispatch_id cannot be empty");
    }
    let params = json!({
        "dispatch_id": trimmed,
    });
    call_fleet_fanout_raw(target, "fleet/tool_bound", params).await
}
