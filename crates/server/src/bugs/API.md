<!-- synced_at: 023f97c -->

### bugs

[Source](../../src/bugs/mod.rs)

`pub use autofix::{ActiveFix, AutoFixCoordinator, AutoFixPrompt, DiffVerification}`

`pub use github::{ FakeGhRunner, GH_TIMEOUT, GhOutput, GhRunner, RealGhRunner, close_issue, format_issue_body, parse_issue_url, post_comment, sanitize_home_paths, sync_pending_bug, }`

`pub use policy::{ AUTOFIX_COOLDOWN_SECS, MAX_AUTOFIX_ATTEMPTS, is_eligible_for_autofix, is_protected_component, touches_protected_path, }`

`pub use store::{ BUGS_DB_FILE_NAME, BugListFilter, BugStore, MAX_COMPONENT_BYTES, MAX_EXCERPT_BYTES, MAX_REPORTER_BYTES, MAX_REPRO_BYTES, MAX_TITLE_BYTES, ReportResult, compute_fingerprint, }`

```rust
pub const DEFAULT_REPORTER_RATE_LIMIT: u64 = 10;
pub const DEFAULT_GLOBAL_RATE_LIMIT: u64 = 60;
pub const RATE_LIMIT_WINDOW_SECS: u64 = 3600;
pub fn validate_github_repo(repo: &str) -> bool;
```

#### BugKind

Classification of a reported issue.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BugKind {
    Bug,
    Limitation,
}
```

```rust
impl BugKind {
    pub const fn as_str(self) -> &'static str;
}
```

```rust
impl fmt::Display for BugKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl FromStr for BugKind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err>;
}
```

#### Severity

Impact level of a reported bug.

```rust
#[derive( Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize, )]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}
```

```rust
impl Severity {
    pub const fn as_str(self) -> &'static str;
}
```

```rust
impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl FromStr for Severity {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err>;
}
```

#### BugStatus

Lifecycle state of a tracked bug.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BugStatus {
    Open,
    Fixing,
    Fixed,
    Wontfix,
    NeedsHuman,
}
```

```rust
impl BugStatus {
    pub const fn as_str(self) -> &'static str;
}
```

```rust
impl fmt::Display for BugStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl FromStr for BugStatus {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err>;
}
```

#### GhSync

GitHub issue synchronization status for a bug record.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GhSync {
    Pending,
    Done,
    Failed,
    Disabled,
}
```

```rust
impl GhSync {
    pub const fn as_str(self) -> &'static str;
}
```

```rust
impl fmt::Display for GhSync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl FromStr for GhSync {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err>;
}
```

#### BugReportInput

Untrusted input payload supplied when reporting a bug or limitation.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BugReportInput {
    pub kind: BugKind,
    #[serde(default)]
    pub severity: Severity,
    pub title: String,
    pub component: String,
    #[serde(default)]
    pub repro: String,
    #[serde(default)]
    pub error_excerpt: String,
}
```

#### Bug

Persisted bug record stored in `<data>/bugs.db`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bug {
    pub id: String,
    pub fingerprint: String,
    pub kind: BugKind,
    pub severity: Severity,
    pub status: BugStatus,
    pub title: String,
    pub component: String,
    pub repro: String,
    pub error_excerpt: String,
    pub reporter: String,
    pub occurrences: u64,
    pub attempts: u32,
    pub last_attempt_at: Option<u64>,
    pub last_seen_at: u64,
    pub gh_sync: GhSync,
    pub gh_issue_number: Option<u64>,
    pub gh_issue_url: Option<String>,
    pub fix_handoff_id: Option<String>,
    pub closed_reason: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub origin: BugOrigin,       // main | agent
    pub triage: Triage,          // pending | done | failed | skipped
    pub triage_attempts: u32,
    pub duplicate_of: Option<String>,
    pub raw_title: String,
    pub raw_detail: String,
}
```

`raw_title`/`raw_detail` keep the report as first received (sanitized). `origin = agent` records are never synced to GitHub or fixed automatically; only a human `/bugs fix` starts a fix.

#### BugEvent

Append-only audit trail entry associated with a `Bug`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BugEvent {
    pub id: i64,
    pub bug_id: String,
    pub event_type: String,
    pub actor: String,
    pub detail: String,
    pub created_at: u64,
}
```

#### BugsConfig

Operator configuration for the bug-tracking and auto-fix subsystem (`[bugs]` in `serve.toml`).  All dangerous actions default to `false` (fail-closed).

```rust
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BugsConfig {
    pub enabled: bool,
    pub github_repo: Option<String>,
    pub auto_fix: bool,
    pub auto_deploy: bool,
}
```

```rust
impl BugsConfig {
    pub fn validate(&self) -> anyhow::Result<()>;
}
```

#### RateLimitRejection

Reason a bug report submission was rejected by `BugRateLimiter`.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitRejection {
    ReporterLimitExceeded,
    GlobalLimitExceeded,
}
```

```rust
impl fmt::Display for RateLimitRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl std::error::Error for RateLimitRejection {

}
```

#### BugRateLimiter

Per-reporter (`10/h`) and global (`60/h`) token-bucket rate limiter for `bug_report`.

```rust
pub struct BugRateLimiter { /* opaque */ }
```

```rust
impl Default for BugRateLimiter {
    fn default() -> Self;
}
```

```rust
impl BugRateLimiter {
    pub fn new(per_reporter_limit: u64, global_limit: u64, window_secs: u64) -> Self;
    pub fn new_at( per_reporter_limit: u64, global_limit: u64, window_secs: u64, now_secs: u64, ) -> Self;
    pub fn check_and_take(&self, reporter: &str) -> Result<(), RateLimitRejection>;
    pub fn check_and_take_at( &self, reporter: &str, now_secs: u64, ) -> Result<(), RateLimitRejection>;
}
```

- `check_and_take_at` — Attempts to consume one report token for `reporter` at `now_secs`.  Both the per-reporter and global buckets are checked before deducting from either, so a rejected call never consumes tokens from the other bucket.

### bugs::autofix

[Source](../../src/bugs/autofix.rs)

#### AutoFixPrompt

Untrusted-data-isolated prompt handed to the fix runner / Middle Manager.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFixPrompt {
    pub bug_id: String,
    pub text: String,
}
```

```rust
impl AutoFixPrompt {
    pub fn from_bug(bug: &Bug) -> Self;
    pub fn build(bug: &Bug) -> String;
    pub fn as_str(&self) -> &str;
}
```

#### ActiveFix

Metadata for the single in-flight fix attempt tracked by `AutoFixCoordinator`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveFix {
    pub bug_id: String,
    pub handoff_id: Option<String>,
    pub started_at: u64,
}
```

#### DiffVerification

Result of checking a fix diff's touched file paths against the security deny list.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffVerification {
    Clean,
    ProtectedPathTouched { path: String },
}
```

#### AutoFixCoordinator

Single-flight coordinator tracking active auto-fix execution and lifecycle transitions.

```rust
pub struct AutoFixCoordinator { /* opaque */ }
```

```rust
impl Default for AutoFixCoordinator {
    fn default() -> Self;
}
```

```rust
impl std::fmt::Debug for AutoFixCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl AutoFixCoordinator {
    pub fn new() -> Self;
    pub fn is_busy(&self) -> bool;
    pub fn active_fix(&self) -> Option<ActiveFix>;
    pub fn start_fix_attempt( &self, store: &BugStore, bug_id: &str, cfg: &BugsConfig, handoff_id: Option<&str>, actor: &str, force: bool, now: u64, ) -> anyhow::Result<(Bug, AutoFixPrompt)>;
    pub fn set_active_handoff_id(&self, bug_id: &str, handoff_id: &str);
    pub fn finish_fix_attempt(&self, bug_id: &str) -> Option<ActiveFix>;
    pub fn verify_diff_paths( &self, store: &BugStore, bug_id: &str, changed_paths: &[String], actor: &str, now: u64, ) -> anyhow::Result<DiffVerification>;
    pub fn mark_fixed_on_restart( &self, store: &BugStore, bug_id: &str, actor: &str, summary: Option<&str>, now: u64, ) -> anyhow::Result<Option<Bug>>;
    pub fn recover_orphaned_fixing(&self, store: &BugStore, now: u64) -> anyhow::Result<Vec<Bug>>;
}
```

- `is_busy` — Returns `true` when an auto-fix attempt is currently active.
- `active_fix` — Returns a snapshot of the currently active fix attempt, if any.
- `verify_diff_paths` — Checks a candidate diff's changed file paths against the protected-path deny list.  If any path is protected, immediately moves `bug_id` to `BugStatus::NeedsHuman`, releases the active fix slot, and returns `DiffVerification::ProtectedPathTouched`.
- `recover_orphaned_fixing` — Recovers any bugs left in `BugStatus::Fixing` after an unexpected server restart.  Bugs that have already reached `MAX_AUTOFIX_ATTEMPTS` transition to `BugStatus::NeedsHuman`; all others return to `BugStatus::Open`.

Related server types — [`Bug`](#bug), [`BugStore`](#bugstore), [`BugsConfig`](#bugsconfig).

### bugs::github

[Source](../../src/bugs/github.rs)

`GhRunner` is `Send + Sync` and returns a boxed `Send` future. `RealGhRunner` reports startup, I/O and timeout failures as errors. Check the exit code on `GhOutput` when the process completes.

```rust
pub const GH_TIMEOUT: Duration;
pub fn sanitize_home_paths(text: &str) -> String;
pub fn format_issue_body(bug: &Bug) -> String;
pub fn parse_issue_url(repo: &str, stdout: &str) -> anyhow::Result<(u64, String)>;
pub async fn sync_pending_bug( store: &BugStore, runner: &dyn GhRunner, repo: &str, bug: &Bug, now: u64, ) -> anyhow::Result<Option<(u64, String)>>;
pub async fn post_comment( runner: &dyn GhRunner, repo: &str, issue_number: u64, body: &str, ) -> anyhow::Result<()>;
pub async fn close_issue( runner: &dyn GhRunner, repo: &str, issue_number: u64, comment: Option<&str>, ) -> anyhow::Result<()>;
```

- `sync_pending_bug` — Creates a GitHub issue for a pending `bug` and updates `store` with the resulting URL/number or `GhSync::Failed` on error.  Returns `Ok(None)` if `bug` already has a linked `gh_issue_number`.

#### BoxFuture

Boxed future type for object-safe async `GhRunner` trait methods.

```rust
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
```

#### GhOutput

Captured output from a `gh` CLI invocation.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}
```

```rust
impl GhOutput {
    pub fn success(&self) -> bool;
}
```

#### GhRunner

Interface for injecting a `gh` command runner.

```rust
pub trait GhRunner: Send + Sync {
    fn run<'a>( &'a self, args: &'a [String], stdin: Option<&'a str>, ) -> BoxFuture<'a, anyhow::Result<GhOutput>>;
}
```

#### RealGhRunner

Production `GhRunner` backed by `tokio::process::Command::new("gh")`.

```rust
#[derive(Debug, Clone)]
pub struct RealGhRunner { /* opaque */ }
```

```rust
impl Default for RealGhRunner {
    fn default() -> Self;
}
```

```rust
impl RealGhRunner {
    pub fn new() -> Self;
    pub fn with_binary(mut self, bin: impl Into<String>) -> Self;
    pub fn with_timeout(mut self, timeout: Duration) -> Self;
}
```

```rust
impl GhRunner for RealGhRunner {
    fn run<'a>( &'a self, args: &'a [String], stdin_body: Option<&'a str>, ) -> BoxFuture<'a, anyhow::Result<GhOutput>>;
}
```

#### FakeGhCall

Recorded invocation captured by `FakeGhRunner`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeGhCall {
    pub args: Vec<String>,
    pub stdin: Option<String>,
}
```

#### FakeGhRunner

Deterministic in-memory `GhRunner` for unit tests.

```rust
pub struct FakeGhRunner { /* opaque */ }
```

```rust
impl Default for FakeGhRunner {
    fn default() -> Self;
}
```

```rust
impl FakeGhRunner {
    pub fn new() -> Self;
    pub fn push_response(&self, resp: anyhow::Result<GhOutput>);
    pub fn calls(&self) -> Vec<FakeGhCall>;
}
```

```rust
impl GhRunner for FakeGhRunner {
    fn run<'a>( &'a self, args: &'a [String], stdin: Option<&'a str>, ) -> BoxFuture<'a, anyhow::Result<GhOutput>>;
}
```

Related server types — [`Bug`](#bug), [`BugStore`](#bugstore).

### bugs::policy

[Source](../../src/bugs/policy.rs)

```rust
pub const MAX_AUTOFIX_ATTEMPTS: u32 = 2;
pub const AUTOFIX_COOLDOWN_SECS: u64;
pub const PROTECTED_PATH_PATTERNS: &[&str];
pub fn is_protected_component(component: &str) -> bool;
pub fn touches_protected_path(paths: &[String]) -> Option<String>;
pub fn is_eligible_for_autofix( bug: &Bug, cfg: &BugsConfig, now: u64, busy: bool, ) -> Result<(), &'static str>;
```

- `MAX_AUTOFIX_ATTEMPTS` — Maximum automatic fix attempts permitted per bug fingerprint before requiring human review.
- `is_protected_component` — Returns `true` when a bug's declared `component` refers to a security-protected subsystem.
- `touches_protected_path` — Inspects a list of modified file paths from a candidate fix diff.  Returns `Some(path)` with the first offending path if any path touches a protected area, or `None` if all paths are outside the security deny list.

Related server types — [`Bug`](#bug), [`BugsConfig`](#bugsconfig).

### bugs::store

[Source](../../src/bugs/store.rs)

```rust
pub const BUGS_DB_FILE_NAME: &str;
pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_TITLE_BYTES: usize = 200;
pub const MAX_COMPONENT_BYTES: usize = 128;
pub const MAX_REPRO_BYTES: usize;
pub const MAX_EXCERPT_BYTES: usize;
pub const MAX_REPORTER_BYTES: usize = 128;
pub fn compute_fingerprint(component: &str, kind: BugKind, title: &str) -> String;
```

- `MAX_EXCERPT_BYTES` — Maximum UTF-8 byte length of a stored error excerpt (8 KiB).

#### BugListFilter

Filter arguments for `BugStore::list`.

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BugListFilter {
    pub status: Option<BugStatus>,
    pub kind: Option<BugKind>,
    pub component: Option<String>,
    pub limit: Option<usize>,
}
```

#### ReportResult

Outcome returned by `BugStore::report`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportResult {
    pub bug: Bug,
    pub is_new: bool,
    pub reopened: bool,
}
```

#### BugStore

Thread-safe SQLite store for bug reports and append-only bug events.

```rust
#[derive(Clone)]
pub struct BugStore { /* opaque */ }
```

```rust
impl std::fmt::Debug for BugStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl BugStore {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self>;
    pub fn open_with_gh_sync( path: impl AsRef<Path>, default_gh_sync: GhSync, ) -> anyhow::Result<Self>;
    pub fn open_in_memory() -> anyhow::Result<Self>;
    pub fn path(&self) -> Option<&Path>;
    pub fn report( &self, input: BugReportInput, reporter: &str, now: u64, ) -> anyhow::Result<ReportResult>;
    pub fn list(&self, filter: BugListFilter) -> anyhow::Result<Vec<Bug>>;
    pub fn get(&self, id: &str) -> anyhow::Result<Option<Bug>>;
    pub fn get_by_fingerprint(&self, fingerprint: &str) -> anyhow::Result<Option<Bug>>;
    pub fn set_status( &self, id: &str, status: BugStatus, actor: &str, reason: Option<&str>, now: u64, ) -> anyhow::Result<Option<Bug>>;
    pub fn record_attempt( &self, id: &str, handoff_id: Option<&str>, actor: &str, now: u64, ) -> anyhow::Result<Option<Bug>>;
    pub fn set_fix_handoff_id( &self, id: &str, handoff_id: &str, now: u64, ) -> anyhow::Result<Option<Bug>>;
    pub fn set_gh_issue( &self, id: &str, issue_number: u64, issue_url: &str, now: u64, ) -> anyhow::Result<Option<Bug>>;
    pub fn pending_gh_sync(&self, limit: usize) -> anyhow::Result<Vec<Bug>>;
    pub fn mark_gh_sync( &self, id: &str, sync: GhSync, detail: Option<&str>, now: u64, ) -> anyhow::Result<Option<Bug>>;
    pub fn append_event( &self, bug_id: &str, event_type: &str, actor: &str, detail: &str, now: u64, ) -> anyhow::Result<BugEvent>;
    pub fn events_for(&self, bug_id: &str) -> anyhow::Result<Vec<BugEvent>>;
}
```

- `report_agent(title, detail, reporter, now)` / `report_for_triage(input, reporter, now)` — Like `report`, but queue the new record for triage.
- `next_triage`, `duplicate_candidates`, `apply_triage`, `fail_triage` — Triage queue (`bugs.db` schema v2).
- `pending_gh_sync` — Returns main-origin bugs awaiting GitHub issue creation (`gh_sync = 'pending'`), oldest first.
- `events_for` — Returns all append-only events recorded for `bug_id`, oldest first.

Related server types — [`Bug`](#bug), [`BugEvent`](#bugevent), [`BugKind`](#bugkind), [`BugReportInput`](#bugreportinput), [`BugStatus`](#bugstatus), [`GhSync`](#ghsync).


### bugs::judge

Worker agents send raw reports over `fleet/bug_report` (authenticated like `fleet/knowledge_call`; reporter `project:<id>` or `worker:<id>`, plus `/<role>`; the reply is only the bug id). A single background worker classifies `triage = 'pending'` rows with a tool-less, plan-mode session over the `fast` role candidates (`BugJudge` trait; `Verdict` JSON, one retry on invalid output, three attempts on backend failure). A duplicate closes only the new report. New High/Critical bugs and given-up reports are announced to approval Admin chats, at most 5 per hour.
