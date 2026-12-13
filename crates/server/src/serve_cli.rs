//! `serve` / `serve init` command line, shared by the `server` and `mini_harness` binaries.
//!
//! Precedence: CLI flags (and their env vars) > `settings.json` (web panel changes, for the
//! settings it covers) > `serve.toml` > profile defaults.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::builder::BoolishValueParser;
use clap::{Args, Subcommand};
use harness_core::proxy_proto::{CidrAllowlist, ProxyProtocolConfig};

use crate::admin::ShellRecording;
use crate::admin::agent::AdminAgentConfig;
use crate::admin::{AdminServerConfig, run_admin_server};
use crate::config::{BackendPreset, parse_backend_name};
use crate::fleet::audit::default_audit_path_for;
use crate::fleet::proto::{FleetServerConfig, random_hex_secure};
use crate::fleet::server::FleetState;
use crate::fleet::tokens::TokenStore;
use crate::main_agent::workflow::DesignConfig;
use crate::main_agent::{MainAgentHub, MainAgentOptions};
use crate::profile::{ProfileDefaults, SecurityProfile, check_bind, is_loopback_listen};
use crate::remote::{DEFAULT_IDLE_RELEASE_SECS, ServerConfig, serve_with_listener};
use crate::serve_config::{CONFIG_FILE_NAME, ServeConfig, toml_string};
use crate::server_settings::{
    RuntimeContext, ServerSettings, SettingsPatch, check_profile_invariants, ensure_private_file,
    load_overrides, settings_path_for, write_new_private,
};
use crate::telegram::TelegramHub;
use crate::telegram::client::{BotToken, TelegramClient};
use crate::telegram::config::MediaReaderConfig;
use crate::telegram::config::{
    DEFAULT_API_BASE, DEFAULT_APPROVAL_DELETE_AFTER_SECS, DEFAULT_APPROVAL_TTL_SECS,
    DEFAULT_COALESCE_WINDOW_SECS, DEFAULT_MAX_SESSIONS, DEFAULT_POLL_TIMEOUT_SECS, TelegramConfig,
    TelegramMode, TokenSource, read_private_secret_file,
};
use crate::tls::{TlsClientOptions, TlsServerOptions, generate_self_signed_cert};

const DEFAULT_SERVER_PORT: u16 = 7878;
const DEFAULT_ADMIN_PORT: u16 = 7879;

#[derive(Debug, Subcommand)]
pub enum ServeCommand {
    /// Generate admin/ctl tokens (and optionally TLS files) and write serve.toml
    Init(InitArgs),
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Directory to write serve.toml, token and certificate files into
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
    #[arg(long, value_enum, default_value = "dev")]
    pub profile: SecurityProfile,
    /// Generate a self-signed certificate (implied by --profile internet)
    #[arg(long)]
    pub tls: bool,
    /// Extra certificate SAN (host name or IP clients will dial)
    #[arg(long = "san")]
    pub sans: Vec<String>,
}

#[derive(Debug, Default, Args)]
pub struct ServeArgs {
    #[command(subcommand)]
    pub command: Option<ServeCommand>,

    /// Config file (./serve.toml is used automatically when `serve` gets no flags)
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Security profile selecting coherent defaults
    #[arg(long, value_enum)]
    pub profile: Option<SecurityProfile>,

    /// Address to listen on (default: 127.0.0.1:7878; port defaults to 7878 if omitted)
    #[arg(long, short = 'l')]
    pub listen: Option<String>,

    /// ACP backend (agy, gemini, claude, claude-adapter, opencode, custom)
    #[arg(long, value_parser = parse_backend_name)]
    pub backend: Option<BackendPreset>,

    #[arg(long)]
    pub cmd: Option<String>,

    #[arg(long, env = "MINI_HARNESS_TOKEN", hide_env_values = true)]
    pub token: Option<String>,

    #[arg(long, env = "MINI_HARNESS_WORKER_TOKEN", hide_env_values = true)]
    pub worker_token: Option<String>,

    #[arg(long, env = "MINI_HARNESS_CTL_TOKEN", hide_env_values = true)]
    pub ctl_token: Option<String>,

    #[arg(long)]
    pub max_acp: Option<usize>,

    /// Idle seconds after which a `connect` client releases its ACP slot (0 = never)
    #[arg(long)]
    pub remote_idle_release_secs: Option<u64>,

    /// Route remote `connect` sessions through server provider accounts (default: true)
    #[arg(long = "remote-use-accounts", num_args = 0..=1, require_equals = true,
          default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub remote_use_accounts: Option<bool>,

    /// Allow authenticated `connect` clients to pin a specific server account (default: true)
    #[arg(long = "remote-allow-account-pin", num_args = 0..=1, require_equals = true,
          default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub remote_allow_account_pin: Option<bool>,

    /// Seconds between enabled-account health probes with Telegram alerts (0 disables; default: 3600)
    #[arg(long = "account-health-interval-secs", value_name = "SECS")]
    pub account_health_interval_secs: Option<u64>,

    #[arg(long, hide = true)]
    pub heartbeat_secs: Option<u64>,

    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true",
          value_parser = BoolishValueParser::new())]
    pub allow_agent_tools: Option<bool>,

    /// PEM certificate chain path to enable server TLS
    #[arg(long = "tls-cert", value_name = "PATH", env = "MINI_HARNESS_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,

    /// PEM private key path to enable server TLS
    #[arg(long = "tls-key", value_name = "PATH", env = "MINI_HARNESS_TLS_KEY")]
    pub tls_key: Option<PathBuf>,

    /// HTTP/HTTPS admin UI listen address (e.g. 127.0.0.1:7879)
    #[arg(
        long = "admin-listen",
        value_name = "ADDR",
        env = "MINI_HARNESS_ADMIN_LISTEN"
    )]
    pub admin_listen: Option<String>,

    /// Static admin token for the web UI (auto-generated if omitted)
    #[arg(
        long = "admin-token",
        value_name = "TOKEN",
        env = "MINI_HARNESS_ADMIN_TOKEN",
        hide_env_values = true
    )]
    pub admin_token: Option<String>,

    /// Additional allowed Host header value(s) for the admin UI
    #[arg(long = "admin-host", value_name = "HOST")]
    pub admin_host: Vec<String>,

    /// Allow binding admin UI to a non-loopback address without TLS
    #[arg(long = "admin-insecure", num_args = 0..=1, require_equals = true,
          default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub admin_insecure: Option<bool>,

    /// Persistent managed token store path (tokens.json)
    #[arg(
        long = "token-store",
        value_name = "PATH",
        env = "MINI_HARNESS_TOKEN_STORE"
    )]
    pub token_store: Option<PathBuf>,

    /// Persistent audit log path (audit.jsonl); defaults next to the token store
    #[arg(
        long = "audit-log",
        value_name = "PATH",
        env = "MINI_HARNESS_AUDIT_LOG",
        conflicts_with = "no_audit_log"
    )]
    pub audit_log: Option<PathBuf>,

    /// Keep the audit log in memory only (no file)
    #[arg(long = "no-audit-log")]
    pub no_audit_log: bool,

    /// Auto-approve read-only admin agent actions
    #[arg(long = "admin-agent-autoapprove", num_args = 0..=1, require_equals = true,
          default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub admin_agent_autoapprove: Option<bool>,

    /// Require admin approval before unknown workers can join the fleet
    #[arg(long = "require-worker-approval", num_args = 0..=1, require_equals = true,
          default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub require_worker_approval: Option<bool>,

    /// Reject legacy static worker tokens; require activation tokens
    #[arg(long = "disable-legacy-worker-token", env = "MINI_HARNESS_DISABLE_LEGACY_WORKER_TOKEN",
          num_args = 0..=1, require_equals = true, default_missing_value = "true",
          value_parser = BoolishValueParser::new())]
    pub disable_legacy_worker_token: Option<bool>,

    /// Server-side asciinema shell session recording policy
    #[arg(
        long = "shell-recording",
        value_enum,
        env = "MINI_HARNESS_SHELL_RECORDING"
    )]
    pub shell_recording: Option<ShellRecording>,

    /// Also record client input in shell recordings (may capture passwords)
    #[arg(long = "shell-record-input", num_args = 0..=1, require_equals = true,
          default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub shell_record_input: Option<bool>,

    /// Trusted proxy CIDR(s) that must send a PROXY v1/v2 header (fleet and admin listeners)
    #[arg(
        long = "proxy-protocol-from",
        value_name = "CIDR",
        value_delimiter = ','
    )]
    pub proxy_protocol_from: Vec<String>,

    /// Local guacd for browser RDP, e.g. 127.0.0.1:4822 (loopback only; default: off)
    #[arg(long = "guacd-addr", value_name = "IP:PORT")]
    pub guacd_addr: Option<String>,

    /// Default timeout in seconds for Middle Manager handoffs and direct project turns (0 = unlimited)
    #[arg(
        long = "manager-timeout-secs",
        value_name = "SECS",
        env = "MINI_HARNESS_MANAGER_TIMEOUT_SECS"
    )]
    pub manager_timeout_secs: Option<u64>,

    /// Enable the Telegram Bot API bridge (off by default)
    #[arg(long = "telegram-enabled", num_args = 0..=1, require_equals = true,
          default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub telegram_enabled: Option<bool>,

    /// Telegram update transport mode (poll | webhook)
    #[arg(long = "telegram-mode", value_enum)]
    pub telegram_mode: Option<TelegramMode>,

    /// Path to 0600 file containing the Telegram bot token
    #[arg(long = "telegram-bot-token-file", value_name = "PATH")]
    pub telegram_bot_token_file: Option<PathBuf>,

    /// Telegram bot token (prefer MINI_HARNESS_TELEGRAM_BOT_TOKEN env or --telegram-bot-token-file)
    #[arg(
        long = "telegram-bot-token",
        value_name = "TOKEN",
        env = "MINI_HARNESS_TELEGRAM_BOT_TOKEN",
        hide_env_values = true
    )]
    pub telegram_bot_token: Option<String>,

    /// Explicitly call Telegram deleteWebhook before starting long-polling
    #[arg(long = "telegram-reset-webhook", default_value_t = false)]
    pub telegram_reset_webhook: bool,

    /// Path to 0600 file containing the Telegram webhook secret token
    #[arg(long = "telegram-webhook-secret-file", value_name = "PATH")]
    pub telegram_webhook_secret_file: Option<PathBuf>,

    /// Telegram webhook secret token (prefer MINI_HARNESS_TELEGRAM_WEBHOOK_SECRET env or file)
    #[arg(
        long = "telegram-webhook-secret",
        value_name = "SECRET",
        env = "MINI_HARNESS_TELEGRAM_WEBHOOK_SECRET",
        hide_env_values = true
    )]
    pub telegram_webhook_secret: Option<String>,

    /// Random URL path segment for POST /telegram/webhook/<id> (auto-generated if omitted)
    #[arg(long = "telegram-webhook-path-id", value_name = "ID")]
    pub telegram_webhook_path_id: Option<String>,

    /// Reset enrolled TOTP 2FA for a subject (e.g. cli:admin, tk_..., oidc:...) in totp.json and exit
    #[arg(long = "reset-totp", value_name = "SUBJECT")]
    pub reset_totp: Option<String>,
}

/// Whether any flag followed `serve` on the command line (disables `./serve.toml` detection).
pub fn serve_has_flags(args: impl IntoIterator<Item = OsString>) -> bool {
    args.into_iter()
        .skip(1)
        .skip_while(|a| a != "serve")
        .skip(1)
        .any(|a| a.to_string_lossy().starts_with('-'))
}

/// Adds the default port to a bare host.
pub fn normalize_port_addr(raw: &str, default_port: u16) -> String {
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

/// Fully resolved `serve` invocation.
pub struct ServePlan {
    pub server: ServerConfig,
    pub admin: Option<AdminServerConfig>,
    pub settings: ServerSettings,
    pub overrides: SettingsPatch,
    pub settings_path: Option<PathBuf>,
    pub context: RuntimeContext,
    pub telegram: TelegramConfig,
    pub telegram_reset_webhook: bool,
    pub design: DesignConfig,
    pub update: crate::update::UpdateConfig,
    pub manager_timeout_secs: Option<u64>,
}

fn read_token_file(path: &Path) -> anyhow::Result<String> {
    ensure_private_file(path)?;
    let token = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read token file {}", path.display()))?;
    let token = token.trim().to_string();
    if token.is_empty() {
        bail!("token file {} is empty", path.display());
    }
    Ok(token)
}

fn token_from(cli: Option<String>, file: Option<&Path>) -> anyhow::Result<Option<String>> {
    match (cli, file) {
        (Some(t), _) => Ok(Some(t)),
        (None, Some(path)) => read_token_file(path).map(Some),
        (None, None) => Ok(None),
    }
}

/// Loads the explicit or auto-detected config file.
fn load_config(
    explicit: Option<&Path>,
    auto_dir: Option<&Path>,
) -> anyhow::Result<Option<ServeConfig>> {
    if let Some(path) = explicit {
        return ServeConfig::load(path).map(Some);
    }
    let Some(path) = auto_dir.map(|d| d.join(CONFIG_FILE_NAME)) else {
        return Ok(None);
    };
    if !path.is_file() {
        return Ok(None);
    }
    // An auto-detected file may sit in an untrusted directory.
    ensure_private_file(&path)?;
    let cfg = ServeConfig::load(&path)?;
    if cfg.cmd.is_some() || cfg.allow_agent_tools == Some(true) {
        bail!(
            "auto-detected {} sets `cmd`/`allow_agent_tools`; pass --config {} to trust it",
            path.display(),
            path.display()
        );
    }
    eprintln!("using config file {}", path.display());
    Ok(Some(cfg))
}

/// Merges CLI, persisted settings, config file and profile defaults.
pub fn resolve(args: ServeArgs, auto_dir: Option<&Path>) -> anyhow::Result<ServePlan> {
    let file = load_config(args.config.as_deref(), auto_dir)?.unwrap_or_default();

    let admin_listen = args.admin_listen.or(file.admin_listen);
    let token_store = args.token_store.or(file.token_store).or_else(|| {
        admin_listen
            .as_ref()
            .map(|_| TokenStore::default_token_store_path())
    });
    let settings_path = token_store.as_deref().map(settings_path_for);
    let overrides = match settings_path.as_deref() {
        Some(path) => load_overrides(path)?,
        None => SettingsPatch::default(),
    };

    let profile = args.profile.or(overrides.profile).or(file.profile);
    let defaults = ProfileDefaults::of(profile);

    let worker_token = token_from(args.worker_token, file.worker_token_file.as_deref())?;
    let explicit_disable = args
        .disable_legacy_worker_token
        .or(overrides.disable_legacy_worker_token)
        .or(file.disable_legacy_worker_token);
    let disable_legacy = explicit_disable.unwrap_or(defaults.disable_legacy_worker_token);
    // Disabling from the web panel must not make the next start fail: the configured token is
    // then simply rejected at handshake time.
    let disabled_by_panel = args.disable_legacy_worker_token.is_none()
        && overrides.disable_legacy_worker_token == Some(true);
    if worker_token.is_some() && disable_legacy {
        if disabled_by_panel {
            eprintln!(
                "[fleet] WARNING: --worker-token is ignored: legacy worker tokens were disabled in the web panel settings"
            );
        } else if explicit_disable.is_some() {
            bail!("cannot pass both --worker-token and --disable-legacy-worker-token");
        } else {
            bail!(
                "profile {} disables the legacy worker token; use activation tokens, or add --disable-legacy-worker-token=false to keep --worker-token",
                profile.map_or("(none)", SecurityProfile::as_str)
            );
        }
    }

    let settings = ServerSettings {
        profile,
        require_worker_approval: args
            .require_worker_approval
            .or(overrides.require_worker_approval)
            .or(file.require_worker_approval)
            .unwrap_or(defaults.require_worker_approval),
        disable_legacy_worker_token: disable_legacy,
        admin_agent_autoapprove: args
            .admin_agent_autoapprove
            .or(overrides.admin_agent_autoapprove)
            .or(file.admin_agent_autoapprove)
            .unwrap_or(false),
        max_acp: args
            .max_acp
            .or(overrides.max_acp)
            .or(file.max_acp)
            .unwrap_or(8),
        step_up_ttl_secs: overrides
            .step_up_ttl_secs
            .unwrap_or(defaults.step_up_ttl_secs),
        shell_recording: args
            .shell_recording
            .or(overrides.shell_recording)
            .or(file.shell_recording)
            .unwrap_or_default(),
        audit_retention_days: overrides.audit_retention_days.unwrap_or(0),
        default_token_ttl_secs: overrides.default_token_ttl_secs.unwrap_or(0),
        telegram: overrides.telegram.clone(),
    };
    check_profile_invariants(&settings).with_context(|| match &settings_path {
        Some(p) => format!(
            "invalid settings; check flags, serve.toml and web panel overrides in {}",
            p.display()
        ),
        None => "invalid settings; check flags and serve.toml".to_string(),
    })?;

    let (cert, key) = match (args.tls_cert, args.tls_key) {
        (None, None) => (file.tls_cert, file.tls_key),
        pair => pair,
    };
    let tls = match (cert, key) {
        (Some(cert_path), Some(key_path)) => Some(TlsServerOptions {
            cert_path,
            key_path,
        }),
        (None, None) => None,
        _ => bail!("both --tls-cert and --tls-key must be provided together"),
    };

    let listen = normalize_port_addr(
        &args
            .listen
            .or(file.listen)
            .unwrap_or_else(|| format!("127.0.0.1:{DEFAULT_SERVER_PORT}")),
        DEFAULT_SERVER_PORT,
    );
    let admin_listen = admin_listen.map(|a| normalize_port_addr(&a, DEFAULT_ADMIN_PORT));
    let admin_insecure = args.admin_insecure.or(file.admin_insecure).unwrap_or(false);
    let mut listeners = vec![("--listen", listen.as_str())];
    if let Some(a) = admin_listen.as_deref() {
        listeners.push(("--admin-listen", a));
    }
    check_bind(profile, &listeners, tls.is_some(), admin_insecure)?;
    let context = RuntimeContext {
        tls: tls.is_some(),
        loopback_only: listeners.iter().all(|(_, l)| is_loopback_listen(l)),
        legacy_worker_token_configured: worker_token.is_some(),
    };

    let proxy_from = if args.proxy_protocol_from.is_empty() {
        file.proxy_protocol_from
    } else {
        args.proxy_protocol_from
    };
    let proxy_protocol = ProxyProtocolConfig::new(
        CidrAllowlist::from_cidrs(&proxy_from).context("invalid --proxy-protocol-from")?,
    );

    let no_audit_log =
        args.no_audit_log || (args.audit_log.is_none() && file.no_audit_log.unwrap_or(false));
    let audit_log_path = if no_audit_log {
        None
    } else {
        args.audit_log
            .or(file.audit_log)
            .or_else(|| token_store.as_deref().map(default_audit_path_for))
    };

    let mut fleet = FleetServerConfig {
        worker_token,
        ctl_token: token_from(args.ctl_token, file.ctl_token_file.as_deref())?,
        token_store_path: token_store,
        audit_log_path,
        max_acp: settings.max_acp,
        require_worker_approval: settings.require_worker_approval,
        disable_legacy_worker_token: settings.disable_legacy_worker_token,
        proxy_protocol,
        ..FleetServerConfig::default()
    };
    if let Some(secs) = args.heartbeat_secs {
        let hb = Duration::from_secs(secs.max(1));
        fleet.heartbeat = hb;
        fleet.ping_timeout = fleet.ping_timeout.min(hb);
    }

    let cmd = args.cmd.or(file.cmd);
    let default_backend = if cmd.is_some() {
        BackendPreset::Custom
    } else {
        args.backend.or(file.backend).unwrap_or(BackendPreset::Agy)
    };
    let server = ServerConfig {
        listen,
        token: token_from(args.token, file.token_file.as_deref())?,
        default_backend,
        custom_cmd: cmd,
        allow_agent_tools: args
            .allow_agent_tools
            .or(file.allow_agent_tools)
            .unwrap_or(false),
        fleet,
        tls,
        idle_release: Duration::from_secs(
            args.remote_idle_release_secs
                .or(file.remote_idle_release_secs)
                .unwrap_or(DEFAULT_IDLE_RELEASE_SECS),
        ),
        remote_use_accounts: args
            .remote_use_accounts
            .or(file.remote_use_accounts)
            .unwrap_or(true),
        remote_allow_account_pin: args
            .remote_allow_account_pin
            .or(file.remote_allow_account_pin)
            .unwrap_or(true),
        account_health_interval_secs: args
            .account_health_interval_secs
            .or(file.account_health_interval_secs)
            .unwrap_or(crate::account_health::DEFAULT_ACCOUNT_HEALTH_INTERVAL_SECS),
    };

    let admin_token = token_from(args.admin_token, file.admin_token_file.as_deref())?;
    let admin_host = if args.admin_host.is_empty() {
        file.admin_host
    } else {
        args.admin_host
    };
    let guacd_addr = args
        .guacd_addr
        .or(file.guacd_addr)
        .map(|raw| crate::admin::rdp::parse_guacd_addr(&raw))
        .transpose()
        .context("invalid --guacd-addr")?;
    let (tg_token, tg_token_source) = match (
        args.telegram_bot_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        args.telegram_bot_token_file.as_deref(),
        file.telegram.bot_token_file.as_deref(),
    ) {
        (Some(tok), _, _) => (Some(tok.to_string()), TokenSource::Env),
        (None, Some(path), _) => (Some(read_private_secret_file(path)?), TokenSource::CliFile),
        (None, None, Some(path)) => (
            Some(read_private_secret_file(path)?),
            TokenSource::ConfigFile,
        ),
        (None, None, None) => (None, TokenSource::None),
    };
    let tg_webhook_secret = match (
        args.telegram_webhook_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        args.telegram_webhook_secret_file.as_deref(),
        file.telegram.webhook_secret_file.as_deref(),
    ) {
        (Some(s), _, _) => Some(s.to_string()),
        (None, Some(path), _) => Some(read_private_secret_file(path)?),
        (None, None, Some(path)) => Some(read_private_secret_file(path)?),
        (None, None, None) => None,
    };
    let tg_enabled = args
        .telegram_enabled
        .or(overrides.telegram.enabled)
        .or(file.telegram.enabled)
        .unwrap_or(false);
    let tg_mode = args
        .telegram_mode
        .or(file.telegram.mode)
        .unwrap_or(TelegramMode::Poll);
    let tg_webhook_path_id = args
        .telegram_webhook_path_id
        .or(file.telegram.webhook_path_id)
        .or_else(|| {
            (tg_enabled && tg_mode == TelegramMode::Webhook)
                .then(|| random_hex_secure(16).ok())
                .flatten()
        });
    let tg_data_dir = server
        .fleet
        .token_store_path
        .as_deref()
        .and_then(|p| p.parent())
        .filter(|d| !d.as_os_str().is_empty())
        .map(Path::to_path_buf);

    let media_target = |raw: Option<&String>| {
        raw.map(|spec| {
            harness_agent::settings::parse_target_spec(spec, &file.design.custom_backends)
                .with_context(|| format!("invalid [media_reader] target `{spec}`"))
        })
        .transpose()
    };
    let media_vision = media_target(file.media_vision.as_ref())?;
    let media_audio = media_target(file.media_audio.as_ref())?;
    let mut telegram = TelegramConfig {
        enabled: tg_enabled,
        mode: tg_mode,
        bot_token: tg_token,
        token_source: tg_token_source,
        webhook_secret: tg_webhook_secret,
        webhook_path_id: tg_webhook_path_id,
        api_base: DEFAULT_API_BASE.to_string(),
        users: overrides
            .telegram
            .users
            .clone()
            .unwrap_or(file.telegram.users),
        chats: overrides
            .telegram
            .chats
            .clone()
            .unwrap_or(file.telegram.chats),
        max_sessions: overrides
            .telegram
            .max_sessions
            .or(file.telegram.max_sessions)
            .unwrap_or(DEFAULT_MAX_SESSIONS),
        approval_ttl_secs: overrides
            .telegram
            .approval_ttl_secs
            .or(file.telegram.approval_ttl_secs)
            .unwrap_or(DEFAULT_APPROVAL_TTL_SECS),
        approval_delete_after_secs: overrides
            .telegram
            .approval_delete_after_secs
            .or(file.telegram.approval_delete_after_secs)
            .unwrap_or(DEFAULT_APPROVAL_DELETE_AFTER_SECS),
        data_dir: tg_data_dir,
        poll_timeout_secs: DEFAULT_POLL_TIMEOUT_SECS,
        coalesce_window_secs: DEFAULT_COALESCE_WINDOW_SECS,
        route: file.telegram.route.unwrap_or_default(),
        media_reader: MediaReaderConfig {
            vision: media_vision,
            audio: media_audio,
        },
    };
    if telegram.enabled || !telegram.users.is_empty() || !telegram.chats.is_empty() {
        telegram.validate_and_normalize()?;
    }

    let admin = admin_listen.map(|admin_listen| AdminServerConfig {
        guacd_addr,
        listen: admin_listen,
        admin_token,
        extra_hosts: admin_host,
        tls: server.tls.clone(),
        insecure_non_loopback: admin_insecure,
        step_up_window: None,
        agent_cfg: AdminAgentConfig {
            default_backend: server.default_backend,
            custom_cmd: server.custom_cmd.clone(),
            fleet_addr: loopback_connect_addr(&server.listen),
            fleet_tls: server.tls.as_ref().map(|t| TlsClientOptions {
                enabled: true,
                ca_cert: Some(t.cert_path.clone()),
                server_name: None,
                insecure_skip_verify: true,
            }),
            autoapprove: settings.admin_agent_autoapprove,
            ..AdminAgentConfig::default()
        },
        shell_recording: settings.shell_recording,
        shell_record_input: args
            .shell_record_input
            .or(file.shell_record_input)
            .unwrap_or(false),
        rate_limit_rpm: None,
    });

    Ok(ServePlan {
        server,
        admin,
        settings,
        overrides,
        settings_path,
        context,
        telegram,
        telegram_reset_webhook: args.telegram_reset_webhook,
        design: file.design,
        update: file.update,
        manager_timeout_secs: args.manager_timeout_secs.or(file.manager_timeout_secs),
    })
}

/// The single startup line describing the security posture.
pub fn effective_summary(plan: &ServePlan) -> String {
    let s = &plan.settings;
    let on = |b: bool| if b { "on" } else { "off" };
    let proxy = &plan.server.fleet.proxy_protocol;
    format!(
        "effective security settings: profile={} listen={} admin={} tls={} legacy_worker_token={} worker_approval={} step_up={} shell_recording={} agent_autoapprove={} proxy_protocol={}",
        s.profile.map_or("none", SecurityProfile::as_str),
        plan.server.listen,
        plan.admin.as_ref().map_or("off", |a| a.listen.as_str()),
        on(plan.server.tls.is_some()),
        on(!s.disable_legacy_worker_token),
        on(s.require_worker_approval),
        if s.step_up_ttl_secs == 0 {
            "off".to_string()
        } else {
            format!("{}s", s.step_up_ttl_secs)
        },
        s.shell_recording.as_str(),
        on(s.admin_agent_autoapprove),
        if proxy.is_enabled() {
            format!("{}-cidr", proxy.trusted_cidrs.len())
        } else {
            "off".to_string()
        },
    )
}

/// Runs `serve` or `serve init`. `has_flags` suppresses `./serve.toml` auto-detection.
pub async fn run(
    mut args: ServeArgs,
    has_flags: bool,
    admin_available: bool,
) -> anyhow::Result<()> {
    if let Some(ServeCommand::Init(init)) = args.command.take() {
        return run_init(&init);
    }
    let auto_dir = (!has_flags).then_some(Path::new("."));
    if let Some(subject) = args.reset_totp.take() {
        let subject = subject.trim().to_string();
        if subject.is_empty() {
            bail!("--reset-totp requires a non-empty subject");
        }
        let file = load_config(args.config.as_deref(), auto_dir)?.unwrap_or_default();
        let token_store = args
            .token_store
            .or(file.token_store)
            .unwrap_or_else(TokenStore::default_token_store_path);
        let totp_path = crate::fleet::store_util::sibling(Some(&token_store), "totp.json");
        let store = crate::admin::totp::TotpStore::open(totp_path.clone())?;
        let display_path = totp_path
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "totp.json".to_string());
        if store.admin_reset(&subject)? {
            println!("reset TOTP 2FA for `{subject}` in {display_path}");
        } else {
            println!("no TOTP 2FA enrollment found for `{subject}` in {display_path}");
        }
        return Ok(());
    }
    let plan = resolve(args, auto_dir)?;
    if plan.admin.is_some() && !admin_available {
        bail!("--admin-listen requires the `admin-web` feature");
    }
    if plan.server.fleet.worker_token.is_some() {
        eprintln!(
            "[fleet] WARNING: --worker-token is a legacy shared static token; prefer per-worker activation tokens (or pass --disable-legacy-worker-token)."
        );
    }
    match &plan.server.fleet.audit_log_path {
        Some(p) => eprintln!("audit log: {}", p.display()),
        None => eprintln!("audit log: memory only (not persisted)"),
    }
    if plan.overrides != SettingsPatch::default()
        && let Some(path) = &plan.settings_path
    {
        eprintln!(
            "applying web panel overrides from {} (CLI flags take precedence)",
            path.display()
        );
    }
    eprintln!("{}", effective_summary(&plan));

    let ServePlan {
        server,
        admin,
        settings,
        overrides,
        settings_path,
        context,
        telegram,
        telegram_reset_webhook,
        design,
        update,
        manager_timeout_secs,
    } = plan;
    if telegram_reset_webhook {
        let Some(ref raw_token) = telegram.bot_token else {
            bail!("--telegram-reset-webhook requires a configured Telegram bot token");
        };
        let cli = TelegramClient::new(
            BotToken::new(raw_token.clone())?,
            Some(telegram.api_base.clone()),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        cli.delete_webhook(false)
            .await
            .map_err(|e| anyhow::anyhow!("failed to delete Telegram webhook: {e}"))?;
        eprintln!("[telegram] deleted existing webhook via --telegram-reset-webhook");
    }

    let state = Arc::new(FleetState::try_new(
        server.fleet.clone(),
        server.token.clone(),
    )?);
    if let Some(db) = state.db()
        && let Some(db_path) = db.path()
    {
        eprintln!("database: {}", db_path.display());
    }
    state
        .settings
        .install(settings, overrides, settings_path, context);

    {
        let agent_cfg = admin
            .as_ref()
            .map(|a| a.agent_cfg.clone())
            .unwrap_or_else(|| AdminAgentConfig {
                default_backend: server.default_backend,
                custom_cmd: server.custom_cmd.clone(),
                fleet_addr: loopback_connect_addr(&server.listen),
                fleet_tls: server.tls.as_ref().map(|t| TlsClientOptions {
                    enabled: true,
                    ca_cert: Some(t.cert_path.clone()),
                    server_name: None,
                    insecure_skip_verify: true,
                }),
                autoapprove: false,
                ..AdminAgentConfig::default()
            });
        let main_root =
            crate::fleet::store_util::sibling(state.cfg.token_store_path.as_deref(), "main_agent");
        let options = MainAgentOptions {
            root: main_root.clone(),
            design,
            compact_stale_ttl_secs: None,
            db: state.db(),
            manager_timeout_secs,
        };
        let main = MainAgentHub::new(state.admin_core(), agent_cfg.clone(), options)?;
        state.set_main_hub(Arc::clone(&main));
        let mut tg_hub = None;
        if telegram.enabled || telegram.bot_token.is_some() {
            let hub = TelegramHub::spawn(telegram, state.admin_core(), agent_cfg, None)?;
            state.set_telegram_hub(Some(Arc::clone(&hub)));
            tg_hub = Some(hub);
        }
        // Self-update needs a persistent `<data>` directory; a memory-only server has none.
        if let Some(data_dir) = main_root.as_deref().and_then(Path::parent) {
            let data_dir = data_dir.to_path_buf();
            let post_restart_trigger = update.post_restart_trigger;
            main.configure_update(update, data_dir.clone());
            // Reports update results (including pre-swap failures) and handles debounced
            // post-restart Main Agent continuation triggers.
            tokio::spawn(crate::update::pending::notify_after_restart_with_config(
                data_dir,
                main,
                tg_hub.clone(),
                post_restart_trigger,
            ));
        }
        if server.account_health_interval_secs > 0
            && let Ok(account_store) = harness_agent::accounts::AccountStore::open_default()
        {
            tokio::spawn(crate::account_health::run_monitor(
                account_store,
                Duration::from_secs(server.account_health_interval_secs),
                tg_hub,
                state.admin_core().audit,
            ));
        }
    }

    let listener = tokio::net::TcpListener::bind(&server.listen)
        .await
        .with_context(|| format!("failed to bind server on `{}`", server.listen))?;
    let Some(admin) = admin else {
        return serve_with_listener(listener, server, state).await;
    };

    // The admin agent dials the fleet over loopback without a PROXY header. If loopback is a
    // trusted proxy source, give it a private ephemeral listener instead.
    let dial_ip = admin
        .agent_cfg
        .fleet_addr
        .parse::<SocketAddr>()
        .map(|a| a.ip())
        .unwrap_or_else(|_| std::net::Ipv4Addr::LOCALHOST.into());
    let internal = if server.fleet.proxy_protocol.trusted_cidrs.contains(dial_ip) {
        let internal = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let _ = state
            .internal_fleet_addr
            .set(internal.local_addr()?.to_string());
        let mut cfg = server.clone();
        cfg.fleet.proxy_protocol = ProxyProtocolConfig::default();
        Some((internal, cfg, Arc::clone(&state)))
    } else {
        None
    };
    let internal = async move {
        match internal {
            Some((listener, cfg, state)) => serve_with_listener(listener, cfg, state).await,
            None => Ok(()),
        }
    };
    let admin_core = state.admin_core();
    tokio::try_join!(
        serve_with_listener(listener, server, state),
        internal,
        run_admin_server(admin, admin_core),
    )?;
    Ok(())
}

/// Writes tokens, optional TLS files and `serve.toml`; never overwrites existing files.
pub fn run_init(args: &InitArgs) -> anyhow::Result<()> {
    let dir = &args.dir;
    let tls = args.tls || args.profile == SecurityProfile::Internet;
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;

    let config_path = dir.join(CONFIG_FILE_NAME);
    let admin_path = dir.join("admin.token");
    let ctl_path = dir.join("ctl.token");
    let cert_path = dir.join("server.crt");
    let key_path = dir.join("server.key");
    let mut targets = vec![&config_path, &admin_path, &ctl_path];
    if tls {
        targets.extend([&cert_path, &key_path]);
    }
    if let Some(existing) = targets.iter().find(|p| p.symlink_metadata().is_ok()) {
        bail!(
            "{} already exists; remove it or choose another --dir",
            existing.display()
        );
    }

    for path in [&admin_path, &ctl_path] {
        write_new_private(path, format!("{}\n", random_hex_secure(32)?).as_bytes())?;
    }
    if tls {
        generate_self_signed_cert(&args.sans_with_defaults(), &cert_path, &key_path)?;
    }

    // Only expose the fleet port when it is encrypted.
    let host = if tls && args.profile != SecurityProfile::Dev {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    };
    let mut config = format!(
        "# mini_harness server configuration (CLI flags override these values)\n\
         [server]\n\
         profile = {}\n\
         listen = {}\n\
         admin_listen = {}\n\
         admin_token_file = \"admin.token\"\n\
         ctl_token_file = \"ctl.token\"\n\
         token_store = \"tokens.json\"\n",
        toml_string(args.profile.as_str()),
        toml_string(&format!("{host}:{DEFAULT_SERVER_PORT}")),
        toml_string(&format!("127.0.0.1:{DEFAULT_ADMIN_PORT}")),
    );
    if tls {
        config.push_str("tls_cert = \"server.crt\"\ntls_key = \"server.key\"\n");
    }
    config.push_str("# proxy_protocol_from = [\"127.0.0.1/32\"]\n");
    write_new_private(&config_path, config.as_bytes())?;

    println!("wrote {}", config_path.display());
    println!("admin token: {}", admin_path.display());
    println!("ctl token:   {}", ctl_path.display());
    if tls {
        println!("TLS cert:    {}", cert_path.display());
    }
    println!(
        "start with: cd {} && mini_harness serve (or: mini_harness serve --config {})",
        dir.display(),
        config_path.display()
    );
    Ok(())
}

impl InitArgs {
    fn sans_with_defaults(&self) -> Vec<String> {
        let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        sans.extend(self.sans.iter().cloned());
        sans
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        serve: ServeArgs,
    }

    fn parse(args: &[&str]) -> ServeArgs {
        Cli::try_parse_from(std::iter::once("x").chain(args.iter().copied()))
            .unwrap()
            .serve
    }

    fn init(dir: &Path, profile: SecurityProfile, tls: bool) -> InitArgs {
        InitArgs {
            dir: dir.to_path_buf(),
            profile,
            tls,
            sans: Vec::new(),
        }
    }

    #[test]
    fn init_writes_private_files_and_serve_picks_them_up() {
        let dir = tempfile::tempdir().unwrap();
        run_init(&init(dir.path(), SecurityProfile::Lan, true)).unwrap();
        #[cfg(unix)]
        for name in ["serve.toml", "admin.token", "ctl.token", "server.key"] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
        let admin = std::fs::read_to_string(dir.path().join("admin.token")).unwrap();
        let ctl = std::fs::read_to_string(dir.path().join("ctl.token")).unwrap();
        assert_ne!(admin, ctl);

        let plan = resolve(ServeArgs::default(), Some(dir.path())).unwrap();
        assert_eq!(plan.settings.profile, Some(SecurityProfile::Lan));
        assert!(plan.settings.disable_legacy_worker_token);
        assert_eq!(plan.server.listen, "0.0.0.0:7878");
        assert!(plan.server.tls.is_some());
        assert_eq!(plan.server.fleet.ctl_token.as_deref(), Some(ctl.trim()));
        let admin_cfg = plan.admin.as_ref().unwrap();
        assert_eq!(admin_cfg.admin_token.as_deref(), Some(admin.trim()));
        assert!(effective_summary(&plan).contains("profile=lan"));
        assert!(!effective_summary(&plan).contains('\n'));

        // Never overwrites.
        assert!(run_init(&init(dir.path(), SecurityProfile::Dev, false)).is_err());
    }

    #[test]
    fn cli_overrides_settings_json_which_overrides_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        run_init(&init(dir.path(), SecurityProfile::Dev, false)).unwrap();
        write_new_private(
            &dir.path().join("settings.json"),
            br#"{"max_acp": 5, "require_worker_approval": true}"#,
        )
        .unwrap();
        let config = dir.path().join("serve.toml");
        let config = config.to_str().unwrap();

        let plan = resolve(parse(&["--config", config]), None).unwrap();
        assert_eq!(plan.settings.max_acp, 5);
        assert!(plan.settings.require_worker_approval);
        assert_eq!(plan.settings.step_up_ttl_secs, 0);

        let plan = resolve(
            parse(&[
                "--config",
                config,
                "--max-acp",
                "2",
                "--require-worker-approval=false",
                "--listen",
                "127.0.0.1:1234",
                "--profile",
                "lan",
                "--proxy-protocol-from",
                "10.0.0.0/8,::1/128",
                "--proxy-protocol-from",
                "127.0.0.1",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(plan.settings.max_acp, 2);
        assert!(!plan.settings.require_worker_approval);
        assert_eq!(plan.server.listen, "127.0.0.1:1234");
        assert_eq!(plan.settings.profile, Some(SecurityProfile::Lan));
        assert_eq!(plan.server.fleet.proxy_protocol.trusted_cidrs.len(), 3);
    }

    #[test]
    fn profiles_reject_contradicting_flags() {
        let store = tempfile::tempdir().unwrap();
        let store = store.path().join("tokens.json");
        let store = store.to_str().unwrap();
        let run = |extra: &[&str]| {
            let mut args = vec!["--token-store", store];
            args.extend_from_slice(extra);
            resolve(parse(&args), None).map(|p| p.settings)
        };
        assert!(run(&["--profile", "dev", "--listen", "0.0.0.0:1"]).is_err());
        assert!(run(&["--profile", "internet", "--listen", "0.0.0.0:1"]).is_err());
        assert!(run(&["--profile", "internet", "--require-worker-approval=false"]).is_err());
        let err = run(&["--profile", "lan", "--worker-token", "w"]).unwrap_err();
        assert!(err.to_string().contains("=false"), "{err}");
        let lan = run(&[
            "--profile",
            "lan",
            "--worker-token",
            "w",
            "--disable-legacy-worker-token=false",
        ])
        .unwrap();
        assert!(!lan.disable_legacy_worker_token);
        let net = run(&["--profile", "internet"]).unwrap();
        assert!(net.require_worker_approval && net.disable_legacy_worker_token);
        assert!(run(&["--proxy-protocol-from", "nonsense"]).is_err());
    }

    #[test]
    fn panel_disabling_legacy_tokens_does_not_block_restart() {
        let dir = tempfile::tempdir().unwrap();
        write_new_private(
            &dir.path().join("settings.json"),
            br#"{"disable_legacy_worker_token": true}"#,
        )
        .unwrap();
        let store = dir.path().join("tokens.json");
        let args = parse(&[
            "--token-store",
            store.to_str().unwrap(),
            "--worker-token",
            "w",
        ]);
        let plan = resolve(args, None).unwrap();
        assert!(plan.settings.disable_legacy_worker_token);
    }

    #[test]
    fn auto_detected_config_cannot_run_commands() {
        let dir = tempfile::tempdir().unwrap();
        write_new_private(&dir.path().join("serve.toml"), b"cmd = \"x\"\n").unwrap();
        assert!(resolve(ServeArgs::default(), Some(dir.path())).is_err());
        let flags = |v: &[&str]| serve_has_flags(v.iter().map(OsString::from));
        assert!(!flags(&["bin", "serve"]));
        assert!(!flags(&["bin", "--x", "serve"]));
        assert!(flags(&["bin", "serve", "--listen", "a"]));
    }

    #[tokio::test]
    async fn reset_totp_cli_flag_removes_record_and_exits_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let token_store = dir.path().join("tokens.json");
        let totp_path = dir.path().join("totp.json");
        let store = crate::admin::totp::TotpStore::open(Some(totp_path.clone())).unwrap();
        let ch = store
            .start_enroll("cli:admin", "admin", 1_700_000_000)
            .unwrap();
        let sec = crate::admin::totp::base32_decode(&ch.secret_b32).unwrap();
        let code = crate::admin::totp::totp_at_time(&sec, 1_700_000_000);
        store
            .confirm_enroll("cli:admin", &code, 1_700_000_000)
            .unwrap();
        assert!(store.is_enrolled("cli:admin"));

        let args = parse(&[
            "--token-store",
            token_store.to_str().unwrap(),
            "--reset-totp",
            "cli:admin",
        ]);
        run(args, true, true).await.unwrap();

        let reopened = crate::admin::totp::TotpStore::open(Some(totp_path)).unwrap();
        assert!(!reopened.is_enrolled("cli:admin"));
    }

    #[test]
    fn remote_account_flags_default_true_and_respect_config_and_cli() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("tokens.json");
        let cfg_path = dir.path().join("serve.toml");
        write_new_private(
            &cfg_path,
            b"remote_use_accounts = false\nremote_allow_account_pin = false\n",
        )
        .unwrap();

        let default_plan =
            resolve(parse(&["--token-store", store.to_str().unwrap()]), None).unwrap();
        assert!(default_plan.server.remote_use_accounts);
        assert!(default_plan.server.remote_allow_account_pin);

        let file_plan = resolve(parse(&["--config", cfg_path.to_str().unwrap()]), None).unwrap();
        assert!(!file_plan.server.remote_use_accounts);
        assert!(!file_plan.server.remote_allow_account_pin);

        let cli_plan = resolve(
            parse(&[
                "--config",
                cfg_path.to_str().unwrap(),
                "--remote-use-accounts=true",
                "--remote-allow-account-pin=true",
            ]),
            None,
        )
        .unwrap();
        assert!(cli_plan.server.remote_use_accounts);
        assert!(cli_plan.server.remote_allow_account_pin);
    }

    #[test]
    fn account_health_interval_defaults_3600_and_respects_config_and_cli() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("tokens.json");
        let cfg_path = dir.path().join("serve.toml");
        write_new_private(&cfg_path, b"account_health_interval_secs = 0\n").unwrap();

        let default_plan =
            resolve(parse(&["--token-store", store.to_str().unwrap()]), None).unwrap();
        assert_eq!(default_plan.server.account_health_interval_secs, 3600);

        let file_plan = resolve(parse(&["--config", cfg_path.to_str().unwrap()]), None).unwrap();
        assert_eq!(file_plan.server.account_health_interval_secs, 0);

        let cli_plan = resolve(
            parse(&[
                "--config",
                cfg_path.to_str().unwrap(),
                "--account-health-interval-secs",
                "900",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(cli_plan.server.account_health_interval_secs, 900);
    }
}
