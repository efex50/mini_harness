use super::*;

/// Denies `method` when the token scope does not list its action. `fleet/tool` is also
/// checked against the tool allowlist, and each harness tool maps to its own action (G6):
/// `shell` requires `exec`, `edit` requires `edit`, `subagent` requires `subagent`, and only
/// the read-only tools (`ls`/`read`/`search`) are covered by the `tool` action, so a
/// `tool`-scoped token can no longer write files or spawn subagents.
pub(super) fn scope_check_action(
    scope: Option<&TokenScope>,
    method: &str,
    params: &Value,
) -> Option<(i64, String)> {
    if method == "fleet/tool" {
        let raw_name = params.get("name").and_then(Value::as_str);
        match raw_name {
            Some(name) => {
                // Descriptor-first admission applies to every caller, including unrestricted or
                // `scope: None` controllers: unknown tools, recursive `fleet`, and opted-out
                // descriptors are always denied and never fall back to legacy handling.
                let admitted = match admit_ctl_tool(name) {
                    Ok(admitted) => admitted,
                    Err(denied) => return Some((ERR_DENIED, denied.to_string())),
                };
                let scope = scope?;
                let canonical = admitted.canonical_name();
                if !scope.allows_tool(canonical) {
                    return Some((
                        ERR_DENIED,
                        format!("token scope does not permit tool `{canonical}`"),
                    ));
                }
                let required = admitted.required_action();
                if !scope.allows_action(required) {
                    return Some((
                        ERR_DENIED,
                        format!(
                            "token scope does not permit tool `{canonical}` (requires action `{required}`)"
                        ),
                    ));
                }
                return None;
            }
            None => {
                let scope = scope?;
                if !scope.tools.is_empty() || !scope.actions.is_empty() {
                    return Some((ERR_DENIED, "missing tool name".to_string()));
                }
                return None;
            }
        }
    }
    let scope = scope?;
    let raw_action = method.strip_prefix("fleet/")?;
    let action = match raw_action {
        "approve" => "prompt",
        "files_list" | "files_stat" | "files_read" => "files",
        "files_write" => "files.write",
        other => other,
    };
    if !scope.allows_action(action) {
        return Some((
            ERR_DENIED,
            format!("token scope does not permit action `{action}`"),
        ));
    }
    None
}

/// Denies the request if any of `matched` is outside the token's worker scope.
pub(super) fn scope_check_workers(
    scope: Option<&TokenScope>,
    matched: &[Arc<WorkerHandle>],
) -> std::result::Result<(), (i64, String)> {
    let Some(scope) = scope else {
        return Ok(());
    };
    let mut outside: Vec<&str> = matched
        .iter()
        .filter(|w| !scope.allows_worker(&w.eff_info()))
        .map(|w| w.info.id.as_str())
        .collect();
    if outside.is_empty() {
        return Ok(());
    }
    outside.sort_unstable();
    Err((
        ERR_DENIED,
        format!(
            "token scope does not cover worker(s): {}",
            outside.join(", ")
        ),
    ))
}

/// Largest accepted remote path length for ctl file methods.
pub(super) const CTL_FILE_PATH_MAX_BYTES: usize = 4096;
pub(super) const ERR_CTL_INTERNAL: i64 = -32603;

/// Maps the HTTP-style status the shared worker file helpers return onto a ctl RPC code.
pub(super) fn ctl_file_err_code(status: u16) -> i64 {
    match status {
        404 => ERR_NO_WORKERS,
        403 => ERR_DENIED,
        // 409: worker lacks the capability (old worker / uploads not allowed) or conflict.
        409 => ERR_WORKER_BUSY,
        504 => ERR_TIMEOUT,
        400 | 413 => ERR_INVALID_PARAMS,
        _ => ERR_CTL_INTERNAL,
    }
}

/// Decoded byte length of a standard padded base64 string (no decoding performed).
pub(super) fn b64_decoded_len(b64: &str) -> u64 {
    let n = b64.len() as u64;
    let pad = b64.bytes().rev().take(2).filter(|b| *b == b'=').count() as u64;
    (n / 4 * 3).saturating_sub(pad)
}

/// `fleet/files_list|stat|read|write`: single-worker file access reusing the admin file
/// helpers. Audits list/stat/read/write (path + worker + sizes, never contents).
pub(super) async fn handle_ctl_files(
    req: &IncomingRequest,
    state: &Arc<FleetState>,
    scope: Option<&TokenScope>,
    actor: &AuditActor,
    action_denied: Option<(i64, String)>,
) -> std::result::Result<Value, (i64, String)> {
    let params = &req.params;
    let op = req.method.trim_start_matches("fleet/files_").to_string();
    let audit_action = format!("fleet.files.{}", if op == "write" { "write" } else { &op });
    let worker_id = params
        .get("worker")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let mut detail = json!({ "worker": worker_id, "path": path });
    let target = (!worker_id.is_empty()).then(|| worker_id.clone());

    let (result, bytes, record_ok): (std::result::Result<Value, (i64, String)>, u64, bool) =
        async {
            if let Some(denied) = action_denied {
                return (Err(denied), 0, false);
            }
            if worker_id.is_empty() {
                return (
                    Err((ERR_INVALID_PARAMS, "`worker` is required".to_string())),
                    0,
                    false,
                );
            }
            if path.len() > CTL_FILE_PATH_MAX_BYTES {
                return (
                    Err((
                        ERR_INVALID_PARAMS,
                        "path exceeds maximum length".to_string(),
                    )),
                    0,
                    false,
                );
            }
            let handle = state
                .workers
                .lock()
                .expect("workers lock poisoned")
                .get(&worker_id)
                .cloned();
            let Some(handle) = handle else {
                return (
                    Err((
                        ERR_NO_WORKERS,
                        format!("worker `{worker_id}` is not online"),
                    )),
                    0,
                    false,
                );
            };
            if let Err(e) = scope_check_workers(scope, std::slice::from_ref(&handle)) {
                return (Err(e), 0, false);
            }
            let core = state.admin_core();
            let to_rpc = |e: (u16, String)| {
                let code = if e.1.contains("RPC error -32009:") {
                    ERR_TARGET_EXISTS
                } else {
                    ctl_file_err_code(e.0)
                };
                (code, e.1)
            };
            match op.as_str() {
                "list" => {
                    let r = core
                        .worker_file_list(&worker_id, &path)
                        .await
                        .map_err(to_rpc);
                    (r, 0, true)
                }
                "stat" => {
                    let r = core
                        .worker_file_stat(&worker_id, &path)
                        .await
                        .map_err(to_rpc);
                    (r, 0, true)
                }
                "read" => {
                    let len = params
                        .get("len")
                        .and_then(Value::as_u64)
                        .map_or(FILE_CHUNK_BYTES, |l| {
                            usize::try_from(l).unwrap_or(FILE_CHUNK_BYTES)
                        })
                        .clamp(1, FILE_CHUNK_BYTES);
                    let r = core
                        .worker_file_read(&worker_id, &path, offset, len)
                        .await
                        .map_err(to_rpc);
                    let (bytes, size) = match &r {
                        Ok(v) => (
                            v.get("len").and_then(Value::as_u64).unwrap_or(0),
                            v.get("size").and_then(Value::as_u64),
                        ),
                        Err(_) => (0, None),
                    };
                    if let Some(obj) = detail.as_object_mut() {
                        obj.insert("offset".into(), json!(offset));
                        if let Some(size) = size {
                            obj.insert("size".into(), json!(size));
                        }
                    }
                    // One audit record per file: the first chunk (offset 0) or any failure.
                    (r, bytes, offset == 0)
                }
                _ => {
                    let fw: FileWriteParams = match serde_json::from_value(params.clone()) {
                        Ok(p) => p,
                        Err(e) => {
                            return (
                                Err((ERR_INVALID_PARAMS, format!("invalid write params: {e}"))),
                                0,
                                false,
                            );
                        }
                    };
                    if let Err(e) = validate_upload_id(&fw.upload_id) {
                        return (Err((ERR_INVALID_PARAMS, e.to_string())), 0, false);
                    }
                    let chunk_bytes = b64_decoded_len(&fw.b64);
                    let total = fw.offset.saturating_add(chunk_bytes);
                    if let Some(obj) = detail.as_object_mut() {
                        obj.insert("upload_id".into(), json!(fw.upload_id));
                        obj.insert("offset".into(), json!(fw.offset));
                        obj.insert("overwrite".into(), json!(fw.overwrite));
                        obj.insert("final".into(), json!(fw.final_chunk));
                    }
                    let fin = fw.final_chunk;
                    let r = core.worker_file_write(&worker_id, fw).await.map_err(to_rpc);
                    (r, total, fin)
                }
            }
        }
        .await;

    // Reads: first chunk or any failure; writes: final chunk or any failure; list/stat: always.
    let is_err = result.is_err();
    if record_ok || is_err {
        if let Some(obj) = detail.as_object_mut() {
            if op == "read" || op == "write" {
                obj.insert("bytes".into(), json!(bytes));
            }
            if let Ok(v) = &result
                && op == "list"
                && let Some(n) = v.get("entries").and_then(Value::as_array).map(Vec::len)
            {
                obj.insert("entries".into(), json!(n));
            }
            if let Ok(v) = &result
                && op == "write"
                && let Some(sz) = v.get("size").and_then(Value::as_u64)
            {
                obj.insert("size".into(), json!(sz));
            }
        }
        match &result {
            Ok(_) => state.audit.ok(&audit_action, actor.clone(), target, detail),
            Err((code, msg)) if *code == ERR_DENIED => {
                state
                    .audit
                    .denied(&audit_action, actor.clone(), target, detail, msg.clone())
            }
            Err((_, msg)) => {
                state
                    .audit
                    .error(&audit_action, actor.clone(), target, detail, msg.clone())
            }
        }
    }
    result
}

/// G11: worker-reported metadata fields are truncated before they reach an LLM (the admin
/// agent consumes `fleet list` / `fleet tool` output as tool results).
pub(super) const CTL_LIST_FIELD_MAX_BYTES: usize = 128;
/// G11: maximum number of tags surfaced per worker in `fleet list`.
pub(super) const CTL_LIST_MAX_TAGS: usize = 32;
// Note (G11, neon review): the 32 KiB worker-output cap + `[untrusted worker output]`
// banner moved to the LLM boundary (`admin/agent.rs`,
// `ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES` / `format_untrusted_worker_report`) so raw
// `fleet/tool` ctl results stay faithful for programmatic callers and exec output is
// covered as well.

/// Byte-bounded truncation that never splits a UTF-8 character.
/// F26: worker-to-worker copy. Enforces read authorization on the source and write
/// authorization on the destination separately, then relays one 128 KiB chunk at a time.
pub(super) async fn handle_ctl_files_copy(
    params: &Value,
    state: &Arc<FleetState>,
    scope: Option<&TokenScope>,
    actor: &AuditActor,
) -> std::result::Result<Value, (i64, String)> {
    let text = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let src_worker = text("src_worker");
    let src_path = text("src_path");
    let dst_worker = text("dst_worker");
    let dst_path = text("dst_path");
    let overwrite = params
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mkdir = params
        .get("mkdir")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut detail = json!({
        "src_worker": src_worker,
        "src_path": src_path,
        "dst_worker": dst_worker,
        "dst_path": dst_path,
        "overwrite": overwrite,
    });
    let audit_action = "fleet.files.copy";
    let target = Some(format!("{src_worker}->{dst_worker}"));

    let result: std::result::Result<Value, (i64, String)> = async {
        if src_worker.is_empty()
            || src_path.is_empty()
            || dst_worker.is_empty()
            || dst_path.is_empty()
        {
            return Err((
                ERR_INVALID_PARAMS,
                "src_worker, src_path, dst_worker and dst_path are required".to_string(),
            ));
        }
        // Authorization is deliberately split: reading the source and writing the
        // destination are different permissions and may target different workers.
        let src_params = json!({ "worker": src_worker, "path": src_path });
        if let Some(denied) = scope_check_action(scope, "fleet/files_read", &src_params) {
            return Err(denied);
        }
        let dst_params = json!({ "worker": dst_worker, "path": dst_path });
        if let Some(denied) = scope_check_action(scope, "fleet/files_write", &dst_params) {
            return Err(denied);
        }
        let (src_handle, dst_handle) = {
            let workers = state.workers.lock().expect("workers lock poisoned");
            (
                workers.get(&src_worker).cloned(),
                workers.get(&dst_worker).cloned(),
            )
        };
        let (Some(src_handle), Some(dst_handle)) = (src_handle, dst_handle) else {
            return Err((
                ERR_NO_WORKERS,
                "source and destination workers must both be online".to_string(),
            ));
        };
        if let Err(e) = scope_check_workers(scope, std::slice::from_ref(&src_handle)) {
            return Err(e);
        }
        if let Err(e) = scope_check_workers(scope, std::slice::from_ref(&dst_handle)) {
            return Err(e);
        }
        if !src_handle.caps().files {
            return Err((
                ERR_WORKER_BUSY,
                "source worker does not support file browsing".to_string(),
            ));
        }
        if !dst_handle.caps().upload {
            return Err((
                ERR_DENIED,
                "destination worker does not allow remote uploads                  (start it with --allow-remote-upload)"
                    .to_string(),
            ));
        }
        state
            .admin_core()
            .copy_worker_file(
                &src_worker,
                &src_path,
                &dst_worker,
                &dst_path,
                overwrite,
                mkdir,
            )
            .await
            .map_err(|(status, msg)| (ctl_file_err_code(status), msg))
    }
    .await;

    if let Some(obj) = detail.as_object_mut() {
        if let Ok(v) = &result {
            obj.insert(
                "bytes".into(),
                v.get("bytes").cloned().unwrap_or(Value::Null),
            );
            obj.insert(
                "sha256".into(),
                v.get("sha256").cloned().unwrap_or(Value::Null),
            );
        }
    }
    match &result {
        Ok(_) => state.audit.ok(audit_action, actor.clone(), target, detail),
        Err((code, msg)) if *code == ERR_DENIED => {
            state
                .audit
                .denied(audit_action, actor.clone(), target, detail, msg.clone())
        }
        Err((_, msg)) => {
            state
                .audit
                .error(audit_action, actor.clone(), target, detail, msg.clone())
        }
    }
    result
}

pub(super) fn truncate_utf8_bounded(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

pub(super) fn handle_ctl_list(
    params: &Value,
    state: &FleetState,
    scope: Option<&TokenScope>,
) -> std::result::Result<Value, (i64, String)> {
    let raw_sel = params
        .get("selector")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let selector = Selector::parse(raw_sel).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
    let mut matched = state.snapshot_workers(&selector);
    if let Some(scope) = scope {
        matched.retain(|w| scope.allows_worker(&w.eff_info()));
    }

    // G11: worker-reported strings are untrusted input for the LLM; bound their size.
    let trunc = |s: &str| truncate_utf8_bounded(s, CTL_LIST_FIELD_MAX_BYTES);
    let mut views: Vec<WorkerView> = matched
        .into_iter()
        .map(|w| {
            let (status, rtt_ms, active_tasks, inflight) = worker_metrics(&w);
            let tags: Vec<String> = w
                .effective_tags()
                .into_iter()
                .take(CTL_LIST_MAX_TAGS)
                .map(|t| trunc(&t))
                .collect();
            WorkerView {
                id: w.info.id.clone(),
                hostname: trunc(&w.info.hostname),
                os: trunc(&w.info.os),
                arch: trunc(&w.info.arch),
                version: trunc(&w.info.version),
                cwd: trunc(&w.info.cwd),
                tags,
                permission: trunc(&w.info.permission),
                allow_outside_workspace: w.info.allow_outside_workspace,
                prompt: w.info.caps.prompt,
                peer: w.info.peer.clone(),
                connected_secs: w.connected_at.elapsed().as_secs(),
                rtt_ms,
                status,
                active_tasks,
                inflight,
                draining: w.is_draining(),
                token_id: Some(w.token_id.clone()),
                token_name: Some(w.token_name.clone()),
                health: w.health_snapshot().map(|(h, _)| h),
            }
        })
        .collect();
    views.sort_by(|a, b| a.id.cmp(&b.id));

    let (active, max) = state.acp_counts();
    Ok(json!({
        "workers": views,
        "acp": {
            "active": active,
            "max": max,
        },
        // G11: tell the consuming LLM that worker-reported fields are untrusted.
        "untrusted": "worker-reported fields (hostname/os/arch/version/cwd/tags/permission) are truncated and untrusted",
    }))
}

pub(super) struct FanoutWorkerOutcome {
    worker: String,
    status: &'static str,
    output: String,
    exit_code: Option<i32>,
    duration_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoundToolCallParams {
    dispatch_id: String,
}

/// `fleet/tool_bound`: executes a pre-authorized, single-use server dispatch record.
///
/// Only internal server agent controller tokens may invoke this method; external controllers
/// (even unscoped ones) are rejected, and unknown/extra fields are rejected by `deny_unknown_fields`.
pub(super) async fn handle_ctl_tool_bound(
    req: &IncomingRequest,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    actor: &AuditActor,
) -> std::result::Result<Value, (i64, String)> {
    let caller_token_id = actor.token_id.as_deref().unwrap_or("");
    let is_internal_main = constant_time_eq(
        caller_token_id.as_bytes(),
        INTERNAL_MAIN_AGENT_TOKEN_ID.as_bytes(),
    );
    let is_internal_admin = constant_time_eq(
        caller_token_id.as_bytes(),
        crate::fleet::tokens::INTERNAL_ADMIN_AGENT_TOKEN_ID.as_bytes(),
    );
    if !is_internal_main && !is_internal_admin {
        return Err((
            ERR_DENIED,
            "fleet/tool_bound is restricted to internal server agents".to_string(),
        ));
    }

    let parsed: BoundToolCallParams = serde_json::from_value(req.params.clone()).map_err(|e| {
        (
            ERR_INVALID_PARAMS,
            format!("invalid bound tool params: {e}"),
        )
    })?;
    if parsed.dispatch_id.trim().is_empty() {
        return Err((ERR_INVALID_PARAMS, "missing `dispatch_id`".to_string()));
    }

    let prepared = state
        .dispatch_records
        .take(&parsed.dispatch_id, caller_token_id)
        .map_err(|d| (ERR_DENIED, d.to_string()))?;

    let req_id = serde_json::to_value(&req.id).unwrap_or(Value::Null);
    let executed = execute_prepared_on_workers(
        &state,
        prepared,
        Some(CtlFanoutSink {
            ctl_rpc,
            req_id,
            actor: actor.clone(),
        }),
    )
    .await
    .map_err(|d| (ERR_DENIED, d.to_string()))?;
    Ok(executed.summary_json)
}

pub(super) async fn handle_ctl_tool_fanout(
    req: &IncomingRequest,
    state: Arc<FleetState>,
    ctl_rpc: RpcClient,
    scope: Option<&TokenScope>,
    actor: &AuditActor,
) -> std::result::Result<Value, (i64, String)> {
    let raw_sel = req
        .params
        .get("selector")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `selector`".to_string()))?;
    let selector = Selector::parse(raw_sel).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;

    let is_exec = req.method == "fleet/exec";
    let (admitted, tool_name, arguments, timeout_ms, kind, task_text) = if is_exec {
        let command = req
            .params
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `command`".to_string()))?;
        let timeout_ms = req
            .params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000);
        let mut args = json!({
            "command": command,
            "timeout_ms": timeout_ms,
        });
        if let Some(cwd) = req.params.get("cwd").and_then(Value::as_str) {
            args.as_object_mut()
                .expect("object")
                .insert("cwd".to_string(), json!(cwd));
        }
        let admitted = admit_ctl_tool("shell").map_err(|d| (ERR_DENIED, d.to_string()))?;
        (
            admitted,
            "shell".to_string(),
            args,
            timeout_ms,
            TaskKind::Exec,
            redact_secrets(command),
        )
    } else {
        let parsed: ToolCallParams = serde_json::from_value(req.params.clone())
            .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid tool call params: {e}")))?;
        let admitted = admit_ctl_tool(&parsed.name).map_err(|d| (ERR_DENIED, d.to_string()))?;
        if let Some(scope) = scope {
            let canonical = admitted.canonical_name();
            if !scope.allows_tool(canonical) {
                return Err((
                    ERR_DENIED,
                    format!("token scope does not permit tool `{canonical}`"),
                ));
            }
            let required = admitted.required_action();
            if !scope.allows_action(required) {
                return Err((
                    ERR_DENIED,
                    format!(
                        "token scope does not permit tool `{canonical}` (requires action `{required}`)"
                    ),
                ));
            }
        }
        let normalized_args = validate_and_normalize_args(admitted, parsed.arguments)
            .map_err(|d| (ERR_INVALID_PARAMS, d.to_string()))?;
        let timeout_ms = req
            .params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000);
        let canonical = admitted.canonical_name().to_string();
        let redacted_args = redact_json_value(&normalized_args);
        let text = redact_secrets(&format!("{canonical} {redacted_args}"));
        (
            admitted,
            canonical,
            normalized_args,
            timeout_ms,
            TaskKind::Tool,
            text,
        )
    };
    let is_remote = admitted.remote_spec().is_some();

    let parallel = req
        .params
        .get("parallel")
        .and_then(Value::as_u64)
        .unwrap_or(state.cfg.max_parallel as u64)
        .clamp(1, state.cfg.max_parallel.max(1) as u64) as usize;

    let matched = state.matching_workers(&selector);
    if matched.is_empty() {
        return Err((
            ERR_NO_WORKERS,
            format!("no connected workers matched `{raw_sel}`"),
        ));
    }
    scope_check_workers(scope, &matched)?;

    // Descriptor-backed remote workspace tools must NEVER fall back to legacy `harness/tool_call`.
    if is_remote {
        for worker in &matched {
            if worker.is_draining() {
                return Err((
                    ERR_DENIED,
                    format!("worker `{}` is draining", worker.info.id),
                ));
            }
            let caps = worker.caps();
            if !caps.tools.iter().any(|t| t == &tool_name) {
                return Err((
                    ERR_DENIED,
                    format!(
                        "worker `{}` does not advertise tool `{tool_name}`",
                        worker.info.id
                    ),
                ));
            }
            if !caps.scoped_tool_call {
                return Err((
                    ERR_DENIED,
                    format!(
                        "worker `{}` does not support scoped tool calls (`{METHOD_TOOL_CALL_V1}`)",
                        worker.info.id
                    ),
                ));
            }
        }
    }

    let total = matched.len();
    let mut worker_ids: Vec<String> = matched.iter().map(|w| w.info.id.clone()).collect();
    worker_ids.sort();

    let fan_id = format!("f-{}", state.task_seq.fetch_add(1, Ordering::Relaxed));
    let task_params = if is_exec {
        json!({
            "cwd": req
                .params
                .get("cwd")
                .and_then(Value::as_str)
                .map(redact_secrets),
            "timeout_ms": timeout_ms,
            "parallel": parallel,
        })
    } else {
        json!({
            "name": tool_name,
            "arguments": redact_json_value(&arguments),
        })
    };
    let mut rec = TaskRecord::start(
        fan_id.clone(),
        kind,
        TaskActor::from_audit("ctl", actor),
        raw_sel,
        &task_text,
        task_params,
    );
    rec.workers = worker_ids.clone();
    state.history.insert(rec);

    let is_main_actor = actor.token_id.as_deref() == Some(INTERNAL_MAIN_AGENT_TOKEN_ID);
    let req_id_json = serde_json::to_value(&req.id).unwrap_or(Value::Null);
    let fan_sem = Arc::new(Semaphore::new(parallel));
    let mut join_set = JoinSet::new();

    for worker in matched {
        let fan_permit = fan_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| (-32000, "fanout semaphore closed".to_string()))?;
        let ctl_rpc_clone = ctl_rpc.clone();
        let req_id_clone = req_id_json.clone();
        let tool_name_clone = tool_name.clone();
        let args_clone = arguments.clone();
        let state_clone = Arc::clone(&state);
        let is_main_actor_clone = is_main_actor;

        join_set.spawn(async move {
            let _fan_permit = fan_permit;
            let started = Instant::now();
            if is_remote
                && (worker.is_draining()
                    || !state_clone
                        .worker(&worker.info.id)
                        .is_some_and(|live| live.conn_id == worker.conn_id))
            {
                let msg = "worker is draining or connection changed".to_string();
                let _ = ctl_rpc_clone
                    .notify(
                        "fleet/result",
                        json!({
                            "req": req_id_clone,
                            "worker": worker.info.id,
                            "status": "offline",
                            "output": msg,
                            "isError": true,
                            "exitCode": Value::Null,
                            "duration_ms": 0,
                        }),
                    )
                    .await;
                return FanoutWorkerOutcome {
                    worker: worker.info.id.clone(),
                    status: "offline",
                    output: msg,
                    exit_code: None,
                    duration_ms: 0,
                };
            }
            let Ok(_inflight_permit) = worker.inflight.clone().try_acquire_owned() else {
                let msg = "worker busy (max_inflight reached)".to_string();
                let _ = ctl_rpc_clone
                    .notify(
                        "fleet/result",
                        json!({
                            "req": req_id_clone,
                            "worker": worker.info.id,
                            "status": "busy",
                            "output": msg,
                            "isError": true,
                            "exitCode": Value::Null,
                            "duration_ms": 0,
                        }),
                    )
                    .await;
                return FanoutWorkerOutcome {
                    worker: worker.info.id.clone(),
                    status: "busy",
                    output: msg,
                    exit_code: None,
                    duration_ms: 0,
                };
            };

            let exec_id = format!(
                "tc-{}-{}",
                state_clone.task_seq.fetch_add(1, Ordering::Relaxed),
                random_hex(8)
            );
            let main_exec_guard =
                (is_main_actor_clone && (is_remote || tool_name_clone == "shell")).then(|| {
                    state_clone.register_main_tool_exec(&exec_id, &worker.info.id, worker.conn_id)
                });

            let rpc_call = if is_remote {
                let scoped = ScopedToolCallParams {
                    name: tool_name_clone.clone(),
                    arguments: args_clone,
                    exec_id: exec_id.clone(),
                    project_root: None,
                    lease: None,
                    pre_approved: false,
                };
                match serde_json::to_value(&scoped) {
                    Ok(params) => Some((METHOD_TOOL_CALL_V1, params)),
                    Err(err) => {
                        drop(main_exec_guard);
                        let msg =
                            redact_secrets(&format!("failed to encode scoped tool params: {err}"));
                        let duration_ms = started.elapsed().as_millis() as u64;
                        let _ = ctl_rpc_clone
                            .notify(
                                "fleet/result",
                                json!({
                                    "req": req_id_clone,
                                    "worker": worker.info.id,
                                    "status": "failed",
                                    "output": msg,
                                    "isError": true,
                                    "exitCode": Value::Null,
                                    "duration_ms": duration_ms,
                                }),
                            )
                            .await;
                        return FanoutWorkerOutcome {
                            worker: worker.info.id.clone(),
                            status: "failed",
                            output: msg,
                            exit_code: None,
                            duration_ms,
                        };
                    }
                }
            } else {
                Some((
                    "harness/tool_call",
                    json!({
                        "name": tool_name_clone,
                        "arguments": args_clone,
                        "exec_id": exec_id,
                    }),
                ))
            };
            let (rpc_method, rpc_params) = rpc_call.expect("rpc call constructed above");

            let call_timeout = Duration::from_millis(timeout_ms.saturating_add(5_000));
            // A pending human approval on this worker connection extends the deadline
            // (see `await_with_approval_grace`) so the wait never races `timeout_ms + 5s`.
            let rpc_res = state_clone
                .await_with_approval_grace(
                    &worker.info.id,
                    worker.conn_id,
                    call_timeout,
                    worker.rpc.request(rpc_method, rpc_params),
                )
                .await;
            drop(main_exec_guard);

            let (status, output, is_error, exit_code) = match rpc_res {
                Ok(Ok(val)) => {
                    let output = val
                        .get("output")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| val.to_string());
                    let mut is_error = if is_remote {
                        val.get("isError").and_then(Value::as_bool).unwrap_or(true)
                    } else {
                        val.get("isError").and_then(Value::as_bool).unwrap_or(false)
                    };
                    let exit_code = if tool_name_clone == "shell" {
                        val.get("exitCode")
                            .and_then(Value::as_i64)
                            .and_then(|c| i32::try_from(c).ok())
                            .or_else(|| parse_shell_exit_code(&output))
                    } else {
                        None
                    };
                    if exit_code.is_some_and(|c| c != 0) {
                        is_error = true;
                    }
                    let status = if !is_error {
                        "ok"
                    } else if exit_code.is_none() && is_denied_message(&output) {
                        "denied"
                    } else {
                        "failed"
                    };
                    (status, output, is_error, exit_code)
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    let status = if msg.contains("EOF") || msg.contains("closed") {
                        "offline"
                    } else if is_denied_message(&msg) {
                        "denied"
                    } else {
                        "failed"
                    };
                    (status, msg, true, None)
                }
                Err(_) => ("timeout", "tool call timed out".to_string(), true, None),
            };

            // Redact secrets on outward notifications and persisted task history while keeping
            // programmatic controller framing intact (no untrusted LLM banner/cap here).
            let safe_output = redact_secrets(&output);

            let duration_ms = started.elapsed().as_millis() as u64;
            let _ = ctl_rpc_clone
                .notify(
                    "fleet/result",
                    json!({
                        "req": req_id_clone,
                        "worker": worker.info.id,
                        "status": status,
                        "output": safe_output,
                        "isError": is_error,
                        "exitCode": exit_code,
                        "duration_ms": duration_ms,
                    }),
                )
                .await;

            FanoutWorkerOutcome {
                worker: worker.info.id.clone(),
                status,
                output: safe_output,
                exit_code,
                duration_ms,
            }
        });
    }

    let mut ok_count = 0usize;
    let mut failed_count = 0usize;
    let mut denied_count = 0usize;
    let mut busy_count = 0usize;
    let mut timeout_count = 0usize;
    let mut offline_count = 0usize;
    let mut worker_results: Vec<WorkerTaskResult> = Vec::with_capacity(total);

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(outcome) => {
                match outcome.status {
                    "ok" => ok_count += 1,
                    "timeout" => timeout_count += 1,
                    "offline" => offline_count += 1,
                    "denied" => denied_count += 1,
                    "busy" => busy_count += 1,
                    _ => failed_count += 1,
                }
                let code_str = outcome
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let formatted = format!(
                    "=== {} ({}, exit {}) ===\n{}\n",
                    outcome.worker, outcome.status, code_str, outcome.output
                );
                state.history.append_output(&fan_id, formatted.as_bytes());
                worker_results.push(WorkerTaskResult {
                    worker: outcome.worker,
                    status: outcome.status.to_string(),
                    exit_code: outcome.exit_code,
                    duration_ms: outcome.duration_ms,
                    summary: summarize_output(&outcome.output),
                });
            }
            Err(_) => failed_count += 1,
        }
    }

    worker_results.sort_by(|a, b| a.worker.cmp(&b.worker));
    let any_failed = total == 0
        || ok_count < total
        || failed_count > 0
        || denied_count > 0
        || busy_count > 0
        || timeout_count > 0
        || offline_count > 0;
    let final_status = if ok_count == total && !any_failed {
        "ok"
    } else if ok_count == 0 {
        "failed"
    } else {
        "partial"
    };
    let shared_exit_code = worker_results.first().and_then(|first| {
        first.exit_code.filter(|code| {
            worker_results.len() == total
                && worker_results.iter().all(|r| r.exit_code == Some(*code))
        })
    });
    let overall_summary = if worker_results.len() == 1 {
        worker_results[0].summary.clone()
    } else {
        worker_results
            .iter()
            .map(|r| format!("[{}: {}] {}", r.worker, r.status, r.summary))
            .collect::<Vec<_>>()
            .join("\n")
    };
    state.history.finish(&fan_id, final_status, |rec| {
        rec.exit_code = shared_exit_code;
        rec.summary = overall_summary;
        rec.results = worker_results;
    });

    Ok(json!({
        "workers": worker_ids,
        "total": total,
        "ok": ok_count,
        "failed": failed_count,
        "denied": denied_count,
        "busy": busy_count,
        "timeout": timeout_count,
        "offline": offline_count,
        "any_failed": any_failed,
    }))
}
