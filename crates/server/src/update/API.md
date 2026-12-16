<!-- synced_at: 9f6d83a -->

### update module

[Source](../../src/update.rs)

`pub use apply::{ UpdateJob, build_version_info, run_apply_job, set_build_identity, short_sha, source_head_state, spawn_detached_update, submit_update, }`

`pub use pending::{ PendingUpdate, RestartResume, RestartTriggerDecision, RestartTriggerState, consume_failed_update, consume_pending, consume_restart_resume, decide_post_restart_trigger, escape_data_close, failed_update_path, notify_after_restart, notify_after_restart_with_config, restart_resume_path, restart_trigger_state_path, write_failed_update, write_pending, write_restart_resume, }`

`pub use swap::{atomic_swap_binary, rollback_binary}`

`pub use verify::{ BinarySourceKind, sha256_file, sha256_hex, validate_binary_source, verify_elf64_host, }`

#### UpdateConfig

`[update]` table of `serve.toml`. Operator configuration only.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    pub source_repo: String,
    pub git_remote: String,
    pub git_branch: String,
    pub allow_pull: bool,
    pub require_clean_tree_for_pull: bool,
    pub cargo_bin: Option<String>,
    pub install_dir: Option<PathBuf>,
    pub services: Vec<String>,
    pub allowed_url_prefixes: Vec<String>,
    pub allowed_local_dirs: Vec<PathBuf>,
    pub build_timeout_secs: u64,
    pub max_download_bytes: u64,
    pub post_restart_trigger: bool,
}
```

```rust
impl Default for UpdateConfig {
    fn default() -> Self;
}
```

```rust
impl UpdateConfig {
    pub fn resolved_install_dir(&self) -> anyhow::Result<PathBuf>;
}
```

#### UpdateMode

Source jobs build the Rust binaries directly. The Vue/Bun build step and `build.py web` command were removed. `build_web` in serialized requests, Telegram's `noweb` argument and the CLI's `--no-web` flag are transition no-ops.

What to install.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateMode {
    Source { pull: bool, build_web: bool },
    Binary { source: String, sha256: String, worker_lite_source: Option<String>, worker_lite_sha256: Option<String>, },
}
```

```rust
impl UpdateMode {
    pub fn summary(&self) -> String;
}
```

#### UpdateInitiator

`Web` is the legacy origin of existing job files. New updates originate from the CLI, Telegram, or the Main Agent.

Who asked for the update (decides where the completion notice goes).

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateInitiator {
    Cli,
    MainAgent { reply_chat_id: Option<i64> },
    Telegram { chat_id: i64, user_id: i64 },
    Web { actor: String },
}
```

```rust
impl UpdateInitiator {
    pub fn reply_chat(&self) -> Option<i64>;
}
```

### update::apply

[Source](../../src/update/apply.rs)

```rust
pub fn set_build_identity(version: &str, git_sha: &str);
pub fn build_version_info() -> Value;
pub fn source_head_state(cfg: &UpdateConfig) -> anyhow::Result<(String, bool)>;
pub fn short_sha(sha: &str) -> &str;
pub fn job_path(data_dir: &Path, id: &str) -> PathBuf;
pub fn validate_mode(mode: &UpdateMode, cfg: &UpdateConfig) -> anyhow::Result<()>;
pub fn submit_update( cfg: &UpdateConfig, data_dir: &Path, mode: UpdateMode, initiator: UpdateInitiator, approved_by: &str, ) -> anyhow::Result<String>;
pub fn spawn_detached_update(job_path: &Path, install_dir: &Path) -> anyhow::Result<()>;
pub async fn run_apply_job( job_path: &Path, expected_job_sha256: Option<&str>, ) -> anyhow::Result<()>;
```

- `validate_mode` — Checks everything that can be checked before a human is asked (and again before running).
- `submit_update` — Validates, writes an approved job (`create_private_dir_all` for parent creation) and starts it detached. Returns the update id.  Callers must already hold a human approval (Telegram step-up, an operator CLI invocation, or an authorized Main Agent `update_request`).
- `run_apply_job` — Executes an approved job file. Used by `mini_harness update apply --job`.  When `expected_job_sha256` is given (always, for `systemd-run` launches) the bytes that are about to be parsed must hash to it, so a job file swapped after approval is refused.

#### UpdateJob

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateJob {
    pub id: String,
    pub approved: bool,
    pub mode: UpdateMode,
    pub initiator: UpdateInitiator,
    pub approved_by: String,
    pub config: UpdateConfig,
    pub data_dir: PathBuf,
    pub created_at: u64,
    #[serde(default)]
    pub expected_head: Option<String>,
}
```

Related server types — [`UpdateConfig`](#updateconfig), [`UpdateInitiator`](#updateinitiator), [`UpdateMode`](#updatemode).

### update::pending

[Source](../../src/update/pending.rs)

```rust
pub const PENDING_TTL_SECS: u64 = 3600;
pub const RESTART_TRIGGER_DEBOUNCE_SECS: u64 = 120;
pub const RESTART_TRIGGER_WINDOW_SECS: u64 = 3600;
pub const RESTART_TRIGGER_MAX_PER_WINDOW: usize = 3;
pub fn pending_path(data_dir: &Path) -> PathBuf;
pub fn failed_update_path(data_dir: &Path) -> PathBuf;
pub fn restart_resume_path(data_dir: &Path) -> PathBuf;
pub fn restart_trigger_state_path(data_dir: &Path) -> PathBuf;
pub fn write_pending(data_dir: &Path, pending: &PendingUpdate) -> anyhow::Result<PathBuf>;
pub fn write_failed_update(data_dir: &Path, failed: &PendingUpdate) -> anyhow::Result<PathBuf>;
pub fn write_restart_resume(data_dir: &Path, resume: &RestartResume) -> anyhow::Result<PathBuf>;
pub fn consume_pending(data_dir: &Path) -> Option<PendingUpdate>;
pub fn consume_failed_update(data_dir: &Path) -> Option<PendingUpdate>;
pub fn consume_restart_resume(data_dir: &Path) -> Option<RestartResume>;
pub fn decide_post_restart_trigger( prev: Option<&RestartTriggerState>, resume: Option<&RestartResume>, enabled: bool, has_context: bool, cur_version: &str, cur_git_sha: &str, now: u64, ) -> (RestartTriggerDecision, RestartTriggerState);
pub fn resolve_outcome( pending: &PendingUpdate, running_version: &str, running_git_sha: &str, running_sha256: Option<&str>, ) -> &'static str;
pub fn escape_data_close(text: &str) -> String;
pub fn completion_text(pending: &PendingUpdate, outcome: &str, version: &str, sha: &str) -> String;
pub async fn notify_after_restart( data_dir: PathBuf, main_hub: Arc<MainAgentHub>, tg_hub: Option<Arc<TelegramHub>>, );
pub async fn notify_after_restart_with_config( data_dir: PathBuf, main_hub: Arc<MainAgentHub>, tg_hub: Option<Arc<TelegramHub>>, post_restart_trigger_enabled: bool, );
```

- `write_pending` / `write_failed_update` / `write_restart_resume` — Persist atomically with Unix mode `0600` via `harness_core::private_file` (`create_private_dir_all` + `write_private_atomic` with `RenameMode::SyncParent`, random `.tmp-<hex>` sibling, and Unix `O_NOFOLLOW`).
- `consume_pending` — Takes the pending update, if any. The file is renamed to `pending_update.consumed-<id>.json` before anything acts on it, so it can never fire twice.
- `decide_post_restart_trigger` — Pure post-restart decision with one-shot resume support and crash-loop debounce guardrails.  Returns `(decision, next_state)`. Callers must persist `next_state` **before** dispatching any AI turn so a crash during that turn cannot bypass the debounce window.

#### PendingUpdate

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdate {
    pub id: String,
    pub initiator: UpdateInitiator,
    pub mode: UpdateMode,
    pub source_summary: String,
    pub old_version: String,
    pub old_git_sha: String,
    pub expected_new_git_sha: Option<String>,
    pub expected_new_sha256: Option<String>,
    pub approved_by: String,
    pub requested_at: u64,
    pub expires_at: u64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
```

#### RestartResume

Optional one-shot continuation marker written before an expected restart (`<data>/main_agent/restart_resume.json`). Consumed atomically on next boot.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartResume {
    pub id: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_chat_id: Option<i64>,
    pub created_at: u64,
    pub expires_at: u64,
}
```

#### RestartTriggerState

Persisted boot & debounce state (`<data>/main_agent/restart_trigger_state.json`).

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RestartTriggerState {
    pub last_boot_at: u64,
    pub last_version: String,
    pub last_git_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_trigger_at: Option<u64>,
    #[serde(default)]
    pub recent_triggers: Vec<u64>,
}
```

#### RestartTriggerDecision

Outcome of evaluating whether a non-update server restart should wake the Main Agent.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartTriggerDecision {
    Fire { reason: String, binary_changed: bool, reply_chat_id: Option<i64>, },
    Skip(&'static str),
}
```

Related server types — [`MainAgentHub`](../main_agent/API.md#mainagenthub), [`TelegramHub`](../telegram/API.md#telegramhub), [`UpdateInitiator`](#updateinitiator), [`UpdateMode`](#updatemode).

### update::swap

[Source](../../src/update/swap.rs)

```rust
pub fn backup_path(target: &Path) -> PathBuf;
pub fn atomic_swap_binary(new_bin: &Path, target: &Path) -> anyhow::Result<PathBuf>;
pub fn rollback_binary(target: &Path) -> anyhow::Result<()>;
```

- `atomic_swap_binary` — Replaces `target` with `new_bin` (which must live on the same filesystem, normally a `<target>.new` sibling) and keeps the previous binary as `<target>.bak`.  Steps: `new_bin` -> 0755 + fsync; existing target copied to `<target>.bak.new`, fsynced and renamed to `<target>.bak`; `rename(new_bin, target)`; directory fsync. Returns the backup path (which does not exist when `target` was absent).

### update::verify

[Source](../../src/update/verify.rs)

```rust
pub fn verify_elf64_host(bytes: &[u8]) -> anyhow::Result<()>;
pub fn sha256_file(path: &Path) -> anyhow::Result<String>;
pub fn sha256_hex(bytes: &[u8]) -> String;
pub fn is_sha256_hex(s: &str) -> bool;
pub fn sha256_matches(expected: &str, actual: &str) -> bool;
pub fn strip_query(source: &str) -> &str;
pub fn validate_binary_source( source: &str, cfg: &UpdateConfig, ) -> anyhow::Result<BinarySourceKind>;
```

- `verify_elf64_host` — Accepts only a little-endian ELF64 executable (or PIE) built for this host's architecture.

#### BinarySourceKind

Where a `binary` update comes from, after validation.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinarySourceKind {
    Https(String),
    Local(PathBuf),
}
```

Related server types — [`UpdateConfig`](#updateconfig).
