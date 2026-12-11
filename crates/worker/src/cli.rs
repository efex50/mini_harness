//! Shared clap arguments for the `worker` and `worker-lite` binaries.

use std::path::PathBuf;

use anyhow::Context as _;
use clap::{Args, Subcommand, ValueEnum};
use harness_core::kvkk::{ACCESS_LOG_FILE_NAME, LocalAccessLog};

use crate::fleet::identity::default_worker_identity_path;
use crate::fleet::proto::{PortAllowlist, b64_decode};
use crate::fleet::worker::{
    MaxProjectEscape, WorkerConfig, default_access_log_path, default_worker_id,
};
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
    #[arg(
        long = "policy-file",
        value_name = "PATH",
        env = "MINI_HARNESS_WORKER_POLICY"
    )]
    pub policy_file: Option<PathBuf>,

    /// Directory of trusted `<key_id>.pub` keys for signed remote policy updates
    #[arg(long = "policy-keys-dir", value_name = "DIR", requires = "policy_file")]
    pub policy_keys_dir: Option<PathBuf>,

    /// Local hash-chained audit log (default: worker-audit.jsonl next to the identity file)
    #[arg(long = "audit-log-file", value_name = "PATH")]
    pub audit_log_file: Option<PathBuf>,

    /// Persisted running-task journal used to report interrupted tasks after a restart
    #[arg(long = "running-tasks-file", value_name = "PATH")]
    pub running_tasks_file: Option<PathBuf>,

    /// Trusted Ed25519 update public key as base64 (repeatable; empty = compiled-in keys)
    #[arg(long = "update-pubkey", value_name = "BASE64")]
    pub update_pubkey: Vec<String>,

    /// Refuse signed self-update requests
    #[arg(long = "no-self-update", default_value_t = false)]
    pub no_self_update: bool,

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

    /// Pair this worker with the server via a one-time device code (requires TLS; no secret in CLI)
    #[arg(long = "pair", default_value_t = false)]
    pub pair: bool,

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

    /// How far a project task may be granted access to other paths inside --cwd
    #[arg(long = "max-project-escape", value_enum, default_value_t = MaxProjectEscape::None)]
    pub max_project_escape: MaxProjectEscape,

    /// Let project (subdir) tasks spawn subagents
    #[arg(long = "allow-task-subagents", default_value_t = false)]
    pub allow_task_subagents: bool,

    /// Let the server run a project (subdir) task in auto-all, above --permission
    #[arg(long = "allow-project-auto-all", default_value_t = false)]
    pub allow_project_auto_all: bool,

    /// Comma-separated tool names, group names (e.g. `workspace-read`, `workspace`, `exec`),
    /// or toolset names (e.g. `worker`, `read-only`).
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

    /// Maximum prompt task duration in seconds (0 = unlimited; caps per-task timeout when > 0)
    #[arg(long, default_value_t = 0)]
    pub max_task_secs: u64,

    #[arg(long = "approval-timeout-secs", default_value_t = 120)]
    pub approval_timeout_secs: u64,

    /// Resumed sessions idle longer than this start fresh from a checkpoint (0 disables).
    #[arg(long = "resume-stale-ttl-secs", default_value_t = 172_800)]
    pub resume_stale_ttl_secs: u64,

    #[arg(long = "no-history", default_value_t = false)]
    pub no_history: bool,

    /// Loopback ports the fleet server may tunnel to, e.g. `5900,3389,8080-8090` (default: off)
    #[arg(long = "allow-port-forward", value_name = "PORTS")]
    pub allow_port_forward: Option<String>,

    /// Allow desktop ports (5900, 3389) without asking the logged-in user. Local flag only.
    #[arg(long = "allow-unattended-desktop", default_value_t = false)]
    pub allow_unattended_desktop: bool,

    /// Consent prompt / indicator / notification hook (see MH_CONSENT_EVENT); without it the
    /// worker asks on its terminal and denies when headless
    #[arg(long = "desktop-consent-cmd", value_name = "CMD")]
    pub desktop_consent_cmd: Option<String>,

    /// KVKK policy JSON: disclosure_notice, retention_days, require_consent, recording_enabled
    #[arg(long = "kvkk-policy-file", value_name = "PATH")]
    pub kvkk_policy_file: Option<PathBuf>,

    /// Employee-viewable access log (default: access.jsonl next to the identity file)
    #[arg(long = "access-log-file", value_name = "PATH")]
    pub access_log_file: Option<PathBuf>,
}

/// Show who accessed this machine (KVKK access log).
#[derive(Args, Debug, Clone)]
pub struct AccessLogArgs {
    /// Log file (default: next to the identity file, else /var/lib/mini_harness/access.jsonl)
    #[arg(long, value_name = "PATH")]
    pub file: Option<PathBuf>,

    /// Show only the newest N entries
    #[arg(long, default_value_t = 100)]
    pub limit: usize,

    /// Print raw JSON lines
    #[arg(long, default_value_t = false)]
    pub json: bool,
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
    /// Show remote accesses to this machine: who, when, how long and the consent decision
    AccessLog(AccessLogArgs),
}

/// `worker access-log`.
pub fn print_access_log(args: AccessLogArgs) -> anyhow::Result<()> {
    let path = args.file.unwrap_or_else(|| {
        let local = default_access_log_path(None);
        let service = PathBuf::from("/var/lib/mini_harness").join(ACCESS_LOG_FILE_NAME);
        if !local.exists() && service.exists() {
            service
        } else {
            local
        }
    });
    let log = LocalAccessLog::new(path);
    let read_err = |e: std::io::Error| {
        anyhow::anyhow!(
            "cannot read {}: {e} (if the worker runs as another user, use sudo)",
            log.path().display()
        )
    };
    let entries = log.read().map_err(read_err)?;
    let shown = &entries[entries.len().saturating_sub(args.limit)..];
    if args.json {
        for entry in shown {
            println!("{}", serde_json::to_string(entry)?);
        }
    } else {
        println!("{} ({} entries)", log.path().display(), entries.len());
        for e in shown {
            let duration = e
                .duration_secs
                .map_or_else(String::new, |d| format!(" duration={d}s"));
            println!(
                "{} {:13} {:12} port={} by={:?} consent={}{duration}{} {}",
                format_utc(e.ts),
                e.event,
                e.kind,
                e.port,
                e.requester,
                e.consent,
                if e.recording { " RECORDED" } else { "" },
                e.detail.escape_debug(),
            );
        }
    }
    if !log.verify_chain().map_err(read_err)? {
        eprintln!("WARNING: the log's hash chain is broken (entries were altered or damaged)");
    }
    Ok(())
}

/// `YYYY-MM-DD HH:MM:SSZ` for Unix seconds (civil-from-days).
fn format_utc(ts: u64) -> String {
    let (days, secs) = ((ts / 86_400) as i64, ts % 86_400);
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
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
        if self.pair {
            if tls.as_ref().is_none_or(|t| !t.is_enabled()) {
                anyhow::bail!(
                    "--pair requires TLS (--tls or --tls-ca <cert.pem>); pairing over plaintext is refused"
                );
            }
            if self.token.is_some()
                || self.activation_token.is_some()
                || self.activation_token_file.is_some()
                || self.rotate_key
            {
                anyhow::bail!(
                    "--pair cannot be combined with --token, --activation-token, or --rotate-key"
                );
            }
        }
        let allow_tools = match self.allow_tools {
            Some(raw) if raw.trim().is_empty() => Some(Vec::new()),
            Some(raw) => Some(
                harness_core::tools::parse_harness_tool_spec(&raw)
                    .context("invalid --allow-tools")?,
            ),
            None => None,
        };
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
        let mut update_pubkeys = Vec::new();
        for raw in &self.update_pubkey {
            let bytes = b64_decode(raw.trim())
                .ok_or_else(|| anyhow::anyhow!("--update-pubkey is not valid base64"))?;
            let key: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
                anyhow::anyhow!("--update-pubkey must decode to 32 bytes (got {})", v.len())
            })?;
            update_pubkeys.push(key);
        }
        Ok(WorkerConfig {
            server: normalize_server_addr(&raw_server),
            token: self.token,
            activation_token,
            activation_token_file: self.activation_token_file,
            identity_file: self.identity_file,
            worker_name: self.name,
            rotate_key: self.rotate_key,
            reactivate: self.reactivate,
            pair: self.pair,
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
            resume_stale_ttl_secs: self.resume_stale_ttl_secs,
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
            allow_port_forward: PortAllowlist::parse(
                self.allow_port_forward.as_deref().unwrap_or(""),
            )
            .context("invalid --allow-port-forward")?,
            allow_unattended_desktop: self.allow_unattended_desktop,
            desktop_consent_cmd: self.desktop_consent_cmd,
            kvkk_policy_file: self.kvkk_policy_file,
            access_log_file: self.access_log_file,
            running_tasks_file: self.running_tasks_file,
            update_pubkeys,
            allow_self_update: !self.no_self_update,
            max_project_escape: self.max_project_escape,
            allow_task_subagents: self.allow_task_subagents,
            allow_project_auto_all: self.allow_project_auto_all,
        })
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: super::WorkerArgs,
    }

    #[test]
    fn formats_utc_timestamps() {
        assert_eq!(super::format_utc(0), "1970-01-01 00:00:00Z");
        assert_eq!(super::format_utc(1_709_251_199), "2024-02-29 23:59:59Z");
    }

    #[test]
    fn into_config_expands_allow_tools_groups_and_rejects_invalid() {
        let cli = TestCli::try_parse_from([
            "worker",
            "127.0.0.1",
            "--allow-tools",
            "workspace-read,exec",
        ])
        .unwrap();
        let cfg = cli.args.into_config().unwrap();
        assert_eq!(
            cfg.allow_tools,
            Some(vec![
                "ls".to_string(),
                "read".to_string(),
                "shell".to_string(),
                "search".to_string(),
            ])
        );

        let ro =
            TestCli::try_parse_from(["worker", "127.0.0.1", "--allow-tools", "read-only"]).unwrap();
        let ro_cfg = ro.args.into_config().unwrap();
        assert_eq!(
            ro_cfg.allow_tools,
            Some(vec![
                "ls".to_string(),
                "read".to_string(),
                "search".to_string(),
            ])
        );

        let empty =
            TestCli::try_parse_from(["worker", "127.0.0.1", "--allow-tools", "   "]).unwrap();
        let empty_cfg = empty.args.into_config().unwrap();
        assert_eq!(empty_cfg.allow_tools, Some(Vec::new()));

        let bad =
            TestCli::try_parse_from(["worker", "127.0.0.1", "--allow-tools", "bogus"]).unwrap();
        assert!(bad.args.into_config().is_err());
    }

    #[test]
    fn pair_requires_tls_and_rejects_conflicting_flags() {
        // Without --tls / --tls-ca -> fail
        let no_tls = TestCli::try_parse_from(["worker", "127.0.0.1", "--pair"]).unwrap();
        let err = no_tls.args.into_config().unwrap_err();
        assert!(err.to_string().contains("--pair requires TLS"), "{err:#}");

        // Conflicting credential flags -> fail
        for extra in [
            vec!["--token", "secret"],
            vec!["--activation-token", "mht_123"],
            vec!["--activation-token-file", "/tmp/tok"],
            vec!["--rotate-key"],
        ] {
            let mut argv = vec!["worker", "127.0.0.1", "--pair", "--tls"];
            argv.extend(extra);
            let cli = TestCli::try_parse_from(argv).unwrap();
            let err = cli.args.into_config().unwrap_err();
            assert!(
                err.to_string().contains("--pair cannot be combined"),
                "{err:#}"
            );
        }

        // --pair --tls -> succeeds and sets cfg.pair == true
        let ok = TestCli::try_parse_from(["worker", "127.0.0.1", "--pair", "--tls"]).unwrap();
        let cfg = ok.args.into_config().unwrap();
        assert!(cfg.pair);
        assert!(cfg.tls.as_ref().is_some_and(|t| t.is_enabled()));

        // --pair --tls-ca -> also enables TLS and succeeds
        let ok_ca =
            TestCli::try_parse_from(["worker", "127.0.0.1", "--pair", "--tls-ca", "/tmp/ca.pem"])
                .unwrap();
        let cfg_ca = ok_ca.args.into_config().unwrap();
        assert!(cfg_ca.pair);
        assert!(cfg_ca.tls.as_ref().is_some_and(|t| t.is_enabled()));
    }

    #[test]
    fn max_task_secs_defaults_to_zero_unlimited_and_accepts_positive_cap() {
        let default_cli = TestCli::try_parse_from(["worker", "127.0.0.1"]).unwrap();
        assert_eq!(default_cli.args.into_config().unwrap().max_task_secs, 0);

        let capped =
            TestCli::try_parse_from(["worker", "127.0.0.1", "--max-task-secs", "600"]).unwrap();
        assert_eq!(capped.args.into_config().unwrap().max_task_secs, 600);
    }
}
