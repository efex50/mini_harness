<!-- synced_at: 5c1165e -->

### server_settings

[Source](../../src/server_settings.rs)

`SettingsPatch` is sparse. Invalid combinations return `Invalid`, weakened settings may return `StepUpRequired`, and failed writes return `Persist`. Persistence precedes publication of live settings. The Admin HTTP handler authorizes security-lowering changes with the request’s Admin bearer principal. The `step_up_fresh` argument remains the settings store’s authorization input. `shell_recording` is retained as a legacy settings value. Server-side access to shell recordings reads the existing archive.

```rust
pub const SETTINGS_FILE_NAME: &str;
pub const MAX_STEP_UP_TTL_SECS: u64;
pub fn check_profile_invariants(s: &ServerSettings) -> anyhow::Result<()>;
pub fn lowered_fields(old: &ServerSettings, new: &ServerSettings) -> Vec<&'static str>;
pub fn settings_path_for(token_store: &Path) -> PathBuf;
pub fn load_overrides(path: &Path) -> anyhow::Result<SettingsPatch>;
pub fn ensure_private_file(path: &Path) -> anyhow::Result<()>;
pub fn write_new_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()>;
```

- `write_new_private` — Creates `path` (which must not exist) with mode 0600 and writes `bytes`.

#### ServerSettings

Effective settings of the running server.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerSettings {
    pub profile: Option<SecurityProfile>,
    pub require_worker_approval: bool,
    pub disable_legacy_worker_token: bool,
    pub admin_agent_autoapprove: bool,
    pub max_acp: usize,
    pub step_up_ttl_secs: u64,
    pub shell_recording: ShellRecording,
    pub audit_retention_days: u32,
    pub default_token_ttl_secs: u64,
    #[serde(default, skip_serializing_if = "TelegramRuntimeSettings::is_empty")]
    pub telegram: TelegramRuntimeSettings,
}
```

```rust
impl Default for ServerSettings {
    fn default() -> Self;
}
```

#### SettingsPatch

A partial update; also the on-disk format of `settings.json`.

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<SecurityProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_worker_approval: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_legacy_worker_token: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_agent_autoapprove: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_acp: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_up_ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell_recording: Option<ShellRecording>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_retention_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_token_ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "TelegramRuntimeSettings::is_empty")]
    pub telegram: TelegramRuntimeSettings,
}
```

#### RuntimeContext

Startup facts that restrict which settings may be chosen.

```rust
#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeContext {
    pub tls: bool,
    pub loopback_only: bool,
    pub legacy_worker_token_configured: bool,
}
```

#### SettingsError

```rust
#[derive(Debug)]
pub enum SettingsError {
    Invalid(String),
    StepUpRequired(Vec<&'static str>),
    Persist(String),
}
```

#### ApplyOutcome

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub lowered: Vec<&'static str>,
    pub step_up_ttl_changed: bool,
}
```

#### SettingsStore

```rust
#[derive(Default)]
pub struct SettingsStore { /* opaque */ }
```

```rust
impl SettingsStore {
    pub fn new(current: ServerSettings) -> Self;
    pub fn install( &self, current: ServerSettings, overrides: SettingsPatch, path: Option<PathBuf>, context: RuntimeContext, );
    pub fn get(&self) -> ServerSettings;
    pub fn update_telegram(&self, telegram: TelegramRuntimeSettings) -> Result<(), SettingsError>;
    pub fn seed(&self, f: impl FnOnce(&mut ServerSettings));
    pub fn worker_approval_required(&self, token_override: Option<bool>) -> bool;
    pub fn apply( &self, patch: SettingsPatch, step_up_fresh: bool, ) -> Result<ApplyOutcome, SettingsError>;
    pub fn view(&self) -> Value;
}
```

Related server types — [`SecurityProfile`](../profile/API.md#securityprofile), [`ShellRecording`](../admin/API.md#shellrecording), [`TelegramRuntimeSettings`](../telegram/API.md#telegramruntimesettings).

