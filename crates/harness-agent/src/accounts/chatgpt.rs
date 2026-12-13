//! Short-lived quota probe for ChatGPT (`codex app-server`) accounts.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use harness_core::error::{FetchFailure, FetchOutcome, SkipReason};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use super::isolation::launch_plan;
use super::usage::QuotaBucket;
use super::{Account, AccountStore};

const CHATGPT_USAGE_TIMEOUT: Duration = Duration::from_millis(2500);
const MAX_FRAME_BYTES: usize = 256 * 1024;
const MAX_FRAMES: usize = 64;
const MAX_TOTAL_BYTES: usize = 1024 * 1024;
const MAX_UNIX_SECS: u64 = 253_402_300_799; // 9999-12-31T23:59:59Z

/// Queries `codex app-server` for ChatGPT rate limits; skipped in unit tests.
pub(super) async fn fetch_chatgpt_usage(
    store: &AccountStore,
    account: &Account,
) -> FetchOutcome<Vec<QuotaBucket>> {
    if cfg!(test) {
        return FetchOutcome::Skipped(SkipReason::Test);
    }
    match tokio::time::timeout(CHATGPT_USAGE_TIMEOUT, run_probe(store, account)).await {
        Ok(Ok(buckets)) => FetchOutcome::Fresh(buckets),
        Ok(Err(failure)) => FetchOutcome::Unavailable(failure),
        Err(_) => FetchOutcome::Unavailable(FetchFailure::Timeout),
    }
}

async fn run_probe(
    store: &AccountStore,
    account: &Account,
) -> Result<Vec<QuotaBucket>, FetchFailure> {
    let expected_home = store.home(&account.name).join("codex");
    let plan = launch_plan(
        store,
        Some(account),
        "codex".to_string(),
        vec!["app-server".to_string()],
    )
    .await
    .map_err(|_| FetchFailure::Network)?;

    let mut cmd = tokio::process::Command::new(&plan.program);
    cmd.args(&plan.args)
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for key in &plan.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &plan.env_set {
        cmd.env(key, value);
    }

    let mut child = cmd.spawn().map_err(|_| FetchFailure::Network)?;
    let mut writer = child.stdin.take().ok_or(FetchFailure::Network)?;
    let stdout = child.stdout.take().ok_or(FetchFailure::Network)?;
    let mut reader = BufReader::new(stdout);

    let res = read_limits(&mut reader, &mut writer, &expected_home).await;
    drop(writer);
    drop(reader);
    let _ = child.start_kill();
    let _ = child.wait().await;
    res
}

struct FrameReaderState {
    frames_read: usize,
    total_bytes: usize,
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &Value,
) -> Result<(), FetchFailure> {
    let mut bytes = serde_json::to_vec(msg).map_err(|_| FetchFailure::Parse)?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .map_err(|_| FetchFailure::Network)?;
    writer.flush().await.map_err(|_| FetchFailure::Network)?;
    Ok(())
}

async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    state: &mut FrameReaderState,
) -> Result<Vec<u8>, FetchFailure> {
    if state.frames_read >= MAX_FRAMES {
        return Err(FetchFailure::Parse);
    }
    let mut line = Vec::new();
    loop {
        let buf = reader.fill_buf().await.map_err(|_| FetchFailure::Network)?;
        if buf.is_empty() {
            if line.is_empty() {
                return Err(FetchFailure::Network);
            }
            return Err(FetchFailure::Parse);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if line.len() + take > MAX_FRAME_BYTES || state.total_bytes + take > MAX_TOTAL_BYTES {
                return Err(FetchFailure::Parse);
            }
            line.extend_from_slice(&buf[..pos]);
            if line.ends_with(b"\r") {
                line.pop();
            }
            reader.consume(take);
            state.total_bytes += take;
            state.frames_read += 1;
            return Ok(line);
        }
        let len = buf.len();
        if line.len() + len >= MAX_FRAME_BYTES || state.total_bytes + len >= MAX_TOTAL_BYTES {
            return Err(FetchFailure::Parse);
        }
        line.extend_from_slice(buf);
        state.total_bytes += len;
        reader.consume(len);
    }
}

fn classify_rpc_error(err: &Value) -> FetchFailure {
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if msg.contains("unauthorized")
        || msg.contains("unauthenticated")
        || msg.contains("not logged in")
        || msg.contains("login required")
        || msg.contains("authentication")
        || msg.contains("auth required")
        || msg.contains("invalid credentials")
        || msg.contains("token expired")
        || msg.contains("invalid token")
    {
        return FetchFailure::Unauthorized;
    }
    FetchFailure::Network
}

async fn read_response<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_id: u64,
    state: &mut FrameReaderState,
) -> Result<Value, FetchFailure> {
    loop {
        let raw = read_frame(reader, state).await?;
        let val: Value = serde_json::from_slice(&raw).map_err(|_| FetchFailure::Parse)?;
        let obj = val.as_object().ok_or(FetchFailure::Parse)?;
        if !obj.contains_key("id") {
            let is_notification = obj
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|m| !m.is_empty())
                && !obj.contains_key("result")
                && !obj.contains_key("error");
            if is_notification {
                continue;
            }
            return Err(FetchFailure::Parse);
        }
        if obj.contains_key("method") {
            return Err(FetchFailure::Parse);
        }
        if obj.get("id").and_then(Value::as_u64) != Some(expected_id) {
            return Err(FetchFailure::Parse);
        }
        if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
            return Err(classify_rpc_error(err_val));
        }
        let result = obj
            .get("result")
            .filter(|v| v.is_object())
            .cloned()
            .ok_or(FetchFailure::Parse)?;
        return Ok(result);
    }
}

/// Runs the short `codex app-server` JSON-RPC exchange over `reader`/`writer`.
pub(super) async fn read_limits<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
    expected_home: &Path,
) -> Result<Vec<QuotaBucket>, FetchFailure> {
    let mut state = FrameReaderState {
        frames_read: 0,
        total_bytes: 0,
    };

    let init_req = serde_json::json!({
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "mini_harness",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    });
    write_frame(writer, &init_req).await?;
    let init_res = read_response(reader, 1, &mut state).await?;
    if let Some(home_val) = init_res.get("codexHome").filter(|v| !v.is_null()) {
        let home_str = home_val.as_str().ok_or(FetchFailure::Parse)?;
        if Path::new(home_str) != expected_home {
            return Err(FetchFailure::Unauthorized);
        }
    }

    let initialized = serde_json::json!({
        "method": "initialized"
    });
    write_frame(writer, &initialized).await?;

    let acct_req = serde_json::json!({
        "id": 2,
        "method": "account/read",
        "params": {}
    });
    write_frame(writer, &acct_req).await?;
    let acct_res = read_response(reader, 2, &mut state).await?;
    let acct_obj = match acct_res.get("account") {
        None | Some(Value::Null) => return Err(FetchFailure::Unauthorized),
        Some(val) => val.as_object().ok_or(FetchFailure::Parse)?,
    };
    let acct_type = match acct_obj.get("type") {
        None | Some(Value::Null) => return Err(FetchFailure::Unauthorized),
        Some(val) => val.as_str().ok_or(FetchFailure::Parse)?,
    };
    if acct_type != "chatgpt" {
        return Err(FetchFailure::Unauthorized);
    }

    let limits_req = serde_json::json!({
        "id": 3,
        "method": "account/rateLimits/read",
        "params": {}
    });
    write_frame(writer, &limits_req).await?;
    let limits_res = read_response(reader, 3, &mut state).await?;
    parse_chatgpt_limits(&limits_res)
}

/// Parses the `result` object returned by `account/rateLimits/read`.
pub(super) fn parse_chatgpt_limits(result: &Value) -> Result<Vec<QuotaBucket>, FetchFailure> {
    let rate_limits = result
        .as_object()
        .and_then(|obj| obj.get("rateLimits"))
        .and_then(Value::as_object)
        .ok_or(FetchFailure::Parse)?;

    let mut bucket_5h: Option<QuotaBucket> = None;
    let mut bucket_7d: Option<QuotaBucket> = None;

    for key in ["primary", "secondary"] {
        let Some(raw_win) = rate_limits.get(key) else {
            continue;
        };
        if raw_win.is_null() {
            continue;
        }
        let win = raw_win.as_object().ok_or(FetchFailure::Parse)?;
        let mins = win
            .get("windowDurationMins")
            .and_then(Value::as_u64)
            .filter(|&m| m > 0)
            .ok_or(FetchFailure::Parse)?;
        let slot = match mins {
            300 => &mut bucket_5h,
            10080 => &mut bucket_7d,
            _ => continue,
        };
        if slot.is_some() {
            return Err(FetchFailure::Parse);
        }
        let used = win
            .get("usedPercent")
            .and_then(Value::as_f64)
            .filter(|u| u.is_finite() && (0.0..=100.0).contains(u))
            .ok_or(FetchFailure::Parse)?;
        let resets_at = match win.get("resetsAt") {
            None | Some(Value::Null) => None,
            Some(val) => {
                let secs = val.as_u64().ok_or(FetchFailure::Parse)?;
                Some(reset_iso(secs).ok_or(FetchFailure::Parse)?)
            }
        };
        let label = if mins == 300 { "5h" } else { "7d" };
        *slot = Some(QuotaBucket {
            label: label.to_string(),
            remaining_pct: Some(100.0 - used),
            resets_at,
            disabled: false,
            detail: None,
        });
    }

    let mut out = Vec::with_capacity(2);
    if let Some(b) = bucket_5h {
        out.push(b);
    }
    if let Some(b) = bucket_7d {
        out.push(b);
    }
    if out.is_empty() {
        return Err(FetchFailure::Parse);
    }
    Ok(out)
}

/// Formats UTC Unix seconds through `9999-12-31T23:59:59Z` as `YYYY-MM-DDTHH:MM:SSZ`.
pub(super) fn reset_iso(unix_secs: u64) -> Option<String> {
    if unix_secs > MAX_UNIX_SECS {
        return None;
    }
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    Some(format!(
        "{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{Account, AccountBackend};
    use crate::accounts::{format_reset_in, quota_score};
    use std::collections::BTreeSet;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn fetch_chatgpt_usage_is_skipped_in_tests() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AccountStore::open(dir.path().join("accounts"));
        let account = Account {
            name: "oai".to_string(),
            backend: AccountBackend::Chatgpt,
            tags: BTreeSet::new(),
            enabled: true,
            created_at: 0,
            priority: 100,
        };
        assert_eq!(
            fetch_chatgpt_usage(&store, &account).await,
            FetchOutcome::Skipped(SkipReason::Test)
        );
    }

    #[tokio::test]
    async fn read_limits_happy_path_with_notifications_and_order() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, mut cw) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let expected_home = Path::new("/tmp/accounts/oai/codex");

        let server = tokio::spawn(async move {
            let mut s_reader = BufReader::new(sr);
            let mut line = String::new();

            s_reader.read_line(&mut line).await.unwrap();
            let req1: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req1["id"], 1);
            assert_eq!(req1["method"], "initialize");
            assert_eq!(req1["params"]["clientInfo"]["name"], "mini_harness");
            assert_eq!(
                req1["params"]["clientInfo"]["version"],
                env!("CARGO_PKG_VERSION")
            );
            sw.write_all(b"{\"method\":\"codex/booting\",\"params\":{}}\n")
                .await
                .unwrap();
            sw.write_all(
                format!(
                    "{}\n",
                    serde_json::json!({
                        "id": 1,
                        "result": {"codexHome": expected_home.to_str().unwrap()}
                    })
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            sw.flush().await.unwrap();

            line.clear();
            s_reader.read_line(&mut line).await.unwrap();
            let notif: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(notif["method"], "initialized");
            assert!(notif.get("id").is_none());

            line.clear();
            s_reader.read_line(&mut line).await.unwrap();
            let req2: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req2["id"], 2);
            assert_eq!(req2["method"], "account/read");
            sw.write_all(b"{\"id\":2,\"result\":{\"account\":{\"type\":\"chatgpt\",\"planType\":\"plus\"}}}\n")
                .await
                .unwrap();
            sw.flush().await.unwrap();

            line.clear();
            s_reader.read_line(&mut line).await.unwrap();
            let req3: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req3["id"], 3);
            assert_eq!(req3["method"], "account/rateLimits/read");
            // Fragmented response + interleaved notification
            sw.write_all(b"{\"method\":\"rateLimits/progress\"}\n")
                .await
                .unwrap();
            sw.write_all(b"{\"id\":3,\"result\":{\"rateLimits\":")
                .await
                .unwrap();
            sw.flush().await.unwrap();
            sw.write_all(b"{\"primary\":{\"usedPercent\":0,\"windowDurationMins\":300,\"resetsAt\":1797186829},\"secondary\":{\"usedPercent\":25,\"windowDurationMins\":10080,\"resetsAt\":1797773629}}}}\n")
                .await
                .unwrap();
            sw.flush().await.unwrap();
        });

        let mut reader = BufReader::new(cr);
        let buckets = read_limits(&mut reader, &mut cw, expected_home)
            .await
            .expect("read_limits");
        server.await.unwrap();

        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].label, "5h");
        assert_eq!(buckets[0].remaining_pct, Some(100.0));
        assert_eq!(buckets[0].resets_at, reset_iso(1797186829));
        assert_eq!(buckets[1].label, "7d");
        assert_eq!(buckets[1].remaining_pct, Some(75.0));
        assert_eq!(buckets[1].resets_at, reset_iso(1797773629));
    }

    #[tokio::test]
    async fn read_limits_rejects_codex_home_mismatch() {
        let (client_io, server_io) = tokio::io::duplex(8192);
        let (cr, mut cw) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);

        tokio::spawn(async move {
            let mut s_reader = BufReader::new(sr);
            let mut line = String::new();
            s_reader.read_line(&mut line).await.unwrap();
            sw.write_all(b"{\"id\":1,\"result\":{\"codexHome\":\"/home/other/.codex\"}}\n")
                .await
                .unwrap();
            sw.flush().await.unwrap();
        });

        let mut reader = BufReader::new(cr);
        let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/accounts/oai/codex"))
            .await
            .unwrap_err();
        assert_eq!(err, FetchFailure::Unauthorized);
    }

    #[tokio::test]
    async fn read_limits_stops_before_limits_on_wrong_identity() {
        let (client_io, server_io) = tokio::io::duplex(8192);
        let (cr, mut cw) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);

        let server = tokio::spawn(async move {
            let mut s_reader = BufReader::new(sr);
            let mut line = String::new();
            s_reader.read_line(&mut line).await.unwrap();
            sw.write_all(b"{\"id\":1,\"result\":{}}\n").await.unwrap();
            sw.flush().await.unwrap();

            line.clear();
            s_reader.read_line(&mut line).await.unwrap(); // initialized
            line.clear();
            s_reader.read_line(&mut line).await.unwrap(); // account/read
            sw.write_all(b"{\"id\":2,\"result\":{\"account\":{\"type\":\"apiKey\"}}}\n")
                .await
                .unwrap();
            sw.flush().await.unwrap();

            // Must NOT receive id 3 account/rateLimits/read.
            line.clear();
            let n = s_reader.read_line(&mut line).await.unwrap();
            assert_eq!(n, 0, "unexpected extra request: {line}");
        });

        let mut reader = BufReader::new(cr);
        let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/accounts/oai/codex"))
            .await
            .unwrap_err();
        assert_eq!(err, FetchFailure::Unauthorized);
        drop(cw);
        drop(reader);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn read_limits_rejects_wrong_id_rpc_error_eof_and_oversize() {
        // Wrong id
        {
            let (client_io, server_io) = tokio::io::duplex(8192);
            let (cr, mut cw) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            tokio::spawn(async move {
                let mut s_reader = BufReader::new(sr);
                let mut line = String::new();
                s_reader.read_line(&mut line).await.unwrap();
                sw.write_all(b"{\"id\":99,\"result\":{}}\n").await.unwrap();
            });
            let mut reader = BufReader::new(cr);
            let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/codex"))
                .await
                .unwrap_err();
            assert_eq!(err, FetchFailure::Parse);
        }

        // RPC error
        {
            let (client_io, server_io) = tokio::io::duplex(8192);
            let (cr, mut cw) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            tokio::spawn(async move {
                let mut s_reader = BufReader::new(sr);
                let mut line = String::new();
                s_reader.read_line(&mut line).await.unwrap();
                sw.write_all(b"{\"id\":1,\"error\":{\"code\":-32603,\"message\":\"boom\"}}\n")
                    .await
                    .unwrap();
            });
            let mut reader = BufReader::new(cr);
            let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/codex"))
                .await
                .unwrap_err();
            assert_eq!(err, FetchFailure::Network);
        }

        // Premature EOF
        {
            let (client_io, server_io) = tokio::io::duplex(8192);
            let (cr, mut cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            tokio::spawn(async move {
                let mut s_reader = BufReader::new(sr);
                let mut line = String::new();
                let _ = s_reader.read_line(&mut line).await;
                drop(sw);
            });
            let mut reader = BufReader::new(cr);
            let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/codex"))
                .await
                .unwrap_err();
            assert_eq!(err, FetchFailure::Network);
        }

        // Oversized frame (> 256 KiB)
        {
            let (client_io, server_io) = tokio::io::duplex(512 * 1024);
            let (cr, mut cw) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            tokio::spawn(async move {
                let mut s_reader = BufReader::new(sr);
                let mut line = String::new();
                s_reader.read_line(&mut line).await.unwrap();
                let pad = "a".repeat(256 * 1024);
                let payload = format!("{{\"id\":1,\"result\":{{\"x\":\"{pad}\"}}}}\n");
                let _ = sw.write_all(payload.as_bytes()).await;
            });
            let mut reader = BufReader::new(cr);
            let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/codex"))
                .await
                .unwrap_err();
            assert_eq!(err, FetchFailure::Parse);
        }

        // Server-initiated request (has both id and method)
        {
            let (client_io, server_io) = tokio::io::duplex(8192);
            let (cr, mut cw) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            tokio::spawn(async move {
                let mut s_reader = BufReader::new(sr);
                let mut line = String::new();
                s_reader.read_line(&mut line).await.unwrap();
                sw.write_all(b"{\"id\":1,\"method\":\"ping\"}\n")
                    .await
                    .unwrap();
            });
            let mut reader = BufReader::new(cr);
            let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/codex"))
                .await
                .unwrap_err();
            assert_eq!(err, FetchFailure::Parse);
        }

        // Unterminated partial line at EOF
        {
            let (client_io, server_io) = tokio::io::duplex(8192);
            let (cr, mut cw) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            tokio::spawn(async move {
                let mut s_reader = BufReader::new(sr);
                let mut line = String::new();
                s_reader.read_line(&mut line).await.unwrap();
                sw.write_all(b"{\"id\":1,\"result\":{}").await.unwrap();
                drop(sw);
            });
            let mut reader = BufReader::new(cr);
            let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/codex"))
                .await
                .unwrap_err();
            assert_eq!(err, FetchFailure::Parse);
        }

        // Explicit auth denial RPC error
        {
            let (client_io, server_io) = tokio::io::duplex(8192);
            let (cr, mut cw) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            tokio::spawn(async move {
                let mut s_reader = BufReader::new(sr);
                let mut line = String::new();
                s_reader.read_line(&mut line).await.unwrap();
                sw.write_all(
                    b"{\"id\":1,\"error\":{\"code\":-32001,\"message\":\"not logged in\"}}\n",
                )
                .await
                .unwrap();
            });
            let mut reader = BufReader::new(cr);
            let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/codex"))
                .await
                .unwrap_err();
            assert_eq!(err, FetchFailure::Unauthorized);
        }

        // Notification flood (> 64 frames)
        {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (cr, mut cw) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            tokio::spawn(async move {
                let mut s_reader = BufReader::new(sr);
                let mut line = String::new();
                s_reader.read_line(&mut line).await.unwrap();
                for _ in 0..64 {
                    sw.write_all(b"{\"method\":\"ping\"}\n").await.unwrap();
                }
                sw.write_all(b"{\"id\":1,\"result\":{}}\n").await.unwrap();
            });
            let mut reader = BufReader::new(cr);
            let err = read_limits(&mut reader, &mut cw, Path::new("/tmp/codex"))
                .await
                .unwrap_err();
            assert_eq!(err, FetchFailure::Parse);
        }
    }

    #[test]
    fn parse_chatgpt_limits_windows_and_validation() {
        // Real sample
        let real = serde_json::json!({
            "rateLimits": {
                "primary": {"usedPercent": 0, "windowDurationMins": 300, "resetsAt": 1797186829},
                "secondary": {"usedPercent": 0, "windowDurationMins": 10080, "resetsAt": 1797773629},
                "planType": "plus",
                "rateLimitReachedType": null
            }
        });
        let parsed = parse_chatgpt_limits(&real).expect("real sample");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].label, "5h");
        assert_eq!(parsed[0].remaining_pct, Some(100.0));
        assert_eq!(parsed[1].label, "7d");
        assert_eq!(parsed[1].remaining_pct, Some(100.0));

        // Reversed windows emit 5h first, then 7d; used 27 -> 73.
        let reversed = serde_json::json!({
            "rateLimits": {
                "primary": {"usedPercent": 27, "windowDurationMins": 10080, "resetsAt": null},
                "secondary": {"usedPercent": 12.5, "windowDurationMins": 300}
            }
        });
        let parsed = parse_chatgpt_limits(&reversed).expect("reversed");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].label, "5h");
        assert_eq!(parsed[0].remaining_pct, Some(87.5));
        assert_eq!(parsed[0].resets_at, None);
        assert_eq!(parsed[1].label, "7d");
        assert_eq!(parsed[1].remaining_pct, Some(73.0));
        assert_eq!(parsed[1].resets_at, None);
        assert_eq!(quota_score(&parsed, None), Some(73.0));

        // Single window + unknown duration ignored
        let single = serde_json::json!({
            "rateLimits": {
                "primary": {"usedPercent": 40, "windowDurationMins": 300},
                "secondary": {"usedPercent": 99, "windowDurationMins": 1440}
            }
        });
        let parsed = parse_chatgpt_limits(&single).expect("single");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].label, "5h");
        assert_eq!(parsed[0].remaining_pct, Some(60.0));

        // Invalid cases
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"rateLimits": {}}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": 10, "windowDurationMins": 60}}}),
            serde_json::json!({
                "rateLimits": {
                    "primary": {"usedPercent": 10, "windowDurationMins": 300},
                    "secondary": {"usedPercent": 20, "windowDurationMins": 300}
                }
            }),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": 101, "windowDurationMins": 300}}}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": -1, "windowDurationMins": 300}}}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": "10", "windowDurationMins": 300}}}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": 10, "windowDurationMins": 0}}}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": 10, "windowDurationMins": 300, "resetsAt": 1797186829000u64}}}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": 10, "windowDurationMins": 300, "resetsAt": -5}}}),
        ] {
            assert_eq!(
                parse_chatgpt_limits(&bad),
                Err(FetchFailure::Parse),
                "{bad}"
            );
        }
    }

    #[test]
    fn reset_iso_round_trips_with_format_reset_in() {
        assert_eq!(reset_iso(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(
            reset_iso(1_796_810_400).as_deref(),
            Some("2026-12-09T10:00:00Z")
        );
        assert_eq!(
            reset_iso(253_402_300_799).as_deref(),
            Some("9999-12-31T23:59:59Z")
        );
        assert_eq!(reset_iso(253_402_300_800), None);
        assert_eq!(reset_iso(1_797_186_829_000), None);

        let now = 1_796_817_600; // 2026-12-09T12:00:00Z
        let iso = reset_iso(now + 2 * 3600 + 30 * 60).expect("iso");
        assert_eq!(format_reset_in(&iso, now).as_deref(), Some("2h 30m"));
    }
}
