<!-- synced_at: 5c1165e -->

### serve_cli

[Source](../../src/serve_cli.rs)

```rust
pub fn serve_has_flags(args: impl IntoIterator<Item = OsString>) -> bool;
pub fn normalize_port_addr(raw: &str, default_port: u16) -> String;
pub fn resolve(args: ServeArgs, auto_dir: Option<&Path>) -> anyhow::Result<ServePlan>;
pub fn effective_summary(plan: &ServePlan) -> String;
pub async fn run(args: ServeArgs, has_flags: bool) -> anyhow::Result<()>;
pub fn run_init(args: &InitArgs) -> anyhow::Result<()>;
```

#### ServeCommand

```rust
#[derive(Debug, Subcommand)]
pub enum ServeCommand {
    Init(InitArgs),
}
```

#### InitArgs

```rust
#[derive(Debug, Args)]
pub struct InitArgs {
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
    #[arg(long, value_enum, default_value = "dev")]
    pub profile: SecurityProfile,
    #[arg(long)]
    pub tls: bool,
    #[arg(long = "san")]
    pub sans: Vec<String>,
}
```

#### ServeArgs

`--admin-listen` starts the bearer-authenticated Admin HTTP/SSE listener. The hidden `--reset-totp` flag exits with a retirement diagnostic. The hidden `--guacd-addr` flag is accepted and ignored with a warning. `--shell-recording` and `--shell-record-input` are legacy inputs. Admin HTTP serves existing recordings from the archive.

```rust
#[derive(Debug, Default, Args)]
pub struct ServeArgs {
    #[command(subcommand)]
    pub command: Option<ServeCommand>,
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    #[arg(long, value_enum)]
    pub profile: Option<SecurityProfile>,
    #[arg(long, short = 'l')]
    pub listen: Option<String>,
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
    #[arg(long)]
    pub remote_idle_release_secs: Option<u64>,
    #[arg(long = "remote-use-accounts", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub remote_use_accounts: Option<bool>,
    #[arg(long = "remote-allow-account-pin", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub remote_allow_account_pin: Option<bool>,
    #[arg(long = "account-health-interval-secs", value_name = "SECS")]
    pub account_health_interval_secs: Option<u64>,
    #[arg(long, hide = true)]
    pub heartbeat_secs: Option<u64>,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub allow_agent_tools: Option<bool>,
    #[arg(long = "tls-cert", value_name = "PATH", env = "MINI_HARNESS_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,
    #[arg(long = "tls-key", value_name = "PATH", env = "MINI_HARNESS_TLS_KEY")]
    pub tls_key: Option<PathBuf>,
    #[arg( long = "admin-listen", value_name = "ADDR", env = "MINI_HARNESS_ADMIN_LISTEN" )]
    pub admin_listen: Option<String>,
    #[arg( long = "admin-token", value_name = "TOKEN", env = "MINI_HARNESS_ADMIN_TOKEN", hide_env_values = true )]
    pub admin_token: Option<String>,
    #[arg(long = "admin-host", value_name = "HOST")]
    pub admin_host: Vec<String>,
    #[arg(long = "admin-insecure", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub admin_insecure: Option<bool>,
    #[arg( long = "token-store", value_name = "PATH", env = "MINI_HARNESS_TOKEN_STORE" )]
    pub token_store: Option<PathBuf>,
    #[arg( long = "audit-log", value_name = "PATH", env = "MINI_HARNESS_AUDIT_LOG", conflicts_with = "no_audit_log" )]
    pub audit_log: Option<PathBuf>,
    #[arg(long = "no-audit-log")]
    pub no_audit_log: bool,
    #[arg(long = "admin-agent-autoapprove", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub admin_agent_autoapprove: Option<bool>,
    #[arg(long = "require-worker-approval", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub require_worker_approval: Option<bool>,
    #[arg(long = "disable-legacy-worker-token", env = "MINI_HARNESS_DISABLE_LEGACY_WORKER_TOKEN", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub disable_legacy_worker_token: Option<bool>,
    #[arg( long = "shell-recording", value_enum, env = "MINI_HARNESS_SHELL_RECORDING" )]
    pub shell_recording: Option<ShellRecording>,
    #[arg(long = "shell-record-input", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub shell_record_input: Option<bool>,
    #[arg( long = "proxy-protocol-from", value_name = "CIDR", value_delimiter = ',' )]
    pub proxy_protocol_from: Vec<String>,
    #[arg(long = "guacd-addr", value_name = "IP:PORT", hide = true)]
    pub guacd_addr: Option<String>,
    #[arg( long = "manager-timeout-secs", value_name = "SECS", env = "MINI_HARNESS_MANAGER_TIMEOUT_SECS" )]
    pub manager_timeout_secs: Option<u64>,
    #[arg(long = "telegram-enabled", num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = BoolishValueParser::new())]
    pub telegram_enabled: Option<bool>,
    #[arg(long = "telegram-mode", value_enum)]
    pub telegram_mode: Option<TelegramMode>,
    #[arg(long = "telegram-bot-token-file", value_name = "PATH")]
    pub telegram_bot_token_file: Option<PathBuf>,
    #[arg( long = "telegram-bot-token", value_name = "TOKEN", env = "MINI_HARNESS_TELEGRAM_BOT_TOKEN", hide_env_values = true )]
    pub telegram_bot_token: Option<String>,
    #[arg(long = "telegram-reset-webhook", default_value_t = false)]
    pub telegram_reset_webhook: bool,
    #[arg(long = "telegram-webhook-secret-file", value_name = "PATH")]
    pub telegram_webhook_secret_file: Option<PathBuf>,
    #[arg( long = "telegram-webhook-secret", value_name = "SECRET", env = "MINI_HARNESS_TELEGRAM_WEBHOOK_SECRET", hide_env_values = true )]
    pub telegram_webhook_secret: Option<String>,
    #[arg(long = "telegram-webhook-path-id", value_name = "ID")]
    pub telegram_webhook_path_id: Option<String>,
    #[arg(long = "reset-totp", value_name = "SUBJECT", hide = true)]
    pub reset_totp: Option<String>,
}
```

#### ServePlan

Fully resolved `serve` invocation.

```rust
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
```

Related server types — [`AdminServerConfig`](../admin/API.md#adminserverconfig), [`DesignConfig`](../main_agent/API.md#designconfig), [`RuntimeContext`](../server_settings/API.md#runtimecontext), [`SecurityProfile`](../profile/API.md#securityprofile), [`ServerConfig`](../remote/API.md#serverconfig), [`ServerSettings`](../server_settings/API.md#serversettings), [`SettingsPatch`](../server_settings/API.md#settingspatch), [`ShellRecording`](../admin/API.md#shellrecording), [`TelegramConfig`](../telegram/API.md#telegramconfig), [`TelegramMode`](../telegram/API.md#telegrammode), [`UpdateConfig`](../update/API.md#updateconfig).

Workspace types → [crates/harness-agent/API.md#BackendPreset](../../../harness-agent/API.md#backendpreset).

