use super::*;

impl AdminCore {
    /// Sends `worker/control` to a live worker. `Err` carries `(http_status, message)`.
    pub async fn worker_control(
        &self,
        id: &str,
        action: ControlAction,
    ) -> std::result::Result<Value, (u16, String)> {
        let handle = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        if !handle.caps().control {
            return Err((
                409,
                "worker does not accept remote control (old version, or started without --allow-remote-control)"
                    .to_string(),
            ));
        }
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            handle
                .rpc
                .request("worker/control", json!({ "action": action.as_str() })),
        )
        .await
        .map_err(|_| (504, "worker did not answer in time".to_string()))?;
        match res {
            Ok(v) => {
                if let Some(d) = v.get("draining").and_then(Value::as_bool) {
                    handle.draining.store(d, Ordering::Relaxed);
                }
                Ok(v)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let status = if is_denied_message(&msg) || msg.contains("disabled") {
                    403
                } else {
                    502
                };
                Err((status, msg))
            }
        }
    }

    pub(in crate::fleet) fn live_worker(&self, id: &str) -> Option<Arc<WorkerHandle>> {
        self.fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
    }

    /// Sends worker/configure to a live managed worker (U3) and applies the returned tags to
    /// the server's selector view. Err carries (http_status, message).
    pub async fn configure_worker(
        &self,
        id: &str,
        params: Value,
    ) -> std::result::Result<Value, (u16, String)> {
        let handle = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        if !handle.info.caps.configure {
            return Err((
                409,
                "worker does not accept panel configuration (start it with --managed and a newer worker)"
                    .to_string(),
            ));
        }
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            handle.rpc.request("worker/configure", params),
        )
        .await
        .map_err(|_| (504, "worker did not answer in time".to_string()))?;
        match res {
            Ok(value) => {
                if let Some(tags) = value.get("tags").and_then(Value::as_array) {
                    let tags: Vec<String> = tags
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect();
                    handle.set_tags(tags);
                }
                let mut caps = handle.caps();
                if let Some(v) = value.get("allow_remote_shell").and_then(Value::as_bool) {
                    caps.shell_pty = v;
                    caps.shell_reattach = v;
                }
                if let Some(v) = value.get("allow_remote_upload").and_then(Value::as_bool) {
                    caps.upload = v;
                }
                if let Some(v) = value.get("allow_remote_control").and_then(Value::as_bool) {
                    caps.control = v;
                }
                if let Some(v) = value.get("max_tasks").and_then(Value::as_u64) {
                    caps.max_tasks = usize::try_from(v).unwrap_or(caps.max_tasks);
                }
                handle.set_caps(caps);
                Ok(value)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let status = if is_denied_message(&msg) || msg.contains("not managed") {
                    403
                } else {
                    502
                };
                Err((status, msg))
            }
        }
    }

    pub(super) async fn worker_cap_rpc<F>(
        &self,
        id: &str,
        method: &str,
        params: Value,
        cap_check: F,
        unsupported_msg: &str,
    ) -> std::result::Result<Value, (u16, String)>
    where
        F: FnOnce(&WorkerCaps) -> bool,
    {
        self.worker_cap_rpc_with_timeout(
            id,
            method,
            params,
            Duration::from_secs(10),
            cap_check,
            unsupported_msg,
        )
        .await
    }

    pub(super) async fn worker_cap_rpc_with_timeout<F>(
        &self,
        id: &str,
        method: &str,
        params: Value,
        timeout: Duration,
        cap_check: F,
        unsupported_msg: &str,
    ) -> std::result::Result<Value, (u16, String)>
    where
        F: FnOnce(&WorkerCaps) -> bool,
    {
        let handle = self
            .fleet
            .workers
            .lock()
            .expect("workers lock poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| (404, format!("worker `{id}` is not online")))?;
        let caps = handle.caps();
        if !cap_check(&caps) {
            return Err((409, unsupported_msg.to_string()));
        }
        let res = tokio::time::timeout(timeout, handle.rpc.request(method, params))
            .await
            .map_err(|_| (504, "worker did not answer in time".to_string()))?;
        match res {
            Ok(v) => Ok(v),
            Err(err) => {
                let msg = format!("{err:#}");
                let status = if is_denied_message(&msg)
                    || msg.contains("disabled")
                    || msg.contains("RPC error -32006:")
                {
                    403
                } else if msg.contains("RPC error -32602:") {
                    400
                } else if msg.contains("RPC error -32003:") || msg.contains("RPC error -32009:") {
                    409
                } else {
                    502
                };
                Err((status, msg))
            }
        }
    }

    pub(super) async fn worker_introspect_rpc(
        &self,
        id: &str,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_cap_rpc(
            id,
            method,
            params,
            |c| c.introspect,
            "worker does not support process/log introspection (old worker version)",
        )
        .await
    }

    /// Lists saved and active ACP sessions on a live worker (`sessions/list`).
    pub async fn worker_sessions(
        &self,
        id: &str,
        limit: Option<usize>,
    ) -> std::result::Result<Value, (u16, String)> {
        let limit = limit
            .unwrap_or(SESSIONS_LIST_MAX)
            .clamp(1, SESSIONS_LIST_MAX);
        self.worker_cap_rpc(
            id,
            "sessions/list",
            json!({ "limit": limit }),
            |c| c.sessions,
            "worker does not support session management (needs --history enabled and a newer worker)",
        )
        .await
    }

    /// Fetches sanitized transcript entries for `session_id` on a live worker (`sessions/history`).
    pub async fn worker_session_history(
        &self,
        id: &str,
        session_id: &str,
        max_bytes: Option<usize>,
    ) -> std::result::Result<Value, (u16, String)> {
        if let Err(err) = validate_session_id(session_id) {
            return Err((400, format!("invalid session id: {err}")));
        }
        self.worker_cap_rpc(
            id,
            "sessions/history",
            json!({
                "session_id": session_id,
                "max_bytes": max_bytes,
            }),
            |c| c.sessions,
            "worker does not support session management (needs --history enabled and a newer worker)",
        )
        .await
    }

    /// Queries a live worker's log ring buffer (`worker/logs`) with a 10 s timeout.
    pub async fn worker_logs(
        &self,
        id: &str,
        since_ts_ms: Option<u64>,
        limit: Option<usize>,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_introspect_rpc(
            id,
            "worker/logs",
            json!({
                "since_ts_ms": since_ts_ms,
                "limit": limit,
            }),
        )
        .await
    }

    /// Lists active tasks, streamed execs, and shells on a live worker (`worker/processes`).
    pub async fn worker_processes(&self, id: &str) -> std::result::Result<Value, (u16, String)> {
        self.worker_introspect_rpc(id, "worker/processes", json!({}))
            .await
    }

    /// Kills/cancels an active prompt task, exec, or shell on a live worker (`worker/kill`).
    pub async fn worker_kill_process(
        &self,
        id: &str,
        kind: &str,
        proc_id: &str,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_introspect_rpc(
            id,
            "worker/kill",
            json!({
                "kind": kind,
                "id": proc_id,
            }),
        )
        .await
    }

    /// Lists a directory inside a live worker's workspace (`files/list`).
    pub async fn worker_file_list(
        &self,
        id: &str,
        path: &str,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_cap_rpc_with_timeout(
            id,
            "files/list",
            json!({ "path": path }),
            Duration::from_secs(30),
            |c| c.files,
            "worker does not support file browsing (old worker version)",
        )
        .await
    }

    /// Stats a path inside a live worker's workspace (`files/stat`).
    pub async fn worker_file_stat(
        &self,
        id: &str,
        path: &str,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_cap_rpc_with_timeout(
            id,
            "files/stat",
            json!({ "path": path }),
            Duration::from_secs(30),
            |c| c.files,
            "worker does not support file browsing (old worker version)",
        )
        .await
    }

    /// Reads one chunk from a regular file on a live worker (`files/read`).
    pub async fn worker_file_read(
        &self,
        id: &str,
        path: &str,
        offset: u64,
        len: usize,
    ) -> std::result::Result<Value, (u16, String)> {
        self.worker_cap_rpc_with_timeout(
            id,
            "files/read",
            json!({ "path": path, "offset": offset, "len": len }),
            Duration::from_secs(30),
            |c| c.files,
            "worker does not support file browsing (old worker version)",
        )
        .await
    }

    /// Uploads one chunk to a file on a live worker (`files/write`).
    pub async fn worker_file_write(
        &self,
        id: &str,
        params: FileWriteParams,
    ) -> std::result::Result<Value, (u16, String)> {
        // An older worker would ignore `subdir` and resolve `path` against its whole root.
        let scoped = params.subdir.is_some();
        let payload = serde_json::to_value(params)
            .map_err(|e| (400, format!("invalid upload params: {e}")))?;
        self.worker_cap_rpc_with_timeout(
            id,
            "files/write",
            payload,
            Duration::from_secs(30),
            move |c| c.upload && (!scoped || c.confined),
            if scoped {
                "worker cannot take a project-scoped upload (needs --allow-remote-upload and the `confined` capability)"
            } else {
                "worker does not allow remote file uploads (start worker with --allow-remote-upload)"
            },
        )
        .await
    }

    /// F26: streams a file from one worker to another in 128 KiB chunks. The bytes only
    /// live in one chunk buffer in server memory; nothing is written to the server disk.
    #[allow(clippy::too_many_arguments)]
    pub async fn copy_worker_file(
        &self,
        src_worker: &str,
        src_path: &str,
        dst_worker: &str,
        dst_path: &str,
        overwrite: bool,
        mkdir: bool,
    ) -> std::result::Result<Value, (u16, String)> {
        if src_worker.trim().is_empty() || dst_worker.trim().is_empty() {
            return Err((
                400,
                "source and destination worker are required".to_string(),
            ));
        }
        if src_path.len() > 4096 || dst_path.len() > 4096 {
            return Err((400, "path exceeds maximum length (4096 bytes)".to_string()));
        }
        if src_worker == dst_worker && src_path == dst_path {
            return Err((400, "source and destination are identical".to_string()));
        }
        let stat = self.worker_file_stat(src_worker, src_path).await?;
        let kind = stat.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "file" {
            return Err((400, "source path is not a regular file".to_string()));
        }
        let size = stat.get("size").and_then(Value::as_u64).unwrap_or(0);
        if size > FILE_UPLOAD_MAX_BYTES {
            return Err((
                413,
                format!("file exceeds maximum copy size of {FILE_UPLOAD_MAX_BYTES} bytes"),
            ));
        }
        let expected_sha = stat
            .get("sha256")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let upload_id = format!("cp-{}", random_hex(8));
        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        let mut offset: u64 = 0;
        loop {
            let chunk = self
                .worker_file_read(src_worker, src_path, offset, FILE_CHUNK_BYTES)
                .await?;
            let b64 = chunk
                .get("b64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    (
                        502,
                        "source worker returned an invalid chunk (missing b64)".to_string(),
                    )
                })?
                .to_string();
            let bytes = b64_decode(&b64)
                .ok_or_else(|| (502, "source worker returned invalid base64".to_string()))?;
            if bytes.len() > FILE_CHUNK_BYTES {
                return Err((502, "source worker returned an oversized chunk".to_string()));
            }
            let eof = chunk.get("eof").and_then(Value::as_bool).unwrap_or(false);
            let chunk_offset = offset;
            offset = offset.saturating_add(bytes.len() as u64);
            if offset > FILE_UPLOAD_MAX_BYTES {
                return Err((
                    413,
                    format!("file exceeds maximum copy size of {FILE_UPLOAD_MAX_BYTES} bytes"),
                ));
            }
            hasher.update(&bytes);
            let actual_sha = if eof {
                Some(digest_hex(&hasher.clone().finish()))
            } else {
                None
            };
            // The destination worker verifies the hash we compute over the relayed bytes
            // and only publishes the .part file after fsync + rename.
            self.worker_file_write(
                dst_worker,
                FileWriteParams {
                    upload_id: upload_id.clone(),
                    path: dst_path.to_string(),
                    offset: chunk_offset,
                    b64,
                    final_chunk: eof,
                    sha256: actual_sha,
                    total_size: eof.then_some(offset),
                    overwrite,
                    mkdir,
                    mode: None,
                    subdir: None,
                },
            )
            .await?;
            if eof {
                break;
            }
            if bytes.is_empty() {
                return Err((
                    502,
                    "source worker returned an empty non-eof chunk".to_string(),
                ));
            }
        }
        if offset != size {
            return Err((
                409,
                format!("source file changed during copy (read {offset} bytes, expected {size})"),
            ));
        }
        let sha256 = digest_hex(&hasher.finish());
        if let Some(expected) = expected_sha
            && !expected.eq_ignore_ascii_case(&sha256)
        {
            return Err((
                409,
                "source file changed during copy (SHA-256 mismatch)".to_string(),
            ));
        }
        Ok(json!({
            "src_worker": src_worker,
            "src_path": src_path,
            "dst_worker": dst_worker,
            "dst_path": dst_path,
            "bytes": offset,
            "sha256": sha256,
        }))
    }

    /// Downloads and sha256-verifies a regular file from a live worker chunk-by-chunk.
    pub async fn download_worker_file(
        &self,
        id: &str,
        path: &str,
    ) -> std::result::Result<(Vec<u8>, String, String), (u16, String)> {
        let stat = self.worker_file_stat(id, path).await?;
        let kind = stat.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "dir" {
            return Err((400, "path is a directory, not a regular file".to_string()));
        }
        if kind != "file" {
            return Err((400, "path is not a regular file".to_string()));
        }
        let stat_size = stat.get("size").and_then(Value::as_u64).ok_or_else(|| {
            (
                502,
                "worker returned invalid file stat (missing size)".to_string(),
            )
        })?;
        if stat_size > FILE_DOWNLOAD_MAX_BYTES {
            return Err((
                413,
                format!("file exceeds maximum download size of {FILE_DOWNLOAD_MAX_BYTES} bytes"),
            ));
        }
        let stat_sha = stat
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                (
                    502,
                    "worker returned invalid file stat (missing sha256)".to_string(),
                )
            })?
            .to_string();
        let stat_path = stat.get("path").and_then(Value::as_str).unwrap_or(path);
        let file_name = std::path::Path::new(stat_path)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("download")
            .to_string();

        let mut out = Vec::with_capacity(usize::try_from(stat_size).unwrap_or(0).min(1024 * 1024));
        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        let mut offset: u64 = 0;
        loop {
            let chunk_val = self
                .worker_file_read(id, path, offset, FILE_CHUNK_BYTES)
                .await?;
            let b64 = chunk_val
                .get("b64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    (
                        502,
                        "worker returned invalid file chunk (missing b64)".to_string(),
                    )
                })?;
            let bytes = b64_decode(b64)
                .ok_or_else(|| (502, "worker returned invalid base64 chunk".to_string()))?;
            if bytes.len() > FILE_CHUNK_BYTES {
                return Err((502, "worker returned oversized file chunk".to_string()));
            }
            if (out.len() as u64).saturating_add(bytes.len() as u64) > FILE_DOWNLOAD_MAX_BYTES {
                return Err((
                    413,
                    format!(
                        "file exceeds maximum download size of {FILE_DOWNLOAD_MAX_BYTES} bytes"
                    ),
                ));
            }
            hasher.update(&bytes);
            out.extend_from_slice(&bytes);
            offset = offset.saturating_add(bytes.len() as u64);
            let eof = chunk_val
                .get("eof")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if eof {
                break;
            }
            if bytes.is_empty() {
                return Err((502, "worker returned empty non-eof chunk".to_string()));
            }
        }

        let actual_sha = digest_hex(&hasher.finish());
        if out.len() as u64 != stat_size || actual_sha != stat_sha {
            return Err((409, "file changed during download".to_string()));
        }
        Ok((out, stat_sha, file_name))
    }
}
