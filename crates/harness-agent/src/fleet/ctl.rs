use std::collections::HashMap;
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::fleet::health::WorkerHealth;
use crate::fleet::hints::with_hint;
use crate::fleet::proto::{
    AdvisorPolicy, CtlHello, ERR_ACP_CAPACITY, ERR_DENIED, ERR_INVALID_PARAMS,
    ERR_METHOD_NOT_FOUND, ERR_NO_WORKERS, ERR_TARGET_EXISTS, ERR_TIMEOUT, ERR_WORKER_BUSY,
    ERR_WORKER_DISCONNECTED, FILE_CHUNK_BYTES, FILE_DOWNLOAD_MAX_BYTES, FILE_UPLOAD_MAX_BYTES,
    FLEET_PROTO_VERSION, Selector, TUNNEL_CHUNK_BYTES, TUNNEL_CLOSE, TUNNEL_CREDIT,
    TUNNEL_CREDIT_WINDOW, TUNNEL_DATA, TUNNEL_MAX_PER_WORKER, TUNNEL_OPEN, Welcome, WorkerView,
    b64_decode, b64_encode, decode_tunnel_chunk, digest_hex, random_hex, read_line_capped,
};
use crate::rpc::{IncomingNotification, RpcClient};
use crate::tls::TlsClientOptions;

#[derive(Debug, Clone)]
pub struct FleetClientTarget {
    pub server: String,
    pub token: Option<String>,
    pub tls: Option<TlsClientOptions>,
}

#[derive(Debug, Clone)]
pub struct FleetListSnapshot {
    pub workers: Vec<WorkerView>,
    pub acp_active: usize,
    pub acp_max: usize,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_bool(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Normalizes a fleet server address (`host[:port]` or `[ipv6][:port]`), defaulting to `127.0.0.1:7878` and port `7878`.
pub fn normalize_fleet_server_addr(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "127.0.0.1:7878".to_string();
    }
    if trimmed.starts_with('[') {
        if trimmed.contains("]:") {
            return trimmed.to_string();
        }
        return format!("{trimmed}:7878");
    }
    if trimmed.matches(':').count() > 1 {
        return format!("[{trimmed}]:7878");
    }
    if trimmed.contains(':') {
        trimmed.to_string()
    } else {
        format!("{trimmed}:7878")
    }
}

/// Builds client TLS options from `MINI_HARNESS_TLS*` environment variables when enabled.
pub fn tls_options_from_env() -> Option<TlsClientOptions> {
    let opts = TlsClientOptions {
        enabled: env_bool("MINI_HARNESS_TLS"),
        ca_cert: env_nonempty("MINI_HARNESS_TLS_CA").map(std::path::PathBuf::from),
        server_name: env_nonempty("MINI_HARNESS_TLS_SERVER_NAME"),
        insecure_skip_verify: env_bool("MINI_HARNESS_TLS_INSECURE"),
    };
    if opts.is_enabled() { Some(opts) } else { None }
}

/// Resolves fleet connection target from explicit overrides, environment variables, and defaults.
pub fn resolve_fleet_client_target(
    explicit_server: Option<&str>,
    explicit_token: Option<&str>,
    explicit_tls: Option<TlsClientOptions>,
) -> FleetClientTarget {
    let raw_server = explicit_server
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| env_nonempty("MINI_HARNESS_SERVER"))
        .unwrap_or_else(|| "127.0.0.1:7878".to_string());

    let token = explicit_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| env_nonempty("MINI_HARNESS_CTL_TOKEN"))
        .or_else(|| env_nonempty("MINI_HARNESS_TOKEN"));

    let tls = explicit_tls.or_else(tls_options_from_env);

    FleetClientTarget {
        server: normalize_fleet_server_addr(&raw_server),
        token,
        tls,
    }
}

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_CTL_ERR: i32 = 2;
pub const EXIT_NO_TARGETS: i32 = 3;
pub const EXIT_TIMEOUT: i32 = 124;
pub const EXIT_INTERRUPTED: i32 = 130;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WELCOME_MAX_BYTES: usize = 64 * 1024;
const RPC_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Block,
    Prefix,
    Json,
}

fn exit_severity(code: i32) -> u8 {
    match code {
        EXIT_CTL_ERR => 5,
        EXIT_INTERRUPTED => 4,
        EXIT_NO_TARGETS => 3,
        EXIT_TIMEOUT => 2,
        EXIT_FAILED => 1,
        EXIT_OK => 0,
        _ => 1,
    }
}

/// Combines two fleet exit codes by keeping the higher-severity one
/// (`2 > 130 > 3 > 124 > 1 > 0`).
pub fn combine_exit_codes(a: i32, b: i32) -> i32 {
    if exit_severity(b) > exit_severity(a) {
        b
    } else {
        a
    }
}

/// Parses a duration argument like `"30s"`, `"5m"`, `"500ms"`, `"2h"`, or plain integer seconds `"30"`.
pub fn parse_duration_arg(s: &str) -> Result<Duration> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        bail!("duration cannot be empty");
    }

    if let Some(raw) = trimmed.strip_suffix("ms") {
        let ms: u64 = raw
            .trim()
            .parse()
            .with_context(|| format!("invalid millisecond duration `{s}`"))?;
        return Ok(Duration::from_millis(ms));
    }
    if let Some(raw) = trimmed.strip_suffix('s') {
        let secs: u64 = raw
            .trim()
            .parse()
            .with_context(|| format!("invalid second duration `{s}`"))?;
        return Ok(Duration::from_secs(secs));
    }
    if let Some(raw) = trimmed.strip_suffix('m') {
        let mins: u64 = raw
            .trim()
            .parse()
            .with_context(|| format!("invalid minute duration `{s}`"))?;
        let secs = mins
            .checked_mul(60)
            .ok_or_else(|| anyhow::anyhow!("duration `{s}` overflows u64 seconds"))?;
        return Ok(Duration::from_secs(secs));
    }
    if let Some(raw) = trimmed.strip_suffix('h') {
        let hours: u64 = raw
            .trim()
            .parse()
            .with_context(|| format!("invalid hour duration `{s}`"))?;
        let secs = hours
            .checked_mul(3600)
            .ok_or_else(|| anyhow::anyhow!("duration `{s}` overflows u64 seconds"))?;
        return Ok(Duration::from_secs(secs));
    }

    let secs: u64 = trimmed.parse().with_context(|| {
        format!("invalid duration `{s}` (expected e.g. 30s, 5m, 500ms, 2h, or 30)")
    })?;
    Ok(Duration::from_secs(secs))
}

/// Connects to a fleet server as a controller, performs the `CtlHello`/`Welcome` handshake,
/// and spawns the bidirectional `RpcClient`.
pub async fn connect_ctl(
    server: &str,
    token: Option<String>,
    tls: Option<&crate::tls::TlsClientOptions>,
) -> Result<(
    RpcClient,
    mpsc::UnboundedReceiver<IncomingNotification>,
    Value,
)> {
    let transport =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, crate::tls::connect_stream(server, tls))
            .await
            .with_context(|| format!("timed out connecting to fleet server `{server}`"))?
            .with_context(|| format!("failed to connect to fleet server `{server}`"))?;

    let (read_half, mut write_half) = tokio::io::split(transport);

    let hello = CtlHello {
        msg_type: "ctl_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token,
        client: format!("mini_harness/{}", env!("CARGO_PKG_VERSION")),
    };
    let mut line = serde_json::to_string(&hello)?;
    line.push('\n');
    write_half
        .write_all(line.as_bytes())
        .await
        .context("failed to send ctl_hello")?;
    write_half
        .flush()
        .await
        .context("failed to flush ctl_hello")?;

    let mut buf_reader = BufReader::new(read_half);
    let welcome_line = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        read_line_capped(&mut buf_reader, WELCOME_MAX_BYTES),
    )
    .await
    .context("timed out waiting for server welcome")??
    .ok_or_else(|| anyhow::anyhow!("server closed connection before sending welcome"))?;

    let welcome: Welcome =
        serde_json::from_str(welcome_line.trim()).context("invalid welcome payload from server")?;

    if !welcome.ok {
        let code = welcome.error.as_deref().unwrap_or("rejected");
        let msg = welcome
            .message
            .as_deref()
            .unwrap_or("connection rejected by server");
        bail!(
            "{}",
            with_hint(format!("fleet controller handshake failed ({code}): {msg}"))
        );
    }

    let server_info = welcome.server.unwrap_or(Value::Null);
    let (rpc, _req_rx, notif_rx) =
        RpcClient::spawn_with_limit(buf_reader, write_half, RPC_MAX_LINE_BYTES);

    Ok((rpc, notif_rx, server_info))
}

fn extract_rpc_error_code(err: &anyhow::Error) -> Option<i64> {
    let s = err.to_string();
    let idx = s.find("RPC error ")?;
    let rest = &s[idx + "RPC error ".len()..];
    let code_str = rest.split(':').next()?.trim();
    code_str.parse::<i64>().ok()
}

fn map_rpc_error_to_exit(err: &anyhow::Error) -> i32 {
    match extract_rpc_error_code(err) {
        Some(ERR_NO_WORKERS) => EXIT_NO_TARGETS,
        Some(ERR_TIMEOUT) => EXIT_TIMEOUT,
        Some(ERR_INVALID_PARAMS | ERR_METHOD_NOT_FOUND) => EXIT_CTL_ERR,
        Some(ERR_TARGET_EXISTS) => EXIT_FAILED,
        Some(ERR_WORKER_BUSY | ERR_ACP_CAPACITY | ERR_WORKER_DISCONNECTED | ERR_DENIED) => {
            EXIT_FAILED
        }
        Some(_) => EXIT_FAILED,
        None => EXIT_CTL_ERR,
    }
}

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

fn format_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

fn extract_acp_capacity(res: &Value, server_info: &Value) -> Option<(u64, u64)> {
    for src in [res, server_info] {
        if let Some(acp) = src.get("acp")
            && let (Some(active), Some(max)) = (
                acp.get("active").and_then(Value::as_u64),
                acp.get("max").and_then(Value::as_u64),
            )
        {
            return Some((active, max));
        }
        if let (Some(active), Some(max)) = (
            src.get("acp_active").and_then(Value::as_u64),
            src.get("acp_max").and_then(Value::as_u64),
        ) {
            return Some((active, max));
        }
    }
    None
}

pub async fn run_fleet_list(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    selector: Option<String>,
    json_out: bool,
) -> i32 {
    if let Some(ref sel) = selector
        && let Err(err) = Selector::parse(sel)
    {
        eprintln!("invalid selector `{sel}`: {err}");
        return EXIT_CTL_ERR;
    }

    let (rpc, _notif_rx, server_info) = match connect_ctl(server, token, tls.as_ref()).await {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("error: {err:#}");
            return EXIT_CTL_ERR;
        }
    };

    let sel_str = selector.unwrap_or_else(|| "all".to_string());
    let res = match rpc
        .request("fleet/list", json!({ "selector": sel_str }))
        .await
    {
        Ok(v) => v,
        Err(err) => {
            eprintln!("fleet/list failed: {err:#}");
            return map_rpc_error_to_exit(&err);
        }
    };

    if json_out {
        match serde_json::to_string_pretty(&res) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("failed to format JSON output: {err}");
                return EXIT_CTL_ERR;
            }
        }
        return EXIT_OK;
    }

    let workers_val = if res.is_array() {
        res.clone()
    } else {
        res.get("workers").cloned().unwrap_or_else(|| json!([]))
    };
    let workers: Vec<WorkerView> = match serde_json::from_value(workers_val) {
        Ok(w) => w,
        Err(err) => {
            eprintln!("invalid fleet/list response: {err}");
            return EXIT_CTL_ERR;
        }
    };

    if workers.is_empty() {
        println!("No workers matched.");
    } else {
        for line in format_worker_table(&workers) {
            println!("{line}");
        }
    }

    if let Some((active, max)) = extract_acp_capacity(&res, &server_info) {
        eprintln!("ACP: {active}/{max}");
    }

    EXIT_OK
}

fn format_disk_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    const TIB: u64 = 1024 * GIB;
    if bytes >= TIB {
        format!("{:.1}T", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{}G", ((bytes as f64) / (GIB as f64)).round() as u64)
    } else if bytes >= MIB {
        format!("{}M", ((bytes as f64) / (MIB as f64)).round() as u64)
    } else if bytes >= KIB {
        format!("{}K", ((bytes as f64) / (KIB as f64)).round() as u64)
    } else {
        format!("{bytes}B")
    }
}

fn format_health_col(h: &WorkerHealth) -> String {
    let load = h
        .load
        .map(|l| format!("{:.2}", l[0]))
        .unwrap_or_else(|| "-".to_string());
    let mem = match (h.mem_total_bytes, h.mem_available_bytes) {
        (Some(total), Some(avail)) if total > 0 => {
            let used = total.saturating_sub(avail);
            let pct = ((used as f64 / total as f64) * 100.0).round() as u64;
            format!("{pct}%")
        }
        _ => "-".to_string(),
    };
    let disk = h
        .disk_free_bytes
        .map(format_disk_bytes)
        .unwrap_or_else(|| "-".to_string());
    format!("{load} | {mem} | {disk}")
}

/// Strips ANSI escape sequences (CSI/OSC) and other C0 control characters from
/// worker-reported strings before printing them to a terminal (G12): a hostile worker
/// must not be able to inject terminal escapes through its hostname/tags/metadata.
fn sanitize_terminal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // Skip a CSI sequence: ESC [ ... final-byte (@-~), or any single
                // following byte for two-char escapes.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for f in chars.by_ref() {
                        if ('@'..='~').contains(&f) {
                            break;
                        }
                    }
                } else if chars.peek() == Some(&']') || chars.peek() == Some(&'P') {
                    // OSC / DCS: skip the payload through its terminator (BEL or ST).
                    chars.next();
                    let mut prev = '\0';
                    for f in chars.by_ref() {
                        if f == '\x07' {
                            break;
                        }
                        // ST = ESC \ (a two-byte terminator).
                        if prev == '\x1b' && f == '\\' {
                            break;
                        }
                        prev = f;
                    }
                } else if chars.peek().is_some() {
                    chars.next();
                }
            }
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn format_worker_table(workers: &[WorkerView]) -> Vec<String> {
    let show_health = workers.iter().any(|w| w.health.is_some());
    let mut headers = vec![
        "ID", "OS/ARCH", "TAGS", "PERM", "CWD", "UP", "RTT", "STATUS", "TASKS",
    ];
    if show_health {
        headers.push("LOAD/MEM/DISK");
    }

    let rows: Vec<Vec<String>> = workers
        .iter()
        .map(|w| {
            let tags = if w.tags.is_empty() {
                "-".to_string()
            } else {
                sanitize_terminal(&w.tags.join(","))
            };
            let rtt = w
                .rtt_ms
                .map(|ms| format!("{ms}ms"))
                .unwrap_or_else(|| "-".to_string());
            let tasks = format!("{}/{}", w.active_tasks, w.inflight);
            let mut row = vec![
                sanitize_terminal(&w.id),
                sanitize_terminal(&format!("{}/{}", w.os, w.arch)),
                tags,
                sanitize_terminal(&w.permission),
                sanitize_terminal(&w.cwd),
                format_uptime(w.connected_secs),
                rtt,
                sanitize_terminal(&w.status),
                tasks,
            ];
            if show_health {
                row.push(
                    w.health
                        .as_ref()
                        .map(format_health_col)
                        .unwrap_or_else(|| "-".to_string()),
                );
            }
            row
        })
        .collect();

    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(format_table_row(&headers, &widths));
    for row in &rows {
        let refs: Vec<&str> = row.iter().map(String::as_str).collect();
        lines.push(format_table_row(&refs, &widths));
    }
    lines
}

fn format_table_row(cols: &[&str], widths: &[usize]) -> String {
    let mut line = String::new();
    for (i, (col, width)) in cols.iter().zip(widths.iter()).enumerate() {
        if i > 0 {
            line.push_str("  ");
        }
        if i == cols.len() - 1 {
            line.push_str(col);
        } else {
            line.push_str(&format!("{col:<width$}"));
        }
    }
    line
}

#[derive(Default)]
struct FanoutStats {
    total: u64,
    ok: u64,
    failed: u64,
    timeout: u64,
    offline: u64,
    denied: u64,
    busy: u64,
}

impl FanoutStats {
    fn record_result(&mut self, params: &Value) {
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
                status == Some("ok")
                    || (is_error != Some(true)
                        && params.get("error").is_none_or(Value::is_null)
                        && exit_code.unwrap_or(0) == 0)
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

    fn resolve_counts(&self, res: &Value) -> FanoutCounts {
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

struct FanoutCounts {
    total: u64,
    ok: u64,
    failed: u64,
    timeout: u64,
    offline: u64,
    denied: u64,
    busy: u64,
}

impl FanoutCounts {
    fn any_failed(&self) -> bool {
        self.total == 0
            || self.timeout > 0
            || self.failed > 0
            || self.denied > 0
            || self.busy > 0
            || self.offline > 0
            || self.ok < self.total
    }

    fn summary_line(&self) -> String {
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

fn format_fanout_block(params: &Value) -> String {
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

fn render_fanout_result(params: &Value, format: OutputFormat) {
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

async fn run_fleet_fanout(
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

struct PromptRenderState {
    in_thought: bool,
    saw_agent_text: bool,
    last_ended_nl: bool,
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
    fn close_thought(&mut self) {
        if self.in_thought {
            eprintln!("\x1b[0m");
            self.in_thought = false;
        }
    }

    fn render_event(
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

    fn finish(&mut self, json_out: bool) {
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

/// Fetches connected fleet workers matching `selector` (or all if `None`) and ACP slot capacity.
pub async fn fetch_fleet_list(
    target: &FleetClientTarget,
    selector: Option<&str>,
) -> Result<FleetListSnapshot> {
    if let Some(sel) = selector {
        Selector::parse(sel)?;
    }

    let (rpc, _notif_rx, server_info) =
        connect_ctl(&target.server, target.token.clone(), target.tls.as_ref()).await?;
    let sel_str = selector.unwrap_or("all");
    let res = rpc
        .request("fleet/list", json!({ "selector": sel_str }))
        .await
        .context("fleet/list failed")?;

    let workers_val = if res.is_array() {
        res.clone()
    } else {
        res.get("workers").cloned().unwrap_or_else(|| json!([]))
    };
    let workers: Vec<WorkerView> =
        serde_json::from_value(workers_val).context("invalid fleet/list response")?;
    let (acp_active, acp_max) = extract_acp_capacity(&res, &server_info)
        .map(|(active, max)| (active as usize, max as usize))
        .unwrap_or((0, 0));

    Ok(FleetListSnapshot {
        workers,
        acp_active,
        acp_max,
    })
}

async fn call_fleet_fanout(
    target: &FleetClientTarget,
    selector: &str,
    method: &str,
    params: Value,
) -> Result<(String, bool)> {
    Selector::parse(selector)?;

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
    let any_failed = counts.any_failed();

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

#[derive(Default)]
struct CollectedFleetPromptEvents {
    worker: Option<String>,
    agent_output: String,
    tools: Vec<String>,
    blocked: Vec<String>,
    errors: Vec<String>,
}

impl CollectedFleetPromptEvents {
    fn record_notif(&mut self, notif: IncomingNotification) {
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

fn sha256_hex(data: &[u8]) -> String {
    digest_hex(&ring::digest::digest(&ring::digest::SHA256, data))
}

fn fmt_progress(label: &str, done: u64, total: u64) {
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
struct TempGuard(Option<std::path::PathBuf>);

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

async fn pull_inner(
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

async fn push_inner(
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

/// Tunnel notifications for one forwarded connection, created by whichever side comes first
/// (the `tunnel/open` reply or the first event).
type TunnelSlot = (
    mpsc::UnboundedSender<IncomingNotification>,
    Option<mpsc::UnboundedReceiver<IncomingNotification>>,
);
type TunnelRoutes = Arc<std::sync::Mutex<HashMap<String, TunnelSlot>>>;

fn tunnel_slot<T>(routes: &TunnelRoutes, id: &str, f: impl FnOnce(&mut TunnelSlot) -> T) -> T {
    let mut map = routes.lock().unwrap_or_else(|p| p.into_inner());
    let slot = map.entry(id.to_string()).or_insert_with(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Some(rx))
    });
    f(slot)
}

async fn forward_one(
    rpc: RpcClient,
    routes: TunnelRoutes,
    stream: tokio::net::TcpStream,
    worker: String,
    port: u16,
) -> Result<()> {
    let reply = rpc
        .request(TUNNEL_OPEN, json!({ "worker": worker, "port": port }))
        .await?;
    let id = reply
        .get("tunnel_id")
        .and_then(Value::as_str)
        .context("server reply lacks tunnel_id")?
        .to_string();
    let mut events = tunnel_slot(&routes, &id, |slot| slot.1.take())
        .context("duplicate tunnel id from server")?;
    let (mut read, mut write) = stream.into_split();
    let mut buf = vec![0u8; TUNNEL_CHUNK_BYTES];
    let mut unacked: u64 = 0;
    let result = loop {
        let room = TUNNEL_CREDIT_WINDOW
            .saturating_sub(unacked)
            .min(TUNNEL_CHUNK_BYTES as u64) as usize;
        tokio::select! {
            n = read.read(&mut buf[..room]), if room > 0 => match n {
                Ok(0) | Err(_) => break Ok(()),
                Ok(n) => {
                    unacked += n as u64;
                    let params = json!({ "tunnel_id": id, "b64": b64_encode(&buf[..n]) });
                    if let Err(err) = rpc.notify(TUNNEL_DATA, params).await {
                        break Err(err);
                    }
                }
            },
            event = events.recv() => {
                let Some(event) = event else { break Ok(()) };
                match event.method.as_str() {
                    TUNNEL_DATA => {
                        let Some(data) = event.params.get("b64")
                            .and_then(Value::as_str)
                            .and_then(decode_tunnel_chunk)
                        else {
                            break Err(anyhow::anyhow!("invalid tunnel data"));
                        };
                        if write.write_all(&data).await.is_err() {
                            break Ok(());
                        }
                        let params = json!({ "tunnel_id": id, "bytes": data.len() });
                        if let Err(err) = rpc.notify(TUNNEL_CREDIT, params).await {
                            break Err(err);
                        }
                    }
                    TUNNEL_CREDIT => {
                        let n = event.params.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                        unacked = unacked.saturating_sub(n);
                    }
                    _ => {
                        let reason = event.params.get("reason").and_then(Value::as_str);
                        eprintln!(
                            "[forward] closed: {}",
                            sanitize_terminal(reason.unwrap_or("closed"))
                        );
                        break Ok(());
                    }
                }
            }
        }
    };
    let _ = rpc.notify(TUNNEL_CLOSE, json!({ "tunnel_id": id })).await;
    routes.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
    result
}

/// Relays every connection accepted on `listener` to `worker:127.0.0.1:port` until the fleet
/// connection ends.
pub async fn forward_connections(
    rpc: RpcClient,
    mut notifications: mpsc::UnboundedReceiver<IncomingNotification>,
    listener: tokio::net::TcpListener,
    worker: String,
    port: u16,
) -> Result<()> {
    let routes: TunnelRoutes = Arc::default();
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.context("accept failed")?;
                if connections.len() >= TUNNEL_MAX_PER_WORKER {
                    eprintln!("[forward] too many connections; dropping one");
                    continue;
                }
                let (rpc, routes, worker) = (rpc.clone(), Arc::clone(&routes), worker.clone());
                connections.spawn(async move {
                    if let Err(err) = forward_one(rpc, routes, stream, worker, port).await {
                        eprintln!("[forward] {}", with_hint(sanitize_terminal(&format!("{err:#}"))));
                    }
                });
            }
            notification = notifications.recv() => {
                let Some(notification) = notification else {
                    bail!("fleet server connection closed");
                };
                if let Some(id) = notification.params.get("tunnel_id").and_then(Value::as_str) {
                    let id = id.to_string();
                    tunnel_slot(&routes, &id, |slot| {
                        let _ = slot.0.send(notification);
                    });
                }
            }
            Some(_) = connections.join_next() => {}
        }
    }
}

/// `fleet forward <worker> <remote_port> [--local <port>]`. Listens on loopback only.
pub async fn run_fleet_forward(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    worker: String,
    remote_port: u16,
    local: Option<u16>,
) -> i32 {
    let local = local.unwrap_or(remote_port);
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", local)).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!(
                "cannot listen on 127.0.0.1:{local}: {err} (fix: pick one with --local <port>)"
            );
            return EXIT_CTL_ERR;
        }
    };
    let bound = listener.local_addr().map_or(local, |a| a.port());
    let (rpc, notifications, _) = match connect_ctl(server, token, tls.as_ref()).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("{err:#}");
            return EXIT_CTL_ERR;
        }
    };
    println!("forwarding 127.0.0.1:{bound} -> {worker}:127.0.0.1:{remote_port} (Ctrl-C to stop)");
    tokio::select! {
        result = forward_connections(rpc, notifications, listener, worker, remote_port) => {
            if let Err(err) = result {
                eprintln!("{err:#}");
            }
            EXIT_CTL_ERR
        }
        _ = tokio::signal::ctrl_c() => EXIT_INTERRUPTED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_octal_mode_accepts_common_forms_and_rejects_invalid() {
        assert_eq!(parse_octal_mode("0644").unwrap(), 0o644);
        assert_eq!(parse_octal_mode("644").unwrap(), 0o644);
        assert_eq!(parse_octal_mode("0o600").unwrap(), 0o600);
        assert_eq!(parse_octal_mode("07777").unwrap(), 0o7777);
        assert!(parse_octal_mode("").is_err());
        assert!(parse_octal_mode("0899").is_err());
        assert!(parse_octal_mode("10000").is_err());
        assert!(parse_octal_mode("rw-r--r--").is_err());
    }

    #[test]
    fn target_exists_has_dedicated_error_code_exit() {
        assert_eq!(ERR_TARGET_EXISTS, -32009);
        let err = anyhow::anyhow!("RPC error -32009: target exists");
        assert_eq!(extract_rpc_error_code(&err), Some(ERR_TARGET_EXISTS));
        assert_eq!(map_rpc_error_to_exit(&err), EXIT_FAILED);
    }

    #[test]
    fn parse_worker_path_splits_on_first_colon() {
        assert_eq!(
            parse_worker_path("w1:/a/b:c").unwrap(),
            ("w1".to_string(), "/a/b:c".to_string())
        );
        assert_eq!(
            parse_worker_path("w1:").unwrap(),
            ("w1".to_string(), String::new())
        );
        assert!(parse_worker_path("nocolon").is_err());
        assert!(parse_worker_path(":x").is_err());
    }

    #[test]
    fn sanitize_terminal_strips_ansi_and_control_chars_g12() {
        // CSI sequences are removed entirely.
        assert_eq!(sanitize_terminal("\x1b[2J\x1b[1;31mhost\x1b[0m"), "host");
        // Two-character escapes are removed.
        assert_eq!(sanitize_terminal("\x1bcx"), "x");
        // OSC-style and other control characters become spaces.
        assert_eq!(sanitize_terminal("a\u{7}b\rc"), "a b c");
        // OSC payloads are skipped through their terminator (BEL or ST), not left behind
        // as literal text (neon review).
        assert_eq!(sanitize_terminal("\x1b]0;pwned\x07host"), "host");
        assert_eq!(sanitize_terminal("\x1b]8;;http://x\x1b\\host"), "host");
        // Unterminated OSC still cannot inject: payload is dropped.
        assert_eq!(sanitize_terminal("\x1b]0;pwned"), "");
        // Regular text is untouched.
        assert_eq!(
            sanitize_terminal("build-01/linux x86_64"),
            "build-01/linux x86_64"
        );

        // A hostile worker table cell cannot inject escapes into the terminal.
        let w = WorkerView {
            id: "w1".into(),
            hostname: String::new(),
            os: "\x1b[31m".into(),
            arch: "x86".into(),
            version: String::new(),
            cwd: "/w".into(),
            tags: vec!["\x1b]0;pwned\x07".into()],
            permission: "auto-read".into(),
            allow_outside_workspace: false,
            prompt: false,
            peer: String::new(),
            connected_secs: 0,
            rtt_ms: None,
            status: "online".into(),
            active_tasks: 0,
            inflight: 0,
            draining: false,
            token_id: None,
            token_name: None,
            health: None,
        };
        let lines = format_worker_table(&[w]);
        let joined = lines.join("\n");
        assert!(!joined.contains('\x1b'), "escape byte leaked: {joined:?}");
        assert!(!joined.contains('\u{7}'), "BEL leaked: {joined:?}");
    }

    #[test]
    fn parse_duration_arg_variants() {
        assert_eq!(parse_duration_arg("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration_arg("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(
            parse_duration_arg("500ms").unwrap(),
            Duration::from_millis(500)
        );
        assert_eq!(parse_duration_arg("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration_arg("30").unwrap(), Duration::from_secs(30));
        assert_eq!(
            parse_duration_arg("  15s  ").unwrap(),
            Duration::from_secs(15)
        );

        assert!(parse_duration_arg("").is_err());
        assert!(parse_duration_arg("   ").is_err());
        assert!(parse_duration_arg("-5s").is_err());
        assert!(parse_duration_arg("10x").is_err());
        assert!(parse_duration_arg("abc").is_err());
    }

    #[test]
    fn exit_code_severity_ordering() {
        let ordered = [
            EXIT_CTL_ERR,     // 2
            EXIT_INTERRUPTED, // 130
            EXIT_NO_TARGETS,  // 3
            EXIT_TIMEOUT,     // 124
            EXIT_FAILED,      // 1
            EXIT_OK,          // 0
        ];

        for (i, &high) in ordered.iter().enumerate() {
            for &low in &ordered[i..] {
                assert_eq!(combine_exit_codes(high, low), high);
                assert_eq!(combine_exit_codes(low, high), high);
            }
        }
    }

    #[test]
    fn normalize_fleet_server_addr_variants() {
        assert_eq!(normalize_fleet_server_addr(""), "127.0.0.1:7878");
        assert_eq!(normalize_fleet_server_addr("   "), "127.0.0.1:7878");
        assert_eq!(normalize_fleet_server_addr("localhost"), "localhost:7878");
        assert_eq!(
            normalize_fleet_server_addr("10.0.0.5:9000"),
            "10.0.0.5:9000"
        );
        assert_eq!(normalize_fleet_server_addr("[::1]"), "[::1]:7878");
        assert_eq!(normalize_fleet_server_addr("[::1]:9443"), "[::1]:9443");
        assert_eq!(normalize_fleet_server_addr("::1"), "[::1]:7878");
    }

    #[test]
    fn format_fanout_block_and_counts() {
        let ok_params = json!({
            "worker": "w1",
            "status": "ok",
            "exitCode": 0,
            "duration_ms": 15,
            "output": "hello"
        });
        let block = format_fanout_block(&ok_params);
        assert_eq!(block, "── w1 ✓ exit 0 · 15ms ──\nhello\n");

        let mut stats = FanoutStats::default();
        stats.record_result(&ok_params);
        let counts = stats.resolve_counts(&json!({}));
        assert!(!counts.any_failed());
        assert_eq!(
            counts.summary_line(),
            "1/1 ok · 0 failed · 0 timeout · 0 offline"
        );
    }

    #[test]
    fn worker_table_renders_health_column_when_present() {
        let base = WorkerView {
            id: "w1".to_string(),
            hostname: "h1".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            version: "0.1.0".to_string(),
            cwd: "/repo".to_string(),
            tags: vec![],
            permission: "auto-read".to_string(),
            allow_outside_workspace: false,
            prompt: true,
            peer: "127.0.0.1:4000".to_string(),
            connected_secs: 60,
            rtt_ms: Some(2),
            status: "online".to_string(),
            active_tasks: 0,
            inflight: 0,
            draining: false,
            token_id: None,
            token_name: None,
            health: None,
        };

        let no_health = format_worker_table(std::slice::from_ref(&base));
        assert!(!no_health[0].contains("LOAD/MEM/DISK"));

        let mut with_health = base;
        with_health.health = Some(WorkerHealth {
            load: Some([0.52, 0.40, 0.30]),
            cpus: Some(4),
            mem_total_bytes: Some(100 << 30),
            mem_available_bytes: Some(57 << 30),
            disk_free_bytes: Some(120 << 30),
            disk_total_bytes: Some(500 << 30),
            ..Default::default()
        });
        let lines = format_worker_table(&[with_health]);
        assert!(lines[0].contains("LOAD/MEM/DISK"), "{}", lines[0]);
        assert!(lines[1].contains("0.52 | 43% | 120G"), "{}", lines[1]);
    }
}
