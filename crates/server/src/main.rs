use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use clap::{Parser, Subcommand, ValueEnum};

use server::admin::agent::AdminAgentConfig;
use server::admin::{AdminServerConfig, ShellRecording, run_admin_server};
use server::config::BackendPreset;
use server::fleet::audit::default_audit_path_for;
use server::fleet::proto::FleetServerConfig;
use server::fleet::server::FleetState;
use server::fleet::tokens::TokenStore;
use server::remote::{DEFAULT_IDLE_RELEASE_SECS, ServerConfig, run_server_with_state};
use server::tls::{TlsClientOptions, TlsServerOptions, generate_self_signed_cert};

const DEFAULT_SERVER_PORT: u16 = 7878;
const DEFAULT_ADMIN_PORT: u16 = 7879;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliShellRecording {
    Off,
    Optional,
    Required,
}

impl From<CliShellRecording> for ShellRecording {
    fn from(v: CliShellRecording) -> Self {
        match v {
            CliShellRecording::Off => Self::Off,
            CliShellRecording::Optional => Self::Optional,
            CliShellRecording::Required => Self::Required,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "server",
    version,
    about = "Fleet/ACP bridge server with admin web UI"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Start the fleet/ACP bridge server (optionally with the admin web UI)
    Serve {
        #[arg(long, short = 'l', default_value = "127.0.0.1:7878")]
        listen: String,
        #[arg(long)]
        cmd: Option<String>,
        #[arg(long, env = "MINI_HARNESS_TOKEN")]
        token: Option<String>,
        #[arg(long, env = "MINI_HARNESS_WORKER_TOKEN")]
        worker_token: Option<String>,
        #[arg(long, env = "MINI_HARNESS_CTL_TOKEN")]
        ctl_token: Option<String>,
        #[arg(long, default_value_t = 8usize)]
        max_acp: usize,
        /// Idle seconds after which a `connect` client releases its ACP slot (0 = never)
        #[arg(long, default_value_t = DEFAULT_IDLE_RELEASE_SECS)]
        remote_idle_release_secs: u64,
        #[arg(long, default_value_t = false)]
        allow_agent_tools: bool,
        #[arg(long = "tls-cert", value_name = "PATH", env = "MINI_HARNESS_TLS_CERT")]
        tls_cert: Option<PathBuf>,
        #[arg(long = "tls-key", value_name = "PATH", env = "MINI_HARNESS_TLS_KEY")]
        tls_key: Option<PathBuf>,
        #[arg(
            long = "admin-listen",
            value_name = "ADDR",
            env = "MINI_HARNESS_ADMIN_LISTEN"
        )]
        admin_listen: Option<String>,
        #[arg(long = "admin-token", env = "MINI_HARNESS_ADMIN_TOKEN")]
        admin_token: Option<String>,
        #[arg(long = "admin-host", value_name = "HOST")]
        admin_host: Vec<String>,
        #[arg(long = "admin-insecure", default_value_t = false)]
        admin_insecure: bool,
        #[arg(
            long = "token-store",
            value_name = "PATH",
            env = "MINI_HARNESS_TOKEN_STORE"
        )]
        token_store: Option<PathBuf>,
        #[arg(
            long = "audit-log",
            value_name = "PATH",
            conflicts_with = "no_audit_log"
        )]
        audit_log: Option<PathBuf>,
        #[arg(long = "no-audit-log", default_value_t = false)]
        no_audit_log: bool,
        #[arg(long = "admin-agent-autoapprove", default_value_t = false)]
        admin_agent_autoapprove: bool,
        #[arg(long = "require-worker-approval", default_value_t = false)]
        require_worker_approval: bool,
        #[arg(long = "disable-legacy-worker-token", default_value_t = false)]
        disable_legacy_worker_token: bool,
        #[arg(long = "shell-recording", value_enum, default_value_t = CliShellRecording::Optional)]
        shell_recording: CliShellRecording,
        #[arg(long = "shell-record-input", default_value_t = false)]
        shell_record_input: bool,
    },
    /// Generate a self-signed TLS certificate and key
    TlsKeygen {
        #[arg(long, default_value = "./certs")]
        out_dir: PathBuf,
        #[arg(long = "san")]
        sans: Vec<String>,
    },
}

fn normalize_port_addr(raw: &str, default_port: u16) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return format!("127.0.0.1:{default_port}");
    }
    if t.starts_with('[') {
        return if t.contains("]:") {
            t.to_string()
        } else {
            format!("{t}:{default_port}")
        };
    }
    if t.matches(':').count() > 1 {
        return format!("[{t}]:{default_port}");
    }
    if t.contains(':') {
        t.to_string()
    } else {
        format!("{t}:{default_port}")
    }
}

fn loopback_connect_addr(listen: &str) -> String {
    if let Ok(sock) = listen.parse::<SocketAddr>()
        && sock.ip().is_unspecified()
    {
        return match sock {
            SocketAddr::V4(v) => format!("127.0.0.1:{}", v.port()),
            SocketAddr::V6(v) => format!("[::1]:{}", v.port()),
        };
    }
    listen.to_string()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::TlsKeygen { out_dir, sans } => {
            let cert = out_dir.join("server.crt");
            let key = out_dir.join("server.key");
            generate_self_signed_cert(&sans, &cert, &key)?;
            println!(
                "Certificate: {}\nPrivate key: {}",
                cert.display(),
                key.display()
            );
            Ok(())
        }
        Command::Serve {
            listen,
            cmd,
            token,
            worker_token,
            ctl_token,
            max_acp,
            remote_idle_release_secs,
            allow_agent_tools,
            tls_cert,
            tls_key,
            admin_listen,
            admin_token,
            admin_host,
            admin_insecure,
            token_store,
            audit_log,
            no_audit_log,
            admin_agent_autoapprove,
            require_worker_approval,
            disable_legacy_worker_token,
            shell_recording,
            shell_record_input,
        } => {
            if worker_token.is_some() && disable_legacy_worker_token {
                bail!("cannot pass both --worker-token and --disable-legacy-worker-token");
            }
            let tls = match (tls_cert, tls_key) {
                (Some(cert_path), Some(key_path)) => Some(TlsServerOptions {
                    cert_path,
                    key_path,
                }),
                (None, None) => None,
                _ => bail!("both --tls-cert and --tls-key must be provided together"),
            };
            let default_backend = if cmd.is_some() {
                BackendPreset::Custom
            } else {
                BackendPreset::Agy
            };
            let token_store = token_store.or_else(|| {
                admin_listen
                    .as_ref()
                    .map(|_| TokenStore::default_token_store_path())
            });
            let audit_log_path = if no_audit_log {
                None
            } else {
                audit_log.or_else(|| token_store.as_deref().map(default_audit_path_for))
            };
            let fleet = FleetServerConfig {
                worker_token,
                ctl_token,
                token_store_path: token_store,
                audit_log_path,
                max_acp,
                require_worker_approval,
                disable_legacy_worker_token,
                ..FleetServerConfig::default()
            };
            let cfg = ServerConfig {
                listen: normalize_port_addr(&listen, DEFAULT_SERVER_PORT),
                token,
                default_backend,
                custom_cmd: cmd,
                allow_agent_tools,
                fleet,
                tls,
                idle_release: Duration::from_secs(remote_idle_release_secs),
            };
            let state = Arc::new(FleetState::try_new(cfg.fleet.clone(), cfg.token.clone())?);
            let Some(raw_admin) = admin_listen else {
                return run_server_with_state(cfg, state).await;
            };
            let fleet_tls = cfg.tls.as_ref().map(|t| TlsClientOptions {
                enabled: true,
                ca_cert: Some(t.cert_path.clone()),
                server_name: None,
                insecure_skip_verify: true,
            });
            let admin_cfg = AdminServerConfig {
                listen: normalize_port_addr(&raw_admin, DEFAULT_ADMIN_PORT),
                admin_token,
                extra_hosts: admin_host,
                tls: cfg.tls.clone(),
                insecure_non_loopback: admin_insecure,
                step_up_window: None,
                agent_cfg: AdminAgentConfig {
                    default_backend: cfg.default_backend,
                    custom_cmd: cfg.custom_cmd.clone(),
                    fleet_addr: loopback_connect_addr(&cfg.listen),
                    fleet_tls,
                    autoapprove: admin_agent_autoapprove,
                },
                shell_recording: shell_recording.into(),
                shell_record_input,
            };
            let admin_core = state.admin_core();
            tokio::try_join!(
                run_server_with_state(cfg, state),
                run_admin_server(admin_cfg, admin_core),
            )?;
            Ok(())
        }
    }
}
