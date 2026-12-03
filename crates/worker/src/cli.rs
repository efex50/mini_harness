//! Shared clap arguments for the `worker` and `worker-lite` binaries.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};

use crate::fleet::identity::default_worker_identity_path;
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

    /// Read the activation token from a file and delete that file after the first successful
    /// activation (used by `worker install` systemd units so the secret never lives in the unit).
    #[arg(long = "activation-token-file", value_name = "PATH")]
    pub activation_token_file: Option<PathBuf>,

    /// Accept runtime settings from the admin panel (`worker/configure`); settings persist in
    /// the managed config JSON file and survive restarts.
    #[arg(long = "managed", default_value_t = false)]
    pub managed: bool,

    /// Local ceiling for panel-managed permission changes (default: the worker's --permission).
    #[arg(long = "max-permission", value_enum)]
    pub max_permission: Option<CliPermission>,

    /// Managed settings JSON persisted by `worker/configure` (0600).
    #[arg(long = "managed-config-file", value_name = "PATH")]
    pub managed_config_file: Option<PathBuf>,

    /// Local policy file (TOML/JSON). When set, free exec, shell and file access are denied
    /// unless the policy allows them.
    #[arg(long = "policy-file", value_name = "PATH", env = "MINI_HARNESS_WORKER_POLICY")]
    pub policy_file: Option<PathBuf>,

    /// Directory of trusted `<key_id>.pub` keys for signed remote policy updates
    #[arg(long = "policy-keys-dir", value_name = "DIR", requires = "policy_file")]
    pub policy_keys_dir: Option<PathBuf>,

    /// Local hash-chained audit log (default: worker-audit.jsonl next to the identity file)
    #[arg(long = "audit-log-file", value_name = "PATH")]
    pub audit_log_file: Option<PathBuf>,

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


/// One-command worker installation (U4).
#[derive(Args, Debug, Clone)]
pub struct InstallArgs {
    /// Fleet server address as host[:port]
    #[arg(long, value_name = "HOST[:PORT]")]
    pub server: String,

    /// One-time activation token created in the admin panel (`mht_...`)
    #[arg(long = "activation-token", value_name = "TOKEN")]
    pub activation_token: String,

    /// Full-profile worker (remote shell/upload/control, permission ceiling auto-all)
    #[arg(long, default_value_t = false)]
    pub full: bool,

    /// Print the planned actions and the generated unit without writing anything
    #[arg(long = "dry-run", default_value_t = false)]
    pub dry_run: bool,

    /// Where to copy the worker binary
    #[arg(long = "bin-dir", default_value = "/usr/local/bin")]
    pub bin_dir: PathBuf,

    /// Where to write the systemd unit
    #[arg(long = "systemd-dir", default_value = "/etc/systemd/system")]
    pub systemd_dir: PathBuf,

    /// State directory (identity, activation token, managed config)
    #[arg(long = "state-dir", default_value = "/var/lib/mini_harness")]
    pub state_dir: PathBuf,

    /// Connect to the fleet server with TLS
    #[arg(long, default_value_t = false)]
    pub tls: bool,

    /// Custom CA certificate PEM
    #[arg(long = "tls-ca", value_name = "PATH")]
    pub tls_ca: Option<PathBuf>,

    /// Skip TLS certificate verification (dev/testing only)
    #[arg(long = "tls-insecure", default_value_t = false)]
    pub tls_insecure: bool,
}

/// Remove an installed worker (U4).
#[derive(Args, Debug, Clone)]
pub struct UninstallArgs {
    /// Print the planned removals without deleting anything
    #[arg(long = "dry-run", default_value_t = false)]
    pub dry_run: bool,

    #[arg(long = "bin-dir", default_value = "/usr/local/bin")]
    pub bin_dir: PathBuf,

    #[arg(long = "systemd-dir", default_value = "/etc/systemd/system")]
    pub systemd_dir: PathBuf,

    #[arg(long = "state-dir", default_value = "/var/lib/mini_harness")]
    pub state_dir: PathBuf,
}

/// Create an offline policy signing key.
#[derive(Args, Debug, Clone)]
pub struct PolicyKeygenArgs {
    #[arg(long = "key-id")]
    pub key_id: String,

    #[arg(long = "out-dir", default_value = ".")]
    pub out_dir: PathBuf,
}

/// Sign a policy file for `worker/policy_update`.
#[derive(Args, Debug, Clone)]
pub struct PolicySignArgs {
    /// Private key file from `policy-keygen`
    #[arg(long)]
    pub key: PathBuf,

    /// Defaults to the key file name without extension
    #[arg(long = "key-id")]
    pub key_id: Option<String>,

    /// Target worker id
    #[arg(long = "worker-id")]
    pub worker_id: String,

    /// Policy file; its `serial` must be higher than the worker's current one
    #[arg(long)]
    pub policy: PathBuf,

    #[arg(long = "ttl-secs", default_value_t = 3600)]
    pub ttl_secs: u64,
}

/// `worker install` / `worker uninstall` subcommands (both the standalone worker binaries and
/// the `mini_harness worker ...` facade accept these).
#[derive(Subcommand, Debug, Clone)]
pub enum WorkerSubcommand {
    /// Install this binary as a systemd worker service and enroll it
    Install(InstallArgs),
    /// Stop and remove the worker service, binary and state files
    Uninstall(UninstallArgs),
    /// Create an Ed25519 policy signing key (run offline)
    PolicyKeygen(PolicyKeygenArgs),
    /// Sign a worker policy into an update envelope (run offline)
    PolicySign(PolicySignArgs),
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
        let permission: PermissionMode = self.permission.into();
        let max_permission = self.max_permission.map(Into::into).unwrap_or(permission);
        let managed_config_file = self.managed_config_file.or_else(|| {
            self.managed.then(|| {
                let base = self
                    .identity_file
                    .clone()
                    .unwrap_or_else(default_worker_identity_path);
                base.parent()
                    .map(|p| p.join("worker-managed.json"))
                    .unwrap_or_else(|| PathBuf::from("worker-managed.json"))
            })
        });
        let activation_token = match self.activation_token {
            Some(t) => Some(t),
            None => self
                .activation_token_file
                .as_deref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
        };
        Ok(WorkerConfig {
            server: normalize_server_addr(&raw_server),
            token: self.token,
            activation_token,
            activation_token_file: self.activation_token_file,
            identity_file: self.identity_file,
            worker_name: self.name,
            rotate_key: self.rotate_key,
            reactivate: self.reactivate,
            tls,
            id: self.id.unwrap_or_else(default_worker_id),
            tags: self.tag,
            cwd: self.cwd,
            permission,
            managed: self.managed,
            max_permission,
            managed_config_file,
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
            policy_file: self.policy_file,
            policy_keys_dir: self.policy_keys_dir,
            audit_log_file: self.audit_log_file,
        })
    }
}
