use super::*;

/// Parses an octal mode argument such as `0644` or `644` (also accepts `0o644`).
pub fn parse_octal_mode(raw: &str) -> std::result::Result<u32, String> {
    let trimmed = raw.trim();
    let digits = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
        .unwrap_or(trimmed);
    // Accept the conventional leading zero without counting it against the four
    // octal digits of the maximum mode 07777.
    let digits = digits
        .strip_prefix('0')
        .filter(|rest| !rest.is_empty())
        .unwrap_or(digits);
    if digits.is_empty() || digits.len() > 4 || !digits.bytes().all(|b| (b'0'..=b'7').contains(&b))
    {
        return Err(format!("`{raw}` is not a valid octal mode (example: 0644)"));
    }
    let mode = u32::from_str_radix(digits, 8)
        .map_err(|_| format!("`{raw}` is not a valid octal mode (example: 0644)"))?;
    if mode > 0o7777 {
        return Err(format!("`{raw}` exceeds the maximum mode 07777"));
    }
    Ok(mode)
}

/// Splits `<worker>:<path>` (the path may itself contain `:`; the worker id may not).
pub fn parse_worker_path(spec: &str) -> Result<(String, String)> {
    let (worker, path) = spec
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("expected `<worker>:<path>`, got `{spec}`"))?;
    if worker.trim().is_empty() {
        bail!("missing worker id in `{spec}` (expected `<worker>:<path>`)");
    }
    Ok((worker.trim().to_string(), path.to_string()))
}

pub(super) fn sha256_hex(data: &[u8]) -> String {
    digest_hex(&ring::digest::digest(&ring::digest::SHA256, data))
}

pub(super) fn fmt_progress(label: &str, done: u64, total: u64) {
    let pct = (done * 100).checked_div(total).unwrap_or(100);
    eprint!("\r{label}: {done}/{total} bytes ({pct}%)");
    let _ = io::stderr().flush();
}

/// `fleet ls <worker> [path]`.
pub async fn run_fleet_ls(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    worker: String,
    path: Option<String>,
    json_out: bool,
) -> i32 {
    let (rpc, _n, _i) = match connect_ctl(server, token, tls.as_ref()).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err:#}");
            return EXIT_CTL_ERR;
        }
    };
    let res = match rpc
        .request(
            "fleet/files_list",
            json!({ "worker": worker, "path": path.unwrap_or_default() }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            eprintln!("fleet/files_list failed: {err:#}");
            return map_rpc_error_to_exit(&err);
        }
    };
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string())
        );
        return EXIT_OK;
    }
    for e in res
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let kind = e.get("kind").and_then(Value::as_str).unwrap_or("?");
        let name = e.get("name").and_then(Value::as_str).unwrap_or("?");
        let size = e.get("size").and_then(Value::as_u64).unwrap_or(0);
        let marker = match kind {
            "dir" => "d",
            "symlink" => "l",
            "file" => "-",
            _ => "?",
        };
        let suffix = if kind == "dir" { "/" } else { "" };
        if let Err(err) = std::io::Write::write_fmt(
            &mut std::io::stdout().lock(),
            format_args!("{marker} {size:>12}  {name}{suffix}\n"),
        ) {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                return EXIT_OK;
            }
            eprintln!("stdout write error: {err}");
            return EXIT_CTL_ERR;
        }
    }
    if res
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        eprintln!("(listing truncated)");
    }
    EXIT_OK
}

/// fleet cp <src_worker>:<src_path> <dst_worker>:<dst_path> (F26).
/// The server relays 128 KiB chunks directly between workers; no local disk is used.
pub async fn run_fleet_cp(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    src: String,
    dst: String,
    overwrite: bool,
    mkdir: bool,
) -> i32 {
    let parse_err = |err: anyhow::Error| {
        eprintln!("error: {err:#}");
        EXIT_CTL_ERR
    };
    let (src_worker, src_path) = match parse_worker_path(&src) {
        Ok(v) => v,
        Err(err) => return parse_err(err.context("invalid source (expected <worker>:<path>)")),
    };
    let (dst_worker, dst_path) = match parse_worker_path(&dst) {
        Ok(v) => v,
        Err(err) => {
            return parse_err(err.context("invalid destination (expected <worker>:<path>)"));
        }
    };
    let (rpc, _n, _i) = match connect_ctl(server, token, tls.as_ref()).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err:#}");
            return EXIT_CTL_ERR;
        }
    };
    let res = match rpc
        .request(
            "fleet/files_copy",
            json!({
                "src_worker": src_worker,
                "src_path": src_path,
                "dst_worker": dst_worker,
                "dst_path": dst_path,
                "overwrite": overwrite,
                "mkdir": mkdir,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            eprintln!("fleet/files_copy failed: {err:#}");
            return map_rpc_error_to_exit(&err);
        }
    };
    let bytes = res.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let sha = res.get("sha256").and_then(Value::as_str).unwrap_or("");
    eprintln!(
        "copied {src_worker}:{src_path} -> {dst_worker}:{dst_path} ({bytes} bytes, sha256 {sha})"
    );
    EXIT_OK
}

/// Removes the temp file on drop unless disarmed.
pub(super) struct TempGuard(pub(super) Option<std::path::PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// `fleet pull <worker>:<remote> [local]`: chunked download, SHA-256 + size verified,
/// written to a temp file next to the destination and renamed into place.
pub async fn run_fleet_pull(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    remote: String,
    local: Option<std::path::PathBuf>,
    force: bool,
) -> i32 {
    match pull_inner(server, token, tls, &remote, local, force).await {
        Ok(()) => EXIT_OK,
        Err((code, err)) => {
            eprintln!("error: {err:#}");
            code
        }
    }
}

pub(super) async fn pull_inner(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    remote: &str,
    local: Option<std::path::PathBuf>,
    force: bool,
) -> std::result::Result<(), (i32, anyhow::Error)> {
    let ctl_err = |e: anyhow::Error| (EXIT_CTL_ERR, e);
    let (worker, rpath) = parse_worker_path(remote).map_err(ctl_err)?;
    let base = std::path::Path::new(rpath.trim_end_matches('/'))
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "..")
        .map(ToString::to_string);
    let mut dest = match local {
        Some(p) => p,
        None => std::path::PathBuf::from(base.clone().ok_or_else(|| {
            ctl_err(anyhow::anyhow!(
                "cannot derive a local file name from `{rpath}`; pass <local_path>"
            ))
        })?),
    };
    if dest.is_dir() {
        let b = base.ok_or_else(|| ctl_err(anyhow::anyhow!("cannot derive a local file name")))?;
        dest = dest.join(b);
    }
    if dest.exists() && !force {
        return Err((
            EXIT_FAILED,
            anyhow::anyhow!(
                "local file `{}` already exists (use --force to overwrite)",
                dest.display()
            ),
        ));
    }
    let (rpc, _n, _i) = connect_ctl(server, token, tls.as_ref())
        .await
        .map_err(ctl_err)?;
    let rpc_err = |what: &str, e: anyhow::Error| {
        let code = map_rpc_error_to_exit(&e);
        (code, e.context(what.to_string()))
    };
    let stat = rpc
        .request(
            "fleet/files_stat",
            json!({ "worker": worker, "path": rpath }),
        )
        .await
        .map_err(|e| rpc_err("fleet/files_stat failed", e))?;
    if stat.get("kind").and_then(Value::as_str) != Some("file") {
        return Err((
            EXIT_FAILED,
            anyhow::anyhow!("remote path is not a regular file"),
        ));
    }
    let size = stat.get("size").and_then(Value::as_u64).unwrap_or(0);
    let want_sha = stat
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if want_sha.is_empty() {
        return Err((
            EXIT_FAILED,
            anyhow::anyhow!("worker returned no sha256 for the file"),
        ));
    }
    if size > FILE_DOWNLOAD_MAX_BYTES {
        return Err((
            EXIT_FAILED,
            anyhow::anyhow!(
                "file exceeds maximum download size of {FILE_DOWNLOAD_MAX_BYTES} bytes"
            ),
        ));
    }

    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(
            || std::path::PathBuf::from("."),
            std::path::Path::to_path_buf,
        );
    let fname = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download");
    let tmp = parent.join(format!(".{fname}.mh-pull-{}", random_hex(4)));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("cannot create temp file in `{}`", parent.display()))
        .map_err(|e| (EXIT_FAILED, e))?;
    let mut guard = TempGuard(Some(tmp.clone()));
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut offset: u64 = 0;
    loop {
        let chunk = rpc
            .request(
                "fleet/files_read",
                json!({ "worker": worker, "path": rpath, "offset": offset, "len": FILE_CHUNK_BYTES }),
            )
            .await
            .map_err(|e| rpc_err("fleet/files_read failed", e))?;
        let bytes = chunk
            .get("b64")
            .and_then(Value::as_str)
            .and_then(b64_decode)
            .ok_or_else(|| (EXIT_FAILED, anyhow::anyhow!("invalid chunk from server")))?;
        if bytes.len() > FILE_CHUNK_BYTES
            || offset.saturating_add(bytes.len() as u64) > FILE_DOWNLOAD_MAX_BYTES
        {
            return Err((EXIT_FAILED, anyhow::anyhow!("oversized chunk from worker")));
        }
        file.write_all(&bytes)
            .context("failed to write local file")
            .map_err(|e| (EXIT_FAILED, e))?;
        hasher.update(&bytes);
        offset += bytes.len() as u64;
        fmt_progress("pull", offset, size);
        if chunk.get("eof").and_then(Value::as_bool).unwrap_or(false) {
            break;
        }
        if bytes.is_empty() {
            return Err((EXIT_FAILED, anyhow::anyhow!("empty non-eof chunk")));
        }
    }
    eprintln!();
    file.flush().map_err(|e| (EXIT_FAILED, e.into()))?;
    drop(file);
    let got_sha = digest_hex(&hasher.finish());
    if offset != size || got_sha != want_sha {
        return Err((
            EXIT_FAILED,
            anyhow::anyhow!(
                "verification failed (got {offset} bytes sha256 {got_sha}; expected {size} bytes sha256 {want_sha}); the file may have changed during transfer"
            ),
        ));
    }
    if dest.exists() && !force {
        return Err((
            EXIT_FAILED,
            anyhow::anyhow!("local file `{}` appeared during transfer", dest.display()),
        ));
    }
    std::fs::rename(&tmp, &dest)
        .with_context(|| format!("failed to move into place at `{}`", dest.display()))
        .map_err(|e| (EXIT_FAILED, e))?;
    guard.0 = None;
    eprintln!(
        "pulled {worker}:{rpath} -> {} ({size} bytes, sha256 {got_sha})",
        dest.display()
    );
    Ok(())
}

/// `fleet push <local> <worker>:<remote> [--overwrite]`: chunked upload with the SHA-256
/// and total size sent on the final chunk.
#[allow(clippy::too_many_arguments)]
pub async fn run_fleet_push(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    local: std::path::PathBuf,
    remote: String,
    overwrite: bool,
    mkdir: bool,
    mode: Option<u32>,
) -> i32 {
    match push_inner(server, token, tls, &local, &remote, overwrite, mkdir, mode).await {
        Ok(()) => EXIT_OK,
        Err((code, err)) => {
            eprintln!("error: {err:#}");
            code
        }
    }
}

pub(super) async fn push_inner(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    local: &std::path::Path,
    remote: &str,
    overwrite: bool,
    mkdir: bool,
    mode: Option<u32>,
) -> std::result::Result<(), (i32, anyhow::Error)> {
    let ctl_err = |e: anyhow::Error| (EXIT_CTL_ERR, e);
    let (worker, mut rpath) = parse_worker_path(remote).map_err(ctl_err)?;
    let meta = std::fs::metadata(local)
        .with_context(|| format!("cannot read `{}`", local.display()))
        .map_err(ctl_err)?;
    if !meta.is_file() {
        return Err(ctl_err(anyhow::anyhow!(
            "`{}` is not a regular file",
            local.display()
        )));
    }
    if meta.len() > FILE_UPLOAD_MAX_BYTES {
        return Err(ctl_err(anyhow::anyhow!(
            "file exceeds maximum upload size of {FILE_UPLOAD_MAX_BYTES} bytes"
        )));
    }
    if rpath.is_empty() || rpath.ends_with('/') {
        let name = local
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| ctl_err(anyhow::anyhow!("cannot derive a remote file name")))?;
        rpath.push_str(name);
    }
    let data = {
        use std::io::Read;
        let mut buf = Vec::new();
        std::fs::File::open(local)
            .and_then(|f| f.take(FILE_UPLOAD_MAX_BYTES + 1).read_to_end(&mut buf))
            .with_context(|| format!("failed to read `{}`", local.display()))
            .map_err(ctl_err)?;
        buf
    };
    if data.len() as u64 > FILE_UPLOAD_MAX_BYTES {
        return Err(ctl_err(anyhow::anyhow!(
            "file exceeds maximum upload size of {FILE_UPLOAD_MAX_BYTES} bytes"
        )));
    }
    let total = data.len() as u64;
    let sha = sha256_hex(&data);
    let (rpc, _n, _i) = connect_ctl(server, token, tls.as_ref())
        .await
        .map_err(ctl_err)?;
    let upload_id = format!("cli-{}", random_hex(8));
    let mut offset: u64 = 0;
    let mut chunks: Vec<&[u8]> = data.chunks(FILE_CHUNK_BYTES).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    let last = chunks.len() - 1;
    let mut result = Value::Null;
    for (i, chunk) in chunks.into_iter().enumerate() {
        let fin = i == last;
        let mut params = json!({
            "worker": worker,
            "upload_id": upload_id,
            "path": rpath,
            "offset": offset,
            "b64": b64_encode(chunk),
            "overwrite": overwrite,
            "mkdir": mkdir,
            "mode": mode,
            "final_chunk": fin,
        });
        if fin && let Some(obj) = params.as_object_mut() {
            obj.insert("sha256".into(), json!(sha));
            obj.insert("total_size".into(), json!(total));
        }
        result = rpc
            .request("fleet/files_write", params)
            .await
            .map_err(|e| {
                let code = map_rpc_error_to_exit(&e);
                if extract_rpc_error_code(&e) == Some(ERR_TARGET_EXISTS) {
                    let e = e.context(format!(
                        "remote target `{rpath}` already exists (use --overwrite to replace it)"
                    ));
                    return (code, e.context("fleet/files_write failed"));
                }
                (code, e.context("fleet/files_write failed"))
            })?;
        offset += chunk.len() as u64;
        fmt_progress("push", offset, total);
    }
    eprintln!();
    let remote_sha = result.get("sha256").and_then(Value::as_str).unwrap_or("");
    if remote_sha != sha {
        return Err((
            EXIT_FAILED,
            anyhow::anyhow!("worker reported sha256 `{remote_sha}`, expected `{sha}`"),
        ));
    }
    eprintln!(
        "pushed {} -> {worker}:{} ({total} bytes, sha256 {sha})",
        local.display(),
        result.get("path").and_then(Value::as_str).unwrap_or(&rpath)
    );
    Ok(())
}
