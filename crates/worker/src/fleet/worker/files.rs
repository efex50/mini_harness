use super::*;

impl WorkerRuntime {
    pub(super) fn check_tool_allowed(&self, tool: &str) -> Result<(), (i64, String)> {
        if !effective_allowed_tools(&self.cfg).iter().any(|a| a == tool) {
            return Err((
                ERR_DENIED,
                format!("tool '{tool}' is disabled on this worker"),
            ));
        }
        Ok(())
    }

    pub(super) async fn handle_files_list(&self, req: IncomingRequest) {
        if let Err((code, msg)) = self.check_tool_allowed("ls") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        let params: FileListParams = if req.params.is_null() {
            FileListParams::default()
        } else {
            match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                        .await;
                    return;
                }
            }
        };
        let guard = self.guard.clone();
        let dir = params.path.clone();
        let res =
            tokio::task::spawn_blocking(move || files_list_blocking(&guard, &params.path)).await;
        match res {
            Ok(Ok(mut val)) => {
                self.filter_listing(&dir, &mut val);
                let _ = req.responder.ok(val).await;
            }
            Ok(Err((code, msg))) => {
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("files/list task failed: {err}"))
                    .await;
            }
        }
    }

    pub(super) async fn handle_files_stat(&self, req: IncomingRequest) {
        if let Err((code, msg)) = self.check_tool_allowed("read") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        let params: FileStatParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let guard = self.guard.clone();
        let res =
            tokio::task::spawn_blocking(move || files_stat_blocking(&guard, &params.path)).await;
        match res {
            Ok(Ok((val, log_info))) => {
                if let Some((path, size)) = log_info {
                    wlog!(self, "file stat path={} size={}", path, size);
                }
                let _ = req.responder.ok(val).await;
            }
            Ok(Err((code, msg))) => {
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("files/stat task failed: {err}"))
                    .await;
            }
        }
    }

    pub(super) async fn handle_files_read(&self, req: IncomingRequest) {
        if let Err((code, msg)) = self.check_tool_allowed("read") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        let params: FileReadParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        let guard = self.guard.clone();
        let res = tokio::task::spawn_blocking(move || {
            files_read_blocking(&guard, &params.path, params.offset, params.len)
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
                    .err(ERR_INVALID_PARAMS, format!("files/read task failed: {err}"))
                    .await;
            }
        }
    }

    pub(super) async fn handle_files_write(&self, req: IncomingRequest) {
        if !self.settings_snapshot().allow_remote_upload {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "remote upload is disabled on this worker (start it with --allow-remote-upload)",
                )
                .await;
            return;
        }
        if let Err((code, msg)) = self.check_tool_allowed("edit") {
            let _ = req.responder.err(code, msg).await;
            return;
        }
        if self.permission_mode().await == PermissionMode::Plan {
            let _ = req
                .responder
                .err(
                    ERR_DENIED,
                    "permission denied: remote upload is disabled in plan mode",
                )
                .await;
            return;
        }
        let params: FileWriteParams = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(err) => {
                let _ = req
                    .responder
                    .err(ERR_INVALID_PARAMS, format!("invalid params: {err}"))
                    .await;
                return;
            }
        };
        if let Err(err) = validate_upload_id(&params.upload_id) {
            let _ = req
                .responder
                .err(ERR_INVALID_PARAMS, format!("invalid upload_id: {err}"))
                .await;
            return;
        }

        let upload_id = params.upload_id.clone();
        let mut stale_temps = Vec::new();
        let existing: Option<Box<ActiveUpload>> = {
            let mut uploads = self.active_uploads.lock().await;
            let stale_ids: Vec<String> = uploads
                .iter()
                .filter_map(|(id, slot)| match slot {
                    UploadSlot::Ready(u)
                        if u.last_activity.elapsed()
                            > Duration::from_secs(FILE_UPLOAD_IDLE_SECS) =>
                    {
                        Some(id.clone())
                    }
                    _ => None,
                })
                .collect();
            for id in stale_ids {
                if let Some(UploadSlot::Ready(u)) = uploads.remove(&id) {
                    drop(u.file);
                    stale_temps.push(u.temp_path);
                }
            }

            match uploads.get(&upload_id) {
                Some(UploadSlot::Busy) => {
                    drop(uploads);
                    if !stale_temps.is_empty() {
                        let _ = tokio::task::spawn_blocking(move || {
                            for p in stale_temps {
                                let _ = std::fs::remove_file(p);
                            }
                        })
                        .await;
                    }
                    let _ = req
                        .responder
                        .err(ERR_INVALID_PARAMS, "upload chunk already in progress")
                        .await;
                    return;
                }
                Some(UploadSlot::Ready(_)) => {
                    let Some(UploadSlot::Ready(u)) = uploads.remove(&upload_id) else {
                        unreachable!();
                    };
                    uploads.insert(upload_id.clone(), UploadSlot::Busy);
                    Some(u)
                }
                None => {
                    if params.offset != 0 {
                        drop(uploads);
                        if !stale_temps.is_empty() {
                            let _ = tokio::task::spawn_blocking(move || {
                                for p in stale_temps {
                                    let _ = std::fs::remove_file(p);
                                }
                            })
                            .await;
                        }
                        let _ = req
                            .responder
                            .err(ERR_INVALID_PARAMS, "unexpected offset")
                            .await;
                        return;
                    }
                    if uploads.len() >= FILE_UPLOADS_MAX_CONCURRENT {
                        drop(uploads);
                        if !stale_temps.is_empty() {
                            let _ = tokio::task::spawn_blocking(move || {
                                for p in stale_temps {
                                    let _ = std::fs::remove_file(p);
                                }
                            })
                            .await;
                        }
                        let _ = req
                            .responder
                            .err(ERR_WORKER_BUSY, "too many concurrent uploads")
                            .await;
                        return;
                    }
                    uploads.insert(upload_id.clone(), UploadSlot::Busy);
                    None
                }
            }
        };

        let guard = self.guard.clone();
        let res = tokio::task::spawn_blocking(move || {
            for p in stale_temps {
                let _ = std::fs::remove_file(p);
            }
            let guard = match files_write_guard(&guard, params.subdir.as_deref()) {
                Ok(guard) => guard,
                Err(err) => {
                    if let Some(upload) = existing {
                        let _ = std::fs::remove_file(&upload.temp_path);
                    }
                    return Err(err);
                }
            };
            files_write_blocking(&guard, existing, params)
        })
        .await;

        let mut uploads = self.active_uploads.lock().await;
        uploads.remove(&upload_id);
        match res {
            Ok(Ok(WriteOutcome::Continue(u))) => {
                let next_offset = u.next_offset;
                uploads.insert(upload_id, UploadSlot::Ready(u));
                drop(uploads);
                let _ = req
                    .responder
                    .ok(json!({ "ok": true, "offset": next_offset }))
                    .await;
            }
            Ok(Ok(WriteOutcome::Finished { path, size, sha256 })) => {
                drop(uploads);
                wlog!(self, "file upload path={} size={}", path, size);
                let _ = req
                    .responder
                    .ok(json!({
                        "path": path,
                        "size": size,
                        "sha256": sha256,
                    }))
                    .await;
            }
            Ok(Err((code, msg))) => {
                drop(uploads);
                let _ = req.responder.err(code, msg).await;
            }
            Err(err) => {
                drop(uploads);
                let _ = req
                    .responder
                    .err(
                        ERR_INVALID_PARAMS,
                        format!("files/write task failed: {err}"),
                    )
                    .await;
            }
        }
    }
}

/// The guard of one `files/write`: the worker's, or with `subdir` one rooted at that project
/// directory, so that no path or symlink below it leads outside.
pub(super) fn files_write_guard(
    guard: &WorkspaceGuard,
    subdir: Option<&str>,
) -> Result<WorkspaceGuard, (i64, String)> {
    let Some(rel) = subdir else {
        return Ok(guard.clone());
    };
    scope::resolve_subdir(guard, rel)
        .and_then(|dir| guard.confined_child(&dir))
        .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid subdir: {e:#}")))
}

pub(super) fn format_guard_path(guard: &WorkspaceGuard, abs: &Path) -> String {
    match abs.strip_prefix(guard.root()) {
        Ok(rel) if rel.as_os_str().is_empty() => String::new(),
        Ok(rel) => rel
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => abs.to_string_lossy().into_owned(),
    }
}

pub(super) fn mtime_secs_from_meta(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn files_list_blocking(
    guard: &WorkspaceGuard,
    raw_path: &str,
) -> Result<Value, (i64, String)> {
    let raw = if raw_path.trim().is_empty() {
        "."
    } else {
        raw_path
    };
    let dir_path = guard
        .resolve_existing(raw)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
    let dir_meta = std::fs::symlink_metadata(&dir_path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to stat directory: {e}")))?;
    if !dir_meta.is_dir() {
        return Err((ERR_INVALID_PARAMS, format!("not a directory: {raw}")));
    }
    let rd = std::fs::read_dir(&dir_path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to read directory: {e}")))?;

    #[derive(serde::Serialize)]
    struct Entry {
        name: String,
        kind: &'static str,
        size: u64,
        mtime_secs: u64,
    }

    let mut entries = Vec::new();
    for item in rd {
        let Ok(item) = item else {
            continue;
        };
        let name = item.file_name().to_string_lossy().into_owned();
        let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
            continue;
        };
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            "symlink"
        } else if ft.is_dir() {
            "dir"
        } else if ft.is_file() {
            "file"
        } else {
            "other"
        };
        let size = if ft.is_file() { meta.len() } else { 0 };
        entries.push(Entry {
            name,
            kind,
            size,
            mtime_secs: mtime_secs_from_meta(&meta),
        });
    }
    entries.sort_by(|a, b| {
        (a.kind != "dir")
            .cmp(&(b.kind != "dir"))
            .then_with(|| a.name.cmp(&b.name))
    });
    let truncated = entries.len() > FILE_LIST_MAX_ENTRIES;
    if truncated {
        entries.truncate(FILE_LIST_MAX_ENTRIES);
    }
    Ok(json!({
        "path": format_guard_path(guard, &dir_path),
        "entries": entries,
        "truncated": truncated,
    }))
}

#[allow(clippy::type_complexity)]
pub(super) fn files_stat_blocking(
    guard: &WorkspaceGuard,
    raw_path: &str,
) -> Result<(Value, Option<(String, u64)>), (i64, String)> {
    let resolved = guard
        .resolve_existing(raw_path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
    let meta = std::fs::metadata(&resolved)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to stat path: {e}")))?;
    let rel_path = format_guard_path(guard, &resolved);
    if meta.is_dir() {
        return Ok((json!({ "path": rel_path, "kind": "dir" }), None));
    }
    if !meta.is_file() {
        return Err((ERR_INVALID_PARAMS, "not a regular file".to_string()));
    }
    let size = meta.len();
    if size > FILE_DOWNLOAD_MAX_BYTES {
        return Err((ERR_INVALID_PARAMS, "file too large".to_string()));
    }
    let mtime_secs = mtime_secs_from_meta(&meta);

    let mut file = std::fs::File::open(&resolved)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to open file: {e}")))?;
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    let mut hashed_bytes: u64 = 0;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hashed_bytes = hashed_bytes.saturating_add(n as u64);
                if hashed_bytes > FILE_DOWNLOAD_MAX_BYTES {
                    return Err((ERR_INVALID_PARAMS, "file too large".to_string()));
                }
                hasher.update(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err((ERR_INVALID_PARAMS, format!("failed to read file: {e}"))),
        }
    }
    let sha256 = digest_hex(&hasher.finish());
    Ok((
        json!({
            "path": rel_path,
            "kind": "file",
            "size": hashed_bytes,
            "mtime_secs": mtime_secs,
            "sha256": sha256,
        }),
        Some((rel_path, hashed_bytes)),
    ))
}

pub(super) fn files_read_blocking(
    guard: &WorkspaceGuard,
    raw_path: &str,
    offset: u64,
    len: usize,
) -> Result<Value, (i64, String)> {
    let len = len.clamp(1, FILE_CHUNK_BYTES);
    let resolved = guard
        .resolve_existing(raw_path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
    guard
        .check_not_secret(&resolved, raw_path)
        .map_err(|e| (ERR_DENIED, format!("{e:#}")))?;
    let meta = std::fs::metadata(&resolved)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to stat file: {e}")))?;
    if !meta.is_file() {
        return Err((ERR_INVALID_PARAMS, "not a regular file".to_string()));
    }
    let size = meta.len();
    if size > FILE_DOWNLOAD_MAX_BYTES {
        return Err((ERR_INVALID_PARAMS, "file too large".to_string()));
    }
    let mut buf = Vec::new();
    if offset < size {
        let mut file = std::fs::File::open(&resolved)
            .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to open file: {e}")))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| (ERR_INVALID_PARAMS, format!("failed to seek file: {e}")))?;
        buf.resize(len, 0);
        let mut filled = 0;
        while filled < len {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err((ERR_INVALID_PARAMS, format!("failed to read file: {e}"))),
            }
        }
        buf.truncate(filled);
    }
    let eof = offset.saturating_add(buf.len() as u64) >= size;
    Ok(json!({
        "b64": b64_encode(&buf),
        "offset": offset,
        "len": buf.len(),
        "eof": eof,
        "size": size,
    }))
}

pub(super) enum WriteOutcome {
    Continue(Box<ActiveUpload>),
    Finished {
        path: String,
        size: u64,
        sha256: String,
    },
}

pub(super) fn files_write_blocking(
    guard: &WorkspaceGuard,
    existing: Option<Box<ActiveUpload>>,
    params: FileWriteParams,
) -> Result<WriteOutcome, (i64, String)> {
    let mut temp_to_delete: Option<PathBuf> = existing.as_ref().map(|u| u.temp_path.clone());
    let mut existing_holder = existing;
    let res = files_write_inner(guard, &mut existing_holder, &mut temp_to_delete, params);
    if res.is_err() {
        drop(existing_holder);
        if let Some(tmp) = temp_to_delete {
            let _ = std::fs::remove_file(tmp);
        }
    }
    res
}

pub(super) fn file_permission_mode(metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

pub(super) fn files_write_inner(
    guard: &WorkspaceGuard,
    existing_holder: &mut Option<Box<ActiveUpload>>,
    temp_to_delete: &mut Option<PathBuf>,
    params: FileWriteParams,
) -> Result<WriteOutcome, (i64, String)> {
    let chunk = b64_decode(&params.b64)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "invalid base64 payload".to_string()))?;
    if chunk.len() > FILE_CHUNK_BYTES {
        return Err((
            ERR_INVALID_PARAMS,
            format!("chunk exceeds maximum size of {FILE_CHUNK_BYTES} bytes"),
        ));
    }
    if let Some(ts) = params.total_size
        && ts > FILE_UPLOAD_MAX_BYTES
    {
        return Err((
            ERR_INVALID_PARAMS,
            format!("file exceeds maximum upload size of {FILE_UPLOAD_MAX_BYTES} bytes"),
        ));
    }
    if params.path.ends_with('/') || params.path.ends_with('\\') {
        return Err((ERR_INVALID_PARAMS, "target is a directory".to_string()));
    }

    let raw_path = if Path::new(&params.path).is_absolute() {
        PathBuf::from(&params.path)
    } else {
        guard.root().join(&params.path)
    };
    if let Ok(m) = std::fs::symlink_metadata(&raw_path) {
        if m.file_type().is_symlink() {
            return Err((ERR_INVALID_PARAMS, "target is a symlink".to_string()));
        }
        if m.is_dir() {
            return Err((ERR_INVALID_PARAMS, "target is a directory".to_string()));
        }
    }

    let target = guard
        .resolve_for_write(&params.path)
        .map_err(|e| (ERR_INVALID_PARAMS, format!("{e:#}")))?;
    let Some(parent) = target.parent() else {
        return Err((
            ERR_INVALID_PARAMS,
            "target has no parent directory".to_string(),
        ));
    };
    let Some(file_name) = target.file_name().and_then(|n| n.to_str()) else {
        return Err((ERR_INVALID_PARAMS, "invalid target file name".to_string()));
    };
    match std::fs::symlink_metadata(parent) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return Err((
                ERR_INVALID_PARAMS,
                "parent path is not a directory".to_string(),
            ));
        }
        Err(_) if params.mkdir => {
            std::fs::create_dir_all(parent).map_err(|e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("failed to create parent directories: {e}"),
                )
            })?;
        }
        Err(_) => {
            return Err((
                ERR_INVALID_PARAMS,
                "parent directory does not exist".to_string(),
            ));
        }
    }

    let effective_overwrite = existing_holder
        .as_ref()
        .map_or(params.overwrite, |u| u.overwrite);
    let existing_mode = match std::fs::symlink_metadata(&target) {
        Ok(m) => {
            if m.file_type().is_symlink() {
                return Err((ERR_INVALID_PARAMS, "target is a symlink".to_string()));
            }
            if m.is_dir() {
                return Err((ERR_INVALID_PARAMS, "target is a directory".to_string()));
            }
            if !m.is_file() {
                return Err((
                    ERR_INVALID_PARAMS,
                    "target is not a regular file".to_string(),
                ));
            }
            if !effective_overwrite {
                return Err((
                    ERR_TARGET_EXISTS,
                    "target exists (use --overwrite to replace)".to_string(),
                ));
            }
            file_permission_mode(&m)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err((ERR_INVALID_PARAMS, format!("failed to inspect target: {e}")));
        }
    };

    let mut upload = match existing_holder.take() {
        Some(u) => {
            if u.target != target {
                *existing_holder = Some(u);
                return Err((
                    ERR_INVALID_PARAMS,
                    "upload path does not match initial chunk".to_string(),
                ));
            }
            if params.offset != u.next_offset {
                *existing_holder = Some(u);
                return Err((ERR_INVALID_PARAMS, "unexpected offset".to_string()));
            }
            u
        }
        None => {
            if params.offset != 0 {
                return Err((ERR_INVALID_PARAMS, "unexpected offset".to_string()));
            }
            let temp_name = format!(".{file_name}.mh-upload-{}", params.upload_id);
            let temp_path = parent.join(temp_name);
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let file = opts.open(&temp_path).map_err(|e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("failed to create upload temp file: {e}"),
                )
            })?;
            *temp_to_delete = Some(temp_path.clone());
            Box::new(ActiveUpload {
                target: target.clone(),
                temp_path,
                file,
                next_offset: 0,
                bytes: 0,
                hasher: ring::digest::Context::new(&ring::digest::SHA256),
                overwrite: params.overwrite,
                mode: params
                    .mode
                    .map(|mode| mode & 0o7777)
                    .or(existing_mode)
                    .unwrap_or(0o600),
                last_activity: Instant::now(),
            })
        }
    };

    let Some(new_bytes) = upload.bytes.checked_add(chunk.len() as u64) else {
        *existing_holder = Some(upload);
        return Err((
            ERR_INVALID_PARAMS,
            "file exceeds maximum upload size".to_string(),
        ));
    };
    if new_bytes > FILE_UPLOAD_MAX_BYTES {
        *existing_holder = Some(upload);
        return Err((
            ERR_INVALID_PARAMS,
            format!("file exceeds maximum upload size of {FILE_UPLOAD_MAX_BYTES} bytes"),
        ));
    }

    if let Err(e) = upload.file.write_all(&chunk) {
        *existing_holder = Some(upload);
        return Err((
            ERR_INVALID_PARAMS,
            format!("failed to write upload chunk: {e}"),
        ));
    }
    upload.hasher.update(&chunk);
    upload.bytes = new_bytes;
    upload.next_offset = new_bytes;
    upload.last_activity = Instant::now();

    if !params.final_chunk {
        return Ok(WriteOutcome::Continue(upload));
    }

    if let Some(ts) = params.total_size
        && ts != upload.bytes
    {
        *existing_holder = Some(upload);
        return Err((ERR_INVALID_PARAMS, "size mismatch".to_string()));
    }

    let Some(ref expected_sha) = params.sha256 else {
        *existing_holder = Some(upload);
        return Err((ERR_INVALID_PARAMS, "checksum mismatch".to_string()));
    };
    let total_bytes = upload.bytes;
    let overwrite = upload.overwrite;
    let mode = upload.mode;
    let temp_path = upload.temp_path.clone();
    let actual_sha = digest_hex(&upload.hasher.finish());
    if expected_sha != &actual_sha {
        drop(upload.file);
        return Err((ERR_INVALID_PARAMS, "checksum mismatch".to_string()));
    }

    if let Err(e) = upload.file.sync_all() {
        drop(upload.file);
        return Err((
            ERR_INVALID_PARAMS,
            format!("failed to sync upload file: {e}"),
        ));
    }
    drop(upload.file);

    match std::fs::symlink_metadata(&target) {
        Ok(m) => {
            if !overwrite {
                return Err((
                    ERR_TARGET_EXISTS,
                    "target exists (use --overwrite to replace)".to_string(),
                ));
            }
            if m.file_type().is_symlink() {
                return Err((ERR_INVALID_PARAMS, "target is a symlink".to_string()));
            }
            if m.is_dir() {
                return Err((ERR_INVALID_PARAMS, "target is a directory".to_string()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err((
                ERR_INVALID_PARAMS,
                format!("failed to inspect target before rename: {e}"),
            ));
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(mode))
        {
            return Err((
                ERR_INVALID_PARAMS,
                format!("failed to apply file mode: {e}"),
            ));
        }
    }

    if let Err(e) = std::fs::rename(&temp_path, &target) {
        return Err((
            ERR_INVALID_PARAMS,
            format!("failed to finalize uploaded file: {e}"),
        ));
    }
    *temp_to_delete = None;

    Ok(WriteOutcome::Finished {
        path: format_guard_path(guard, &target),
        size: total_bytes,
        sha256: actual_sha,
    })
}

#[cfg(test)]
mod secret_file_tests {
    use super::*;

    #[test]
    fn files_read_blocking_refuses_secret_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(ws.join(".env"), "TG_BOT_TOKEN=secret").unwrap();
        std::fs::write(ws.join("ok.txt"), "hello").unwrap();

        let guard = WorkspaceGuard::new(ws, false).unwrap();
        let (code, msg) = files_read_blocking(&guard, ".env", 0, 1024).unwrap_err();
        assert_eq!(code, ERR_DENIED);
        assert!(msg.contains("secret file"), "{msg}");

        let ok = files_read_blocking(&guard, "ok.txt", 0, 1024).unwrap();
        assert_eq!(ok["size"], 5);
    }
}
