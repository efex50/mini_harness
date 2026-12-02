//! Shared clap arguments for the `worker` and `worker-lite` binaries.

use std::path::PathBuf;

use clap::{Args, ValueEnum};

use crate::fleet::worker::{WorkerConfig, default_worker_id};
use crate::permission::PermissionMode;
use crate::tls::TlsClientOptions;

const DEFAULT_SERVER_PORT: u16 = 7878;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliPermission {
    #[value(name = "auto-read")]
    AutoRead,
    Plan,
    Ask,
    #[value(name = "auto-all")]
    AutoAll,
}

impl From<CliPermission> for PermissionMode {
    fn from(value: CliPermission) -> Self {
        match value {
            CliPermission::AutoRead => PermissionMode::AutoRead,
            CliPermission::Plan => PermissionMode::Plan,
            CliPermission::Ask => PermissionMode::Ask,
            CliPermission::AutoAll => PermissionMode::AutoAll,
        }
    }
}

/// Add the default port when `raw` has none (handles bare IPv6 / bracketed IPv6).
pub fn normalize_server_addr(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return format!("127.0.0.1:{DEFAULT_SERVER_PORT}");
    }
    if trimmed.starts_with('[') {
        return if trimmed.contains("]:") {
            trimmed.to_string()
        } else {
            format!("{trimmed}:{DEFAULT_SERVER_PORT}")
        };
    }
    if trimmed.matches(':').count() > 1 {
        return format!("[{trimmed}]:{DEFAULT_SERVER_PORT}");
    }
    if trimmed.contains(':') {
        trimmed.to_string()
    } else {
        format!("{trimmed}:{DEFAULT_SERVER_PORT}")
    }
}

#[derive(Args, Debug, Clone)]
pub struct WorkerArgs {
    /// Server address as host[:port] (port defaults to 7878)
    #[arg(value_name = "HOST[:PORT]", conflicts_with = "server_flag")]
    pub server_pos: Option<String>,

    /// Server address as host[:port] (alias for positional HOST[:PORT])
    #[arg(
        short = 's',
        long = "server",
        value_name = "HOST[:PORT]",
        env = "MINI_HARNESS_SERVER"
    )]
    pub server_flag: Option<String>,

    #[arg(long, env = "MINI_HARNESS_WORKER_TOKEN")]
    pub token: Option<String>,

    /// One-time or multi-use worker activation token (`mht_...`)
    #[arg(long = "activation-token", env = "MINI_HARNESS_ACTIVATION_TOKEN")]
    pub activation_token: Option<String>,

    /// Path to persisted Ed25519 worker identity file
    #[arg(
        long = "identity-file",
        value_name = "PATH",
        env = "MINI_HARNESS_WORKER_IDENTITY"
    )]
    pub identity_file: Option<PathBuf>,

    /// Human-readable worker name hint sent during activation
    #[arg(long = "name")]
    pub name: Option<String>,

    #[arg(long = "rotate-key", default_value_t = false)]
    pub rotate_key: bool,

    #[arg(long = "reactivate", default_value_t = false)]
    pub reactivate: bool,

    /// Enable TLS for server connection
    #[arg(long, env = "MINI_HARNESS_TLS", default_value_t = false)]
    pub tls: bool,

    /// Custom CA certificate PEM
    #[arg(long = "tls-ca", value_name = "PATH", env = "MINI_HARNESS_TLS_CA")]
    pub tls_ca: Option<PathBuf>,

    /// Override TLS SNI hostname
    #[arg(
        long = "tls-server-name",
        value_name = "HOST",
        env = "MINI_HARNESS_TLS_SERVER_NAME"
    )]
    pub tls_server_name: Option<String>,

    /// Skip TLS certificate verification (dev/testing only)
    #[arg(
        long = "tls-insecure",
        env = "MINI_HARNESS_TLS_INSECURE",
        default_value_t = false
    )]
    pub tls_insecure: bool,

    #[arg(long)]
    pub id: Option<String>,

    #[arg(long = "tag")]
    pub tag: Vec<String>,

    #[arg(long, default_value = ".")]
    pub cwd: PathBuf,

    #[arg(long, value_enum, default_value_t = CliPermission::AutoRead)]
    pub permission: CliPermission,

    #[arg(long, default_value_t = false)]
    pub allow_outside_workspace: bool,

    #[arg(long)]
    pub allow_tools: Option<String>,

    #[arg(long, default_value_t = false)]
    pub no_prompt: bool,

    /// Let the fleet server drain/undrain/shutdown/restart this worker remotely
    #[arg(long = "allow-remote-control", default_value_t = false)]
    pub allow_remote_control: bool,

    /// Allow interactive PTY shells (only effective with the `shell-pty` feature)
    #[arg(long = "allow-remote-shell", default_value_t = false)]
    pub allow_remote_shell: bool,

    /// Allow the fleet admin to upload files into this worker's workspace
    #[arg(long = "allow-remote-upload", default_value_t = false)]
    pub allow_remote_upload: bool,

    #[arg(long = "max-shells", default_value_t = 2)]
    pub max_shells: usize,

    #[arg(long = "shell-idle-secs", default_value_t = 900)]
    pub shell_idle_secs: u64,

    #[arg(long = "shell-max-secs", default_value_t = 0)]
    pub shell_max_secs: u64,

    #[arg(long, default_value_t = 1)]
    pub max_tasks: usize,

    #[arg(long, default_value_t = 8)]
    pub max_inflight: usize,

    #[arg(long, default_value_t = 1800)]
    pub max_task_secs: u64,

    #[arg(long = "approval-timeout-secs", default_value_t = 120)]
    pub approval_timeout_secs: u64,

    #[arg(long = "no-history", default_value_t = false)]
    pub no_history: bool,
}

impl WorkerArgs {
    pub fn into_config(self) -> anyhow::Result<WorkerConfig> {
        let raw_server = self.server_pos.or(self.server_flag).ok_or_else(|| {
            anyhow::anyhow!(
                "missing server address (usage: <bin> <host[:port]> or --server <host[:port]>)"
            )
        })?;
        let tls = {
            let opts = TlsClientOptions {
                enabled: self.tls,
                ca_cert: self.tls_ca,
                server_name: self.tls_server_name,
                insecure_skip_verify: self.tls_insecure,
            };
            if opts.is_enabled() { Some(opts) } else { None }
        };
        let allow_tools = self.allow_tools.map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        });
        Ok(WorkerConfig {
            server: normalize_server_addr(&raw_server),
            token: self.token,
            activation_token: self.activation_token,
            identity_file: self.identity_file,
            worker_name: self.name,
            rotate_key: self.rotate_key,
            reactivate: self.reactivate,
            tls,
            id: self.id.unwrap_or_else(default_worker_id),
            tags: self.tag,
            cwd: self.cwd,
            permission: self.permission.into(),
            allow_outside_workspace: self.allow_outside_workspace,
            allow_tools,
            allow_prompt: !self.no_prompt,
            max_tasks: self.max_tasks,
            max_inflight: self.max_inflight,
            max_task_secs: self.max_task_secs,
            approval_timeout_secs: self.approval_timeout_secs,
            persist_history: !self.no_history,
            allow_remote_control: self.allow_remote_control,
            allow_remote_shell: self.allow_remote_shell,
            allow_remote_upload: self.allow_remote_upload,
            max_shells: self.max_shells,
            shell_idle_secs: self.shell_idle_secs,
            shell_max_secs: self.shell_max_secs,
        })
    }
}
