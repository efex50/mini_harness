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

mod connect;
mod fanout;
mod files;
mod forward;
mod list;
mod prompt;
mod render;
#[cfg(test)]
use self::fanout::*;
#[cfg(test)]
mod tests;

use self::connect::*;
pub use self::connect::{
    FleetClientTarget, connect_ctl, normalize_fleet_server_addr, resolve_fleet_client_target,
    tls_options_from_env,
};
pub use self::fanout::{
    call_fleet_exec, call_fleet_tool, call_fleet_tool_bound, run_fleet_exec, run_fleet_tool,
};
pub use self::files::{
    parse_octal_mode, parse_worker_path, run_fleet_cp, run_fleet_ls, run_fleet_pull, run_fleet_push,
};
pub use self::forward::{forward_connections, run_fleet_forward};
use self::list::*;
pub use self::list::{FleetListSnapshot, fetch_fleet_list, run_fleet_list};
pub use self::prompt::{call_fleet_prompt, run_fleet_cancel, run_fleet_prompt};
use self::render::*;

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
