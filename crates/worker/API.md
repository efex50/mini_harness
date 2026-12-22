<!-- synced_at: 9b87114 -->
# worker crate API

Public contract of `crates/worker` (`use worker::…`). `pub(crate)` items and test helpers are
excluded. Signatures below are taken from `src/`. Wire/protocol types are defined in `harness-core`
and are linked there.

## Crate root (`src/lib.rs`)

```rust
pub mod cli; pub mod desktop_consent; pub mod fleet; pub mod install;
pub mod inventory; pub mod platform; pub mod policy_cli; pub mod update;

#[cfg(feature = "acp")]      pub use harness_agent::{acp, config, history, tools};
#[cfg(not(feature = "acp"))] pub use harness_core::tools;
pub use harness_core::{inventory_detail, kvkk, permission, rpc, tls};
```

Features: `default = ["acp", "shell-pty"]`; `acp` enables `harness-agent`; `shell-pty` gates
`fleet::pty` and the `shell/*` handlers (Unix only). `worker-lite` builds with
`default-features = false`.

## `cli`

```rust
pub enum CliPermission { AutoRead, Plan, Ask, AutoAll } // value names auto-read, plan, ask, auto-all
impl From<CliPermission> for harness_core::permission::PermissionMode
pub fn normalize_server_addr(raw: &str) -> String   // appends :7878 when no port
```

`WorkerArgs` (clap `Args`, all fields `pub`):

| Field | Type |
|---|---|
| `server_pos`, `server_flag`, `token`, `activation_token`, `name`, `id`, `tls_server_name`, `allow_tools`, `desktop_consent_cmd`, `allow_port_forward` | `Option<String>` |
| `activation_token_file`, `managed_config_file`, `policy_file`, `policy_keys_dir`, `audit_log_file`, `running_tasks_file`, `identity_file`, `tls_ca`, `kvkk_policy_file`, `access_log_file` | `Option<PathBuf>` |
| `max_permission` | `Option<CliPermission>` |
| `cwd` | `PathBuf` |
| `permission` | `CliPermission` |
| `max_project_escape` | `MaxProjectEscape` → fleet::worker |
| `tag`, `update_pubkey` | `Vec<String>` |
| `managed`, `no_self_update`, `rotate_key`, `reactivate`, `pair`, `tls`, `tls_insecure`, `allow_outside_workspace`, `allow_task_subagents`, `allow_project_auto_all`, `no_prompt`, `allow_remote_control`, `allow_remote_shell`, `allow_remote_upload`, `no_history`, `allow_unattended_desktop` | `bool` |
| `max_shells`, `max_tasks`, `max_inflight` | `usize` |
| `shell_idle_secs`, `shell_max_secs`, `max_task_secs`, `approval_timeout_secs`, `resume_stale_ttl_secs` | `u64` |

```rust
impl WorkerArgs {
    pub fn into_config(self) -> anyhow::Result<WorkerConfig> // → fleet::worker#WorkerConfig
}
```

Errors: missing server address; `--pair` without TLS or combined with `--token` /
`--activation-token` / `--activation-token-file` / `--rotate-key`; invalid `--allow-tools`;
invalid base64/length `--update-pubkey`; invalid `--allow-port-forward`.

```rust
pub struct AccessLogArgs { pub file: Option<PathBuf>, pub limit: usize, pub json: bool }
pub struct InstallArgs {
    pub server: String, pub activation_token: String, pub full: bool, pub dry_run: bool,
    pub bin_dir: PathBuf, pub systemd_dir: PathBuf, pub state_dir: PathBuf,
    pub tls: bool, pub tls_ca: Option<PathBuf>, pub tls_insecure: bool,
}
pub struct UninstallArgs { pub dry_run: bool, pub bin_dir: PathBuf, pub systemd_dir: PathBuf, pub state_dir: PathBuf }
pub struct PolicyKeygenArgs { pub key_id: String, pub out_dir: PathBuf }
pub struct PolicySignArgs {
    pub key: PathBuf, pub key_id: Option<String>, pub worker_id: String,
    pub policy: PathBuf, pub ttl_secs: u64,
}
pub enum WorkerSubcommand {
    Install(InstallArgs), Uninstall(UninstallArgs), PolicyKeygen(PolicyKeygenArgs),
    PolicySign(PolicySignArgs), AccessLog(AccessLogArgs),
}
pub fn print_access_log(args: AccessLogArgs) -> anyhow::Result<()>
```

## `fleet`

```rust
pub use harness_core::fleet::*;   // → crates/harness-core/API.md#fleet
pub mod worker;
#[cfg(all(unix, feature = "shell-pty"))] pub mod pty;
```

### `fleet::worker`

```rust
pub struct WorkerConfig {
    pub server: String,
    pub token: Option<String>,
    pub activation_token: Option<String>,
    pub activation_token_file: Option<PathBuf>,
    pub identity_file: Option<PathBuf>,
    pub worker_name: Option<String>,
    pub rotate_key: bool, pub reactivate: bool, pub pair: bool,
    pub tls: Option<crate::tls::TlsClientOptions>, // → crates/harness-core/API.md#TlsClientOptions
    pub id: String, pub tags: Vec<String>, pub cwd: PathBuf,
    pub permission: PermissionMode,               // → crates/harness-core/API.md#PermissionMode
    pub managed: bool,
    pub max_permission: PermissionMode,
    pub managed_config_file: Option<PathBuf>,
    pub allow_outside_workspace: bool,
    pub allow_tools: Option<Vec<String>>,
    pub allow_prompt: bool,
    pub max_tasks: usize, pub max_inflight: usize, pub max_task_secs: u64,
    pub approval_timeout_secs: u64, pub resume_stale_ttl_secs: u64, pub persist_history: bool,
    pub allow_remote_control: bool, pub allow_remote_shell: bool, pub allow_remote_upload: bool,
    pub max_shells: usize, pub shell_idle_secs: u64, pub shell_max_secs: u64,
    pub policy_file: Option<PathBuf>, pub policy_keys_dir: Option<PathBuf>,
    pub audit_log_file: Option<PathBuf>,
    pub allow_port_forward: PortAllowlist,           // → crates/harness-core/API.md#PortAllowlist
    pub allow_unattended_desktop: bool,
    pub desktop_consent_cmd: Option<String>,
    pub kvkk_policy_file: Option<PathBuf>, pub access_log_file: Option<PathBuf>,
    pub running_tasks_file: Option<PathBuf>,
    pub update_pubkeys: Vec<[u8; 32]>, pub allow_self_update: bool,
    pub max_project_escape: MaxProjectEscape,
    pub allow_task_subagents: bool, pub allow_project_auto_all: bool,
}
```

```rust
pub async fn run_worker(cfg: WorkerConfig) -> anyhow::Result<i32>
```
Persistent reconnect loop. Returns an exit code (`0` drained shutdown, `75` update rollback,
`130` second signal, `WORKER_RESTART_EXIT_CODE` for restart). Errors: invalid worker id, `--pair`
without TLS, invalid/failed policy load, I/O and identity errors. Advertises tools, prompt
(`acp`+`allow_prompt`), limits, remote control, exec stream, shell/resume, introspection, remote
approval (`ask`), sessions (`acp`+history), files, upload, Ed25519 and configure.
Both builds advertise `pre_approved_exec`; `task_steer` needs `acp`+`allow_prompt`.
Both builds advertise `subdir`, `scoped_tool_call` and `probe_subdir`. The `acp` feature enables `scope`, `skills`, `tg_relay`, `knowledge_relay` and `backends` (installed `primary_backends`); `confined` is advertised only by an `acp` build with working bwrap. A `RunTaskParams.confined` task is refused without a `subdir` or bwrap, never leaves that directory, gets no scope grants or subagents, and its tools are narrowed to the core workspace tools; on Linux it also gets [user memory](src/fleet/worker/ARCH.md). When `RunTaskParams.bug_report_enabled` is set, the task session and its subagents get `bug_report`, relayed over `fleet/bug_report` (15 s timeout; report text is not logged).

### Scoped workspace calls

Both builds answer `harness/tool_preflight_v1` and `harness/tool_call_v1` with the
[scoped request contract](../harness-core/API.md#scopedtoolcallparams). The request names a
canonical remote workspace tool. The worker confines execution to the requested project directory
or worker root and applies the tool allowlist, inherited secret rules, local policy and permission
mode. Preflight returns empty output on success and spends no lease use. Calls in `ask` mode
request approval using the server-issued execution ID. The worker checks current authority
before executing and spends one use of the exact lease when needed or supplied.

A shell call is sandboxed to its requested `cwd` (default: the project or worker root), and the
protected-path check applies to that directory. It uses the confined shell profile, so it is
refused without bwrap.

In `ask` mode, `pre_approved: true` on a shell call (`harness/tool_call` or
`harness/tool_call_v1`) skips the approval request; every other check still applies, and other
tools ignore the flag.

```rust
pub enum MaxProjectEscape { None, Read, Write } // Default = None
pub fn default_access_log_path(identity_file: Option<&Path>) -> PathBuf
```

#### Managed settings (`.../managed.rs`)

```rust
pub struct ManagedWorkerSettings {
    pub version: u32, pub permission: PermissionMode,
    pub allow_remote_shell: bool, pub allow_remote_upload: bool, pub allow_remote_control: bool,
    pub max_tasks: usize, pub tags: Vec<String>,
}
impl ManagedWorkerSettings {
    pub fn from_config(cfg: &WorkerConfig) -> Self;
    pub fn apply_to(&mut self, cfg: &mut WorkerConfig); // clamps permission to cfg.max_permission, max_tasks 1..=64
}
pub fn load_managed_settings(path: &Path) -> anyhow::Result<Option<ManagedWorkerSettings>>
pub fn save_managed_settings(path: &Path, settings: &ManagedWorkerSettings) -> anyhow::Result<()>
pub fn default_worker_id() -> String
```
`apply_to` also clamps `max_tasks` to `1..=MAX_MANAGED_TASKS (64)`; `save` writes atomically 0600
under a 0700 parent. `load` returns `None` on a missing file.

#### State & telemetry (`.../state.rs`)

```rust
pub const WORKER_LOG_MAX_LINES: usize = 1000;
pub const WORKER_LOG_MAX_BYTES: usize = 256 * 1024;
pub const RUNNING_TASKS_FILE: &str = "running_tasks.json";

pub struct WorkerLog { /* ring buffer */ }
impl WorkerLog {
    pub fn new() -> Self;
    pub fn with_limits(max_lines: usize, max_bytes: usize) -> Self;
    pub fn push(&self, level: &str, msg: impl Into<String>);
    pub fn query(&self, since_ts_ms: Option<u64>, limit: Option<usize>) -> Vec<LogLine>; // → crates/harness-core/API.md#LogLine
}

pub struct RunningTaskRecord {
    pub id: String, pub cmd: String, pub pid: Option<u32>,
    pub started_at: u64, pub tail: String,
}
pub struct RunningTaskStore { /* journal */ }
impl RunningTaskStore {
    pub fn new(path: impl Into<PathBuf>) -> Self;
    pub fn disabled() -> Self;
    pub fn path(&self) -> Option<&Path>;
    pub fn load(&self) -> Vec<RunningTaskRecord>;
    pub fn add(&self, record: RunningTaskRecord) -> anyhow::Result<()>;
    pub fn remove(&self, id: &str) -> anyhow::Result<()>;
    pub fn clear(&self) -> anyhow::Result<()>;
}

pub fn worker_state_dir(cfg: &WorkerConfig) -> PathBuf;
pub fn default_running_tasks_path(cfg: &WorkerConfig) -> PathBuf;
pub fn default_update_pending_path(cfg: &WorkerConfig) -> PathBuf;
pub fn default_update_target() -> String;
```
`query` caps `limit` at `WORKER_LOG_MAX_LINES`. The journal persists 0600 via atomic rename;
`new` loads an existing file and tolerates a missing file.

#### JSON-RPC dispatch (wire contract)

`handle_request` first applies the local policy gate (deny-by-default with `--policy-file`), then
routes by method. Param/response types are `harness_core::fleet::proto` unless noted.

| Method | Params (→ type) | Result / notes | Main gate |
|---|---|---|---|
| `ping` | `{ ts? }` | `{ pong, draining, health }`; updates watchdog | none |
| `worker/control` | `ControlParams` | drain/undrain/shutdown/restart | `allow_remote_control` |
| `worker/action` | `{ action: String, params?: Object, task_id?/principal?/lease_id? }` | named policy action | policy + optional lease + ask |
| `worker/policy_update` | `PolicyEnvelope` (harness-core policy) | signed swap | key dir + signature/serial/target/expiry |
| `worker/lease_grant` | `harness_core::lease::TaskLease` | lease accept | policy required |
| `worker/lease_revoke` | `{ lease_id: String }` | `{ revoked: bool }` | policy required |
| `worker/task_ended` | `{ task_id: String }` | `{ revoked: bool }` | policy required |
| `worker/configure` | `WorkerConfigureParams` | `WorkerConfigureResult` | `managed`, local/policy ceiling |
| `scope/grant` | `ScopeGrantRpcParams` | L2 grant | `--max-project-escape`, scope audit |
| `worker/probe_subdir` (`PROBE_SUBDIR`) | `ProbeSubdirParams` | `ProbeSubdirResult` | policy |
| `worker/inventory_collect` | none / hash | inventory (hash short-circuit) | policy allowlist |
| `worker/logs` | `{ since_ts_ms?: u64, limit?: usize }` (`WorkerLogsParams`) | `{ lines: LogLine[] }` | policy gate |
| `worker/processes` | none | `{ processes: WorkerProcess[] }` (→ harness-core) | policy gate |
| `worker/kill` | `WorkerKillParams` | kill task/exec/shell | policy; shell needs remote shell |
| `worker/self_update` | `{ manifest_b64, signature, artifact_b64?, artifact_path?, target?, restart? }` (`SelfUpdateParams`) | staged/installed update | `allow_self_update` |
| `worker/os_updates` | none | `OsUpdateStatus` (see update) | policy gate |
| `sessions/list` (`acp`) | `{ limit?: usize }` (`SessionsListParams`) | session list | cwd confinement |
| `sessions/history` (`acp`) | `{ session_id: String, max_bytes?: usize }` (`SessionHistoryParams`) | redacted history | cwd confinement, size budget |
| `files/list` | `FileListParams` | — | tool allowlist, workspace guard, policy |
| `files/stat` | `FileStatParams` | — | same |
| `files/read` | `FileReadParams` | — | same |
| `files/write` | `FileWriteParams` | chunked upload; optional `subdir` roots `path` and the guard there (but the `--policy-file` gate first resolves `path` against the worker root) | `allow_remote_upload`, `edit`, non-plan, policy |
| `harness/tool_call` | `ToolCallParams` | tool execution | allowlist, permission, policy, ask for shell (unless `pre_approved`; `ask` also refuses `sandbox=false` and a secret or protected `cwd`) |
| `harness/tool_preflight_v1` (`METHOD_TOOL_PREFLIGHT_V1`) | `ScopedToolCallParams` | empty preflight result | allowlist, permission, `project_root` confinement, non-consuming policy/lease check |
| `harness/tool_call_v1` (`METHOD_TOOL_CALL_V1`) | `ScopedToolCallParams` | scoped tool execution | allowlist, permission, `project_root` confinement, `ask` approval, lease consume + timeout clamp |
| `fleet/run_task` (`acp`) | `RunTaskParams` | task result / events | `allow_prompt`, max tasks, lease, ticket, subdir, confined, skills |
| `fleet/cancel` | `CancelTaskParams` | cancel | none |
| `fleet/steer` (`METHOD_STEER_TASK`, `acp`) | `SteerTaskParams` | `SteerTaskResult`; `ERR_TASK_NOT_FOUND` for an inactive task | none |
| `fleet/exec_stream` | `ExecStreamParams` | streamed exec | shell allowlist, `auto-all`/ask |
| `fleet/exec_cancel` | `ExecCancelParams` | cancel | none |
| `tunnel/open` | `TunnelOpenParams` | tunnel | `--allow-port-forward`, consent/KVKK |
| `shell/open` | `ShellOpenParams` | PTY session | `allow_remote_shell`, Unix+shell-pty |
| `shell/attach` | `ShellAttachParams` | reattach | same |
| `shell/close` | `ShellCloseParams` | close | same |

Notifications handled outside the request path: `tunnel/data`, `tunnel/credit`, `tunnel/close`
(`TunnelDataParams`, `TunnelCreditParams`, `TunnelCloseParams`) and, with shell-pty,
`shell/input`, `shell/resize`, `shell/ack`, `shell/detach` (`Shell{Input,Resize,Ack,Detach}Params`).
Unknown methods return `ERR_METHOD_NOT_FOUND`; without `acp`, `sessions/*` and `fleet/run_task`
return `ERR_INVALID_PARAMS` "not supported by worker-lite" (`fleet/steer`:
`ERR_METHOD_NOT_FOUND`). Malformed params return
`ERR_INVALID_PARAMS`.

### `fleet::pty` (Unix + `shell-pty`)

```rust
pub struct PtyProcess { /* child + master fd */ }
impl PtyProcess {
    pub async fn spawn(guard: &WorkspaceGuard, cols: u16, rows: u16) -> anyhow::Result<Self>;
    pub async fn read(&self, buf: &mut [u8]) -> std::io::Result<usize>;
    pub async fn write_all(&self, data: &[u8]) -> std::io::Result<()>;
    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()>;
    pub async fn kill(&mut self) -> Option<i32>;
    pub async fn wait(&mut self) -> Option<i32>;
    pub fn pid(&self) -> i32;
}
```
`spawn` uses `build_interactive_shell_command` (inherits workspace/bwrap policy), runs
`setsid`+`TIOCSCTTY` in `pre_exec`, and fails closed if the confined shell cannot start.
`Drop` kills the process group. `WorkspaceGuard` → crates/harness-core/API.md#WorkspaceGuard.

## `desktop_consent`

```rust
pub use harness_core::fleet::proto::{DESKTOP_PORTS, is_desktop_port};
pub const END_SESSION_EXIT_CODE: i32 = 10;

pub struct SessionInfo {
    pub requester: String, pub tunnel_id: String, pub port: u16, pub recording: bool,
}
pub enum ConsentDecision { Approved, Unattended, Denied, Timeout }
impl ConsentDecision {
    pub fn allows(self) -> bool;          // Approved | Unattended
    pub fn as_str(self) -> &'static str;  // "approved" | "unattended" | "denied" | "timeout"
}
pub fn sanitize_requester(raw: &str) -> String; // strips control chars, ≤128, "unknown" if empty

pub struct DesktopConsentGate { /* hook, policy, timeout, prompt lock */ }
impl DesktopConsentGate {
    pub fn new(allow_unattended: bool, consent_cmd: Option<String>, policy: KvkkPolicy) -> Self;
    pub fn policy(&self) -> &KvkkPolicy; // → crates/harness-core/API.md#KvkkPolicy
    pub async fn request(&self, info: &SessionInfo) -> ConsentDecision;
    pub fn session_started(&self, info: &SessionInfo) -> Option<tokio::process::Child>;
    pub async fn session_ended(&self, info: &SessionInfo, duration: Duration);
}
```
Hook runs via `sh -c`/`cmd /C` with details only in `MH_*` env; worker tokens are removed. `request`
returns `Unattended` immediately with the local flag, `Denied`/`Timeout` on non-zero or 30 s
timeout (harness-core `CONSENT_TIMEOUT_SECS`), and serializes terminal prompts. A hook that exits
`END_SESSION_EXIT_CODE` during `session_start` ends the session.

## `install`

```rust
pub const SERVICE_NAME: &str = "mini-harness-worker";

pub struct InstallReport {
    pub unit_path: PathBuf, pub binary_path: PathBuf, pub token_path: PathBuf,
    pub identity_path: PathBuf, pub managed_config_path: PathBuf,
    pub unit: String, pub wrote: bool, pub profile: &'static str,
}
pub struct UninstallReport { pub removed: Vec<PathBuf>, pub missing: Vec<PathBuf>, pub wrote: bool }

pub fn build_systemd_unit(
    server: &str, binary_path: &Path, worker_subcommand: bool, state_dir: &Path,
    full: bool, tls: bool, tls_ca: Option<&Path>, tls_insecure: bool,
) -> String;
pub fn install(args: InstallArgs) -> anyhow::Result<InstallReport>;
pub fn uninstall(args: UninstallArgs) -> anyhow::Result<UninstallReport>;
pub fn post_install_steps(report: &InstallReport) -> Vec<String>;
```
`install` errors on empty `--server`/`--activation-token`. Writes binary 0755, token file 0600,
unit 0644; selects `worker-lite` when present unless `--full`. Dry-run writes nothing.
`uninstall` removes the unit, candidate binaries and state files (best-effort empty state dir).

## `inventory` (blocking)

```rust
pub fn parse_packages(out: &str, source: &str) -> Vec<SoftwareItem>; // → crates/harness-core/API.md#SoftwareItem
pub fn parse_os_release(s: &str) -> (String, String);               // (NAME, VERSION_ID)
pub fn parse_admins(group_file: &str) -> Vec<String>;               // sudo/wheel/admin members + root
pub fn parse_who(out: &str) -> Vec<String>;                         // unique users
pub fn collect() -> DetailedInventory; // → crates/harness-core/API.md#DetailedInventory
```
`collect` reads `/proc`, `/sys`, `/etc/os-release`, dpkg/rpm, `who` and admin groups; helper
commands are shell-free, 20 s timeout, 4 MiB cap. Call from `spawn_blocking`. Software list is
capped at `MAX_SOFTWARE`.

## `policy_cli`

```rust
pub fn keygen(args: PolicyKeygenArgs) -> anyhow::Result<()>;
pub fn sign(args: PolicySignArgs) -> anyhow::Result<()>;
```
`keygen` writes `<key_id>.key` (0600) and `<key_id>.pub` (0644), refusing overwrite and invalid
ids; `sign` prints a signed `PolicyEnvelope` for `worker/policy_update`.

## `update`

Re-exports from `harness_core::update` (`→ crates/harness-core/API.md#update`):

```rust
pub use harness_core::update::{
    UPDATE_PUBKEYS, UpdateArtifact, UpdateManifest, configured_pubkeys,
    parse_version, sha256_hex, sign_manifest_bytes, verify_artifact_bytes,
    verify_manifest_signature,
};
pub const PENDING_UPDATE_FILE: &str = "update_pending.json";
pub const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;
pub const OS_UPDATE_TIMEOUT: Duration = Duration::from_secs(120);

pub struct PendingUpdate {
    pub from: String, pub to: String, pub attempts: u32,
    pub backup: String, pub updated_at: u64,
}
pub enum RecoveryOutcome {
    None,
    AwaitingCommit(PendingUpdate),
    RolledBack { from: String, to: String },
}

pub fn backup_path(target: &Path) -> PathBuf;  // <target>.old
pub fn staged_path(target: &Path) -> PathBuf;  // <target>.new
pub fn stage_artifact(bytes: &[u8], artifact: &UpdateArtifact, target_bin: &Path) -> anyhow::Result<PathBuf>;
pub fn install_staged(staged: &Path, target_bin: &Path, pending_path: &Path, from: &str, to: &str) -> anyhow::Result<PendingUpdate>;
pub fn write_pending(path: &Path, pending: &PendingUpdate) -> anyhow::Result<()>;
pub fn read_pending(path: &Path) -> anyhow::Result<Option<PendingUpdate>>;
pub fn recover_pending(pending_path: &Path, target_bin: &Path) -> anyhow::Result<RecoveryOutcome>;
pub fn commit_pending(pending_path: &Path, target_bin: &Path) -> anyhow::Result<bool>;
pub fn rollback(pending_path: &Path, target_bin: &Path, pending: &PendingUpdate) -> anyhow::Result<()>;
pub fn read_artifact_bytes(artifact: &UpdateArtifact, b64: Option<&str>, path: Option<&str>) -> anyhow::Result<Vec<u8>>;

pub struct OsUpdateStatus {
    pub pending_count: u64, pub security: u64, pub reboot_required: bool,
    pub manager: String, pub last_checked_unix: u64, pub error: Option<String>,
}
pub fn detect_manager() -> &'static str; // "apt" | "dnf" | "softwareupdate" | "windows-update" | "unknown"
pub fn parse_update_listing(manager: &str, stdout: &str) -> (u64, u64); // (pending, security)
pub async fn collect_os_update_status() -> OsUpdateStatus;
```
Errors: artifact >`MAX_ARTIFACT_BYTES`, size/SHA-256 mismatch, HTTP artifact refused, missing
staged/backup file, invalid pending JSON. `recover_pending` rolls back when `attempts >= 1`;
`commit_pending` returns `false` when no marker exists. `collect_os_update_status` reports failures
in `error` instead of failing.

## `platform`

```rust
pub enum OsKind { Linux, Windows, Macos, Other }
pub fn current_os() -> OsKind;
pub struct OsInfo { pub name: String, pub version: String, pub arch: String }
pub fn os_info() -> OsInfo;
pub enum PermissionState { Granted, Denied, Unknown }
pub enum ServiceStart { Auto, Manual, Disabled }
pub struct ServiceConfig {
    pub name: String, pub display_name: String, pub binary: PathBuf, pub args: Vec<String>,
    pub state_dir: PathBuf, pub account: String, pub start: ServiceStart,
}
impl ServiceConfig { pub fn new(binary: PathBuf, state_dir: PathBuf) -> Self; }
pub use <host> as native; // linux | macos | windows | inline { service_manager() }
```

### `platform::linux`

```rust
pub use crate::install::SERVICE_NAME as SYSTEMD_UNIT_NAME;
pub fn build_unit(server: &str, binary_path: &Path, state_dir: &Path, full: bool, tls: bool, tls_ca: Option<&Path>, tls_insecure: bool) -> String;
pub fn install_unit_file(unit_path: &Path, unit: &str, dry_run: bool) -> anyhow::Result<PathBuf>;
pub fn uninstall_unit_file(unit_path: &Path, dry_run: bool) -> anyhow::Result<bool>;
pub fn install_commands(unit_path: &Path) -> Vec<Vec<String>>;
pub fn uninstall_commands(unit_path: &Path) -> Vec<Vec<String>>;
pub fn run_install(unit_path: &Path, dry_run: bool) -> anyhow::Result<()>;
pub fn service_manager() -> &'static str; // "systemd" on Linux
```
Unit files are written atomically 0644. `run_install` errors when `systemctl` exits non-zero.

### `platform::macos`

```rust
pub const LAUNCHD_LABEL: &str = "com.mini-harness.worker";
pub const LAUNCHD_PLIST_NAME: &str = "com.mini-harness.worker.plist";
pub struct LaunchdConfig {
    pub label: String, pub program: PathBuf, pub args: Vec<String>,
    pub working_dir: Option<PathBuf>, pub stdout_path: Option<PathBuf>, pub stderr_path: Option<PathBuf>,
    pub run_at_load: bool, pub keep_alive: bool,
}
impl LaunchdConfig { pub fn new(program: PathBuf) -> Self; } // RunAtLoad/KeepAlive = true
pub fn build_launchd_plist(cfg: &LaunchdConfig) -> String;
pub fn install_plist(dir: &Path, cfg: &LaunchdConfig, dry_run: bool) -> anyhow::Result<PathBuf>;
pub fn uninstall_plist(path: &Path) -> anyhow::Result<bool>;
pub fn launchctl_bootstrap_command(plist: &Path) -> Vec<String>;
pub fn launchctl_bootout_command(label: &str) -> Vec<String>;

pub enum TccPermission { ScreenRecording, Accessibility }
impl TccPermission { pub fn service_name(self) -> &'static str; pub fn pane(self) -> &'static str; }
pub fn parse_tcc_auth_value(raw: &str) -> PermissionState; // 2/true=Granted, 0/false=Denied
pub fn tcc_query_sql(permission: TccPermission, bundle_id: &str) -> String;
pub fn tcc_query_command(permission: TccPermission, bundle_id: &str) -> Vec<String>;
pub fn open_privacy_pane_command(permission: TccPermission) -> Vec<String>;
pub fn screen_recording_status() -> PermissionState; // macOS only; Unknown elsewhere
pub fn request_screen_recording() -> PermissionState; // macOS only; no-op elsewhere
pub fn accessibility_status() -> PermissionState;     // macOS only; Unknown elsewhere
pub fn service_manager() -> &'static str;             // "launchd" on macOS
```

### `platform::windows`

```rust
pub const DEFAULT_SERVICE_NAME: &str = "MiniHarnessWorker";
pub const DEFAULT_SERVICE_ACCOUNT: &str = "NT AUTHORITY\\LocalService";
pub struct ServiceConfig {
    pub name: String, pub display_name: String, pub binary: PathBuf, pub args: Vec<String>,
    pub account: String, pub state_dir: PathBuf, pub auto_start: bool,
}
impl ServiceConfig { pub fn new(binary: PathBuf, state_dir: PathBuf) -> Self; } // auto_start = true
pub fn win_quote(value: &str) -> String;
pub fn build_service_install_script(cfg: &ServiceConfig) -> String;
pub fn build_service_uninstall_script(name: &str) -> String;
pub fn powershell_argv(script: &str) -> Vec<String>;
pub fn powershell_command(script: &str) -> std::process::Command;
pub fn powershell_encoded_script(script: &str) -> String; // base64 UTF-16LE
pub fn strict_path_prefix(raw: &str) -> String;           // strips \\?\ and \\?\UNC\
pub fn normalize_windows_path(raw: &str) -> String;
pub fn is_reserved_windows_name(name: &str) -> bool;
pub fn validate_windows_path(root: &str, candidate: &str) -> Result<PathBuf, String>;
pub fn confine_windows_path(root: &Path, candidate: &Path) -> Result<PathBuf, String>;
pub fn service_manager() -> &'static str; // "sc.exe" on Windows
```
`validate_windows_path` rejects `..`, alternate data streams (extra `:`), trailing dot/space,
invalid characters, reserved names and drive/UNC kind mismatch; comparison is component-wise and
case-insensitive. `install/uninstall` scripts use `sc.exe`, restart actions, and `icacls` grants.
