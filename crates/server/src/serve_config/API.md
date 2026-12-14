<!-- synced_at: 5c1165e -->

### serve_config

[Source](../../src/serve_config.rs)

```rust
pub const CONFIG_FILE_NAME: &str;
pub fn toml_string(s: &str) -> String;
```

#### ServeConfig

Contents of `serve.toml`. Relative paths resolve against the file's directory. Admin HTTP uses bearer authentication. The loader rejects a retired `[oidc]` table with a diagnostic. It accepts and ignores legacy `guacd_addr` and `[update].bun_bin` keys with warnings. Recording settings remain accepted for compatibility. The server exposes read-only archive access.

```rust
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServeConfig {
    pub profile: Option<SecurityProfile>,
    pub listen: Option<String>,
    pub backend: Option<BackendPreset>,
    pub cmd: Option<String>,
    pub admin_listen: Option<String>,
    pub admin_host: Vec<String>,
    pub admin_insecure: Option<bool>,
    pub admin_token_file: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    pub worker_token_file: Option<PathBuf>,
    pub ctl_token_file: Option<PathBuf>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub token_store: Option<PathBuf>,
    pub audit_log: Option<PathBuf>,
    pub no_audit_log: Option<bool>,
    pub max_acp: Option<usize>,
    pub remote_idle_release_secs: Option<u64>,
    pub remote_use_accounts: Option<bool>,
    pub remote_allow_account_pin: Option<bool>,
    pub account_health_interval_secs: Option<u64>,
    pub manager_timeout_secs: Option<u64>,
    pub allow_agent_tools: Option<bool>,
    pub admin_agent_autoapprove: Option<bool>,
    pub require_worker_approval: Option<bool>,
    pub disable_legacy_worker_token: Option<bool>,
    pub shell_recording: Option<ShellRecording>,
    pub shell_record_input: Option<bool>,
    pub proxy_protocol_from: Vec<String>,
    pub telegram: TelegramFileConfig,
    pub design: DesignConfig,
    pub media_vision: Option<String>,
    pub media_audio: Option<String>,
    pub update: UpdateConfig,
}
```

```rust
impl ServeConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self>;
    pub fn parse(raw: &str) -> anyhow::Result<Self>;
}
```

Related server types — [`DesignConfig`](../main_agent/API.md#designconfig), [`SecurityProfile`](../profile/API.md#securityprofile), [`ShellRecording`](../admin/API.md#shellrecording), [`TelegramFileConfig`](../telegram/API.md#telegramfileconfig), [`UpdateConfig`](../update/API.md#updateconfig).

Workspace types → [crates/harness-agent/API.md#BackendPreset](../../../harness-agent/API.md#backendpreset).

