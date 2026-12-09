use super::*;

#[derive(Debug, Clone)]
pub struct FleetClientTarget {
    pub server: String,
    pub token: Option<String>,
    pub tls: Option<TlsClientOptions>,
}

pub(super) fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub(super) fn env_bool(name: &str) -> bool {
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

pub(super) fn extract_rpc_error_code(err: &anyhow::Error) -> Option<i64> {
    let s = err.to_string();
    let idx = s.find("RPC error ")?;
    let rest = &s[idx + "RPC error ".len()..];
    let code_str = rest.split(':').next()?.trim();
    code_str.parse::<i64>().ok()
}

pub(super) fn map_rpc_error_to_exit(err: &anyhow::Error) -> i32 {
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
