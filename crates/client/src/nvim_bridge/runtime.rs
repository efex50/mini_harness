use super::*;

// ---------------------------------------------------------------------------
// I/O tasks
// ---------------------------------------------------------------------------

/// Reads one newline-terminated line, discarding (and reporting) lines over the cap.
pub(super) async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> std::io::Result<Inbound> {
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            // A final line without newline is incomplete; drop it.
            return Ok(Inbound::Eof);
        }
        let newline = chunk.iter().position(|&b| b == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if !oversized {
            if line.len() + take > MAX_LINE_BYTES {
                oversized = true;
                line = Vec::new();
            } else {
                line.extend_from_slice(&chunk[..take]);
            }
        }
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(if oversized {
                Inbound::Oversized
            } else {
                Inbound::Line(line)
            });
        }
    }
}

pub(super) async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut rx: mpsc::Receiver<Value>,
) {
    while let Some(msg) = rx.recv().await {
        let Ok(mut bytes) = serde_json::to_vec(&msg) else {
            continue;
        };
        bytes.push(b'\n');
        let mut written = writer.write_all(&bytes).await;
        if written.is_ok() {
            written = writer.flush().await;
        }
        if let Err(err) = written {
            tracing::warn!(target: "mh::bridge::io", "cannot write to the UI: {err}");
            break;
        }
    }
}

pub struct BridgeHandle {
    /// Feeds background events into the actor.
    pub inbound: mpsc::Sender<Inbound>,
    pub task: JoinHandle<ExitReason>,
}

/// Starts the reader, writer and actor tasks over the given streams.
pub fn start<R, W>(reader: R, writer: W, cfg: BridgeConfig) -> anyhow::Result<BridgeHandle>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (inbound_tx, inbound_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (out_tx, out_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let actor = UiActor::new(cfg, inbound_tx.clone())?;
    let reader_tx = inbound_tx.clone();
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        loop {
            let msg = match read_line(&mut reader).await {
                Ok(msg) => msg,
                Err(err) => {
                    tracing::warn!(target: "mh::bridge::io", "cannot read from the UI: {err}");
                    Inbound::Eof
                }
            };
            let eof = matches!(msg, Inbound::Eof);
            if reader_tx.send(msg).await.is_err() || eof {
                break;
            }
        }
    });
    let writer_task = tokio::spawn(write_loop(writer, out_rx));
    let task = tokio::spawn(async move {
        let reason = actor.run(inbound_rx, out_tx).await;
        reader_task.abort();
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, writer_task).await;
        reason
    });
    Ok(BridgeHandle {
        inbound: inbound_tx,
        task,
    })
}

// ---------------------------------------------------------------------------
// CLI entry points
// ---------------------------------------------------------------------------

/// Set by `ui --debug-cinema` for the bridge it starts.
pub const SCREEN_RECORDED_ENV: &str = "MINI_HARNESS_SCREEN_RECORDED";

/// Options accepted by `nvim-bridge` (and by `ui`, which forwards them).
#[derive(Parser, Debug, Clone)]
#[command(name = "nvim-bridge", about = "JSON-RPC bridge used by the Neovim UI")]
pub struct BridgeArgs {
    /// ACP backend (agy, claude, ...)
    #[arg(long)]
    pub backend: Option<String>,
    /// Custom ACP agent command
    #[arg(long)]
    pub cmd: Option<String>,
    #[arg(long)]
    pub model: Option<String>,
    #[arg(long)]
    pub reasoning: Option<String>,
    /// auto-read | plan | ask | auto-all
    #[arg(long, default_value = "auto-read")]
    pub permission: String,
    #[arg(long, default_value = ".")]
    pub cwd: PathBuf,
    /// Remote ACP bridge server (token from MINI_HARNESS_TOKEN)
    #[arg(long)]
    pub server: Option<String>,
    /// Like `connect HOST`: use a remote ACP agent while tools stay in the local workspace
    #[arg(long, value_name = "HOST[:PORT]", conflicts_with_all = ["server", "no_connect"])]
    pub connect: Option<String>,
    /// Attach the first tab to the server's main agent (token from MINI_HARNESS_MAIN_TOKEN)
    #[arg(long, value_name = "HOST[:PORT]")]
    pub main: Option<String>,
    /// Use TLS for --connect / --server / --main
    #[arg(long)]
    pub tls: bool,
    /// Skip certificate verification for --connect / --server / --main (dev/testing only)
    #[arg(long = "tls-insecure")]
    pub tls_insecure: bool,
    /// Fleet server (defaults to --server, MINI_HARNESS_SERVER, then 127.0.0.1:7878)
    #[arg(long)]
    pub fleet_server: Option<String>,
    /// Admin HTTP(S) API base URL (Bearer token comes from env/auth file, never argv)
    #[arg(long = "admin-url", value_name = "URL", env = "MINI_HARNESS_ADMIN_URL")]
    pub admin_url: Option<String>,
    /// Custom CA certificate PEM for Admin HTTPS / remote TLS
    #[arg(long = "tls-ca", value_name = "PATH", env = "MINI_HARNESS_TLS_CA")]
    pub tls_ca: Option<PathBuf>,
    /// Override TLS SNI server name for Admin HTTPS / remote TLS
    #[arg(
        long = "tls-server-name",
        value_name = "HOST",
        env = "MINI_HARNESS_TLS_SERVER_NAME"
    )]
    pub tls_server_name: Option<String>,
    /// Skip TLS certificate verification for Admin HTTPS (dev/testing only)
    #[arg(long = "admin-insecure", default_value_t = false)]
    pub admin_insecure: bool,
    #[arg(long)]
    pub allow_agent_tools: bool,
    /// Restrict available harness tools to a named toolset
    #[arg(long, value_enum)]
    pub toolset: Option<Toolset>,
    /// Comma-separated list of harness tools, groups, or toolsets
    #[arg(long, value_name = "SPEC")]
    pub tools: Option<String>,
    #[arg(long)]
    pub allow_outside_workspace: bool,
    #[arg(long)]
    pub show_thoughts: bool,
    #[arg(long)]
    pub no_history: bool,
    /// Do not open an agent session
    #[arg(long)]
    pub no_connect: bool,
    /// Do not contact a fleet server
    #[arg(long)]
    pub no_fleet: bool,
    /// Refuse switching to auto-all from the UI
    #[arg(long)]
    pub deny_auto_all: bool,
    /// Network policy for local sessions (off | ask | on; local UI defaults to ask)
    #[arg(long)]
    pub net: Option<String>,
    /// Run a line-oriented command shell on a fleet worker instead of the bridge
    #[arg(long, value_name = "WORKER_ID")]
    pub shell: Option<String>,
}

impl BridgeArgs {
    pub fn parse_args(args: &[String]) -> Result<Self, clap::Error> {
        Self::try_parse_from(std::iter::once("nvim-bridge").chain(args.iter().map(String::as_str)))
    }

    pub(super) fn fleet_target(&self) -> FleetClientTarget {
        resolve_fleet_client_target(
            self.fleet_server.as_deref().or(self.server.as_deref()),
            None,
            None,
        )
    }

    pub(super) fn acp_server(&self) -> Option<&str> {
        self.connect.as_deref().or(self.server.as_deref())
    }

    /// TLS for the ACP and main connections; the environment applies when no flag is given.
    pub(super) fn remote_tls_options(&self) -> Option<TlsClientOptions> {
        let flagged = self.tls
            || self.tls_insecure
            || self.tls_ca.is_some()
            || self.tls_server_name.is_some();
        if !flagged {
            return crate::fleet::ctl::tls_options_from_env();
        }
        Some(TlsClientOptions {
            enabled: true,
            ca_cert: self.tls_ca.clone(),
            server_name: self.tls_server_name.clone(),
            insecure_skip_verify: self.tls_insecure,
        })
    }

    pub(super) fn admin_tls_options(&self) -> TlsClientOptions {
        // With a remote TLS connection, the CA and SNI flags are not meant for a plain-HTTP
        // admin URL, which would reject them.
        let shared_with_remote = (self.connect.is_some() || self.main.is_some())
            && self
                .admin_url
                .as_deref()
                .is_some_and(|url| url.starts_with("http://"));
        TlsClientOptions {
            enabled: false,
            ca_cert: self.tls_ca.clone().filter(|_| !shared_with_remote),
            server_name: self.tls_server_name.clone().filter(|_| !shared_with_remote),
            insecure_skip_verify: self.admin_insecure,
        }
    }

    /// Validates options in the `ui` launcher without consuming one-shot auth files.
    pub fn validate_for_launch(&self) -> anyhow::Result<()> {
        let permission = PermissionMode::parse(&self.permission).with_context(|| {
            format!(
                "invalid --permission `{}`; use auto-read, plan, ask or auto-all",
                self.permission
            )
        })?;
        if permission == PermissionMode::AutoAll && self.deny_auto_all {
            bail!("--permission auto-all conflicts with --deny-auto-all; drop one of them");
        }
        resolve_allowed_tools(self.toolset, self.tools.as_deref(), Toolset::Interactive)?;
        if let Some(backend) = self.backend.as_deref() {
            parse_backend_name(backend)?;
        }
        if let Some(net) = self.net.as_deref() {
            net.parse::<NetPolicy>()
                .with_context(|| format!("invalid --net `{net}`; use off, ask or on"))?;
        }
        if let Some(url) = self.admin_url.as_deref() {
            let dummy = crate::admin_http::AdminSecret::new("validation_placeholder")?;
            AdminHttpClient::new(url, dummy, self.admin_tls_options())?;
        }
        Ok(())
    }

    pub fn into_config(self) -> anyhow::Result<BridgeConfig> {
        let permission = PermissionMode::parse(&self.permission).with_context(|| {
            format!(
                "invalid --permission `{}`; use auto-read, plan, ask or auto-all",
                self.permission
            )
        })?;
        if permission == PermissionMode::AutoAll && self.deny_auto_all {
            bail!("--permission auto-all conflicts with --deny-auto-all; drop one of them");
        }
        let allowed_tools =
            resolve_allowed_tools(self.toolset, self.tools.as_deref(), Toolset::Interactive)?;
        let preset = self
            .backend
            .as_deref()
            .map(parse_backend_name)
            .transpose()?;
        let fleet = (!self.no_fleet).then(|| self.fleet_target());
        let admin_tls = self.admin_tls_options();
        let admin = match self.admin_url.as_deref() {
            Some(url) => Some(Arc::new(AdminHttpClient::from_env(url, admin_tls)?)),
            None => None,
        };
        let main = match self.main.as_deref() {
            Some(host) => Some(crate::main_client::MainTarget::new(
                host,
                crate::main_client::resolve_main_secret()?,
                self.remote_tls_options(),
            )),
            None => None,
        };
        let remote_tls = self.remote_tls_options();
        let remote_addr = self
            .acp_server()
            .map(crate::fleet::ctl::normalize_fleet_server_addr);
        let session = if self.no_connect {
            None
        } else {
            let guard = WorkspaceGuard::new(self.cwd, self.allow_outside_workspace)?;
            let backend = if self.cmd.is_some() {
                BackendPreset::Custom
            } else {
                preset.unwrap_or(BackendPreset::Agy)
            };
            let remote = remote_addr.is_some();
            if !remote {
                let net_policy = match self.net.as_deref() {
                    Some(raw) => raw
                        .parse::<NetPolicy>()
                        .with_context(|| format!("invalid --net `{raw}`; use off, ask or on"))?,
                    None => NetPolicy::Ask,
                };
                guard.scope().set_net_policy(net_policy);
            }
            let config = HarnessConfig {
                backend,
                custom_cmd: self.cmd,
                cwd: guard.root().to_path_buf(),
                model: self.model,
                reasoning: self.reasoning,
                permission,
                allow_agent_tools: self.allow_agent_tools,
                allow_outside_workspace: self.allow_outside_workspace,
                show_thoughts: self.show_thoughts,
                disable_mcp: false,
                resume_session: None,
                persist_history: !self.no_history,
                allowed_tools: Some(allowed_tools),
                account: None,
                role_fallback: None,
            };
            Some(SessionSpec {
                config,
                guard,
                remote_addr,
                remote_token: remote
                    .then(|| std::env::var("MINI_HARNESS_TOKEN").ok())
                    .flatten(),
                remote_tls,
                remote_backend_override: preset,
            })
        };
        Ok(BridgeConfig {
            session,
            fleet,
            admin,
            allow_auto_all: !self.deny_auto_all,
            main,
            screen_recorded: std::env::var_os(SCREEN_RECORDED_ENV).is_some(),
            ..BridgeConfig::default()
        })
    }
}

/// `$XDG_STATE_HOME/mini_harness/bridge-stderr.log`, creating the directory.
#[cfg(unix)]
pub(super) fn crash_log_path() -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let dir = absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|h| h.join(".local/state")))?
        .join("mini_harness");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .ok()?;
    Some(dir.join("bridge-stderr.log"))
}

/// Takes exclusive ownership of the process stdout. Stray writes to fd 1 and 2 become log
/// records, and stderr is also appended to the crash log.
#[cfg(unix)]
pub(super) fn exclusive_stdout() -> anyhow::Result<tokio::fs::File> {
    use harness_diag::stdio_guard;
    let stdout = stdio_guard::take_stdout().context("failed to duplicate stdout")?;
    stdio_guard::redirect_stdout_to_logger().context("failed to redirect stdout")?;
    // An unusable crash log must not stop the bridge.
    if stdio_guard::redirect_stderr_to_logger(crash_log_path()).is_err() {
        stdio_guard::redirect_stderr_to_logger(None).context("failed to redirect stderr")?;
    }
    Ok(tokio::fs::File::from_std(stdout))
}

#[cfg(not(unix))]
pub(super) fn exclusive_stdout() -> anyhow::Result<tokio::io::Stdout> {
    Ok(tokio::io::stdout())
}

/// Entry point of the `nvim-bridge` subcommand.
pub async fn run_from_args(args: &[String]) -> anyhow::Result<()> {
    let args = BridgeArgs::parse_args(args).unwrap_or_else(|e| e.exit());
    if let Some(worker) = args.shell.clone() {
        return run_worker_shell(&args.fleet_target(), &worker).await;
    }
    let mut cfg = args.into_config()?;
    // The subscriber must exist before output is redirected into it.
    let diag = crate::diag::init_global();
    let stdout = exclusive_stdout()?;
    if let Some(diag) = diag {
        harness_diag::install_panic_hook(diag.store.clone(), || {});
        cfg.capture = Some(diag.capture);
        cfg.logs = Some(diag.store);
    }
    let handle = start(tokio::io::stdin(), stdout, cfg)?;
    let reason = handle.task.await.context("bridge actor failed")?;
    if reason == ExitReason::WriterClosed {
        // The blocking stdin read cannot be cancelled; do not wait for it.
        std::process::exit(0);
    }
    Ok(())
}

/// Minimal remote command loop over `fleet/exec` (not a PTY: no state between commands).
#[allow(clippy::print_stdout)]
pub(super) async fn run_worker_shell(
    target: &FleetClientTarget,
    worker: &str,
) -> anyhow::Result<()> {
    validate_worker_id(worker)?;
    println!("{worker}: one command per line (no PTY, `cd` does not persist). `exit` quits.");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("{worker}$ ");
        std::io::Write::flush(&mut std::io::stdout())?;
        let Some(line) = lines.next_line().await? else {
            break;
        };
        match line.trim() {
            "" => continue,
            "exit" | "quit" => break,
            command => {
                run_fleet_exec(
                    &target.server,
                    target.token.clone(),
                    target.tls.clone(),
                    worker.to_string(),
                    command.to_string(),
                    None,
                    60_000,
                    1,
                    OutputFormat::Block,
                )
                .await;
            }
        }
    }
    Ok(())
}
