<!-- synced_at: 3b853f5 -->
# repl-core — API

Public contract, verified from `crates/repl-core/src`. Crate-root re-exports are noted; items not
re-exported are reachable via their module path (e.g. `repl_core::slash::find_spec`). `pub(crate)`
helpers and test helpers are excluded.

External type links:
- `PermissionMode` → crates/harness-core/API.md#PermissionMode

## Re-exports (`src/lib.rs`)
`CoreSnapshot`, `CoreState`, `ReplCore`; all of `api::*`; `ApprovalError`, `ApprovalQueue`,
`ApprovalView`, `sha256_hex`; `ConfineError`, `ConfinedPath`, `PathConfiner`; `LockError`,
`LockHolder`, `SessionLock`; `EventRecorder`, `RecordedEvent`, `export_cast`, `read_recording`;
`TranscriptReducer`; `Completion`, `CompletionItem`, `CompletionProvider`, `ParsedSlash`,
`SLASH_COMMANDS`, `SlashCompleter`, `SlashSpec`, `parse_slash`.

## Module `api` (`src/api.rs`) — re-exported

### Transcript types
```rust
pub struct BlockId(pub u64);                       // Copy, Eq, Ord, Hash
pub enum BlockKind { User, Assistant, Thought, Tool, Error, System }
pub enum FinishStatus { Complete, Failed, Interrupted }
pub struct TranscriptBlock {
    pub id: BlockId, pub kind: BlockKind,
    pub title: Option<String>,                     // single-line, tool blocks
    pub text: String,
    pub status: Option<FinishStatus>,              // None while open
}
pub enum TranscriptOp {                            // #[serde(tag = "op")]
    Append { block: TranscriptBlock },
    Delta { id: BlockId, text: String },
    UpdateTitle { id: BlockId, title: String },
    Finish { id: BlockId, status: FinishStatus },
    Clear,
}
```

### Command / decision types
```rust
pub enum BusyPolicy { Immediate, QueueUntilIdle, Reject }
pub enum ApprovalDecision {                        // #[serde(tag = "kind")]
    AllowOnce, AllowSession, AllowEdited { content: String }, Deny,
}
pub enum NoticeLevel { Info, Warn, Error }
pub struct QueuedItem { pub id: u64, pub text: String } // id is a stable monotonic identifier
pub struct StatusSnapshot {
    pub backend: String,
    pub model: Option<String>, pub reasoning: Option<String>,
    pub mode: Option<PermissionMode>,              // → harness-core
    pub session_id: Option<String>,
    pub busy: bool,                                // core-owned, overwrites SetStatus
    pub queued: usize,                             // core-owned
    pub queued_items: Vec<QueuedItem>,             // core-owned, FIFO previews
}
pub struct CatalogItem { pub id: String, pub description: String }
impl CatalogItem { pub fn new(id: impl Into<String>, description: impl Into<String>) -> Self; }
pub struct CommandInfo { pub name: String, pub aliases: Vec<String>, pub help: String, pub busy_policy: BusyPolicy, pub takes_arg: bool }
pub struct Catalog {                                // Default
    pub commands: Vec<CommandInfo>,                // filled by the core from the slash registry
    pub backends: Vec<CatalogItem>, pub models: Vec<CatalogItem>,
    pub reasoning: Vec<CatalogItem>, pub modes: Vec<CatalogItem>,
    pub sessions: Vec<CatalogItem>, pub roles: Vec<CatalogItem>,
}
```

### `enum ReplCommand`
```rust
pub enum ReplCommand {
    Submit(String),
    SubmitNow(String),          // preempts a running turn, keeps the rest of the queue
    SendQueuedNow(u64),         // promote queued item by stable id, preempting the turn
    DropQueued(u64),            // remove queued item by stable id in any phase
    Cancel,
    DecideApproval { id: u64, shown_hash: Option<String>, decision: ApprovalDecision },
    PickResult { pick_id: u64, value: Option<String> }, // value None = dismissed
    SetStatus(StatusSnapshot),
    UpdateCatalog(Catalog),
    Clear,
}
```

### `enum UiIntent` (`#[serde(tag = "intent")]`)
```rust
pub enum UiIntent {
    OpenPicker { pick_id: u64, command: String, items: Vec<CatalogItem> },
    OpenDiff { path: String },        // unverified; resolve with PathConfiner first
    OpenFile { path: String },
    OpenReplay { target: Option<String> },
    TogglePanel { panel: String },
    OpenShellTerm { command: Option<String> },
    OpenDebug { args: String },
    Dismiss,                          // close turn-scoped pickers and diffs
}
```

### `enum ReplEvent` (`#[serde(tag = "type", content = "data")]`)
```rust
pub enum ReplEvent {
    Transcript(TranscriptOp),
    Notice { level: NoticeLevel, text: String },
    Status(StatusSnapshot),
    Catalog(Catalog),
    HistoryAppend(String),
    ApprovalRequested(ApprovalView),   // → #ApprovalView
    ApprovalResolved { id: u64 },
    Intent(UiIntent),
}
```

### `enum SessionEvent` and `CoreInput`
```rust
pub enum SessionEvent {
    TextDelta { turn: u64, text: String },
    ThoughtDelta { turn: u64, text: String },
    ToolStart { turn: u64, call_id: String, title: String },
    ToolTitle { turn: u64, call_id: String, title: String },
    ToolDelta { turn: u64, call_id: String, text: String },
    ToolEnd { turn: u64, call_id: String, ok: bool },
    TurnEnd { turn: u64 },
    Error { turn: u64, message: String }, // fatal for the turn; warnings must not use this
    Interrupted { turn: u64 },
    ApprovalRequested { turn: u64, view: ApprovalView },
}
impl SessionEvent { pub fn turn(&self) -> u64; }

pub enum CoreInput {
    Cmd(ReplCommand),
    Session(SessionEvent),
    Timer(u64),                       // a token requested by Effect::StartTimer fired
}
```
`turn` is the 1-based ordinal of the `Effect::SendPrompt` that started the turn.

### `enum Effect`
```rust
pub enum Effect {
    Emit(ReplEvent),
    SendPrompt(String),
    CancelTurn,
    ReplyApproval { id: u64, decision: ApprovalDecision },
    RunSlash { name: String, args: String },   // name is canonical, no leading slash
    StartTimer { token: u64, after_ms: u64 },
    PersistHistory(String),
}
```
Effects must be carried out in order; a `RunSlash` must complete before the next effect starts.

## Module `core` (`src/core.rs`) — re-exported

```rust
pub const QUEUE_CAP: usize = 8;
pub const CANCEL_DEADLINE_MS: u64 = 5000;

pub enum CoreState { Idle, Streaming, AwaitingApproval, Cancelling }

pub struct CoreSnapshot {                          // everything needed for a full redraw
    pub state: CoreState, pub turn: u64,
    pub blocks: Vec<TranscriptBlock>, pub status: StatusSnapshot,
    pub catalog: Catalog, pub approvals: Vec<ApprovalView>, pub queued: Vec<String>,
}

pub struct ReplCore { /* opaque */ }
impl ReplCore {
    pub fn new() -> Self;                          // also Default
    pub fn state(&self) -> CoreState;
    pub fn completer(&self) -> Arc<dyn CompletionProvider>;
    pub fn catalog(&self) -> &Catalog;
    pub fn snapshot(&self) -> CoreSnapshot;
    pub fn handle(&mut self, input: CoreInput) -> Vec<Effect>;
}
```
`handle` is the only mutation entry point; it appends an `Effect::Emit(ReplEvent::Status)` when the
status changed.

## Module `reducer` (`src/reducer.rs`) — `TranscriptReducer` re-exported

```rust
pub fn strip_controls(text: &str) -> String;       // removes C0/DEL/C1 except \n and \t

pub struct TranscriptReducer { /* opaque */ }      // Default
impl TranscriptReducer {
    pub fn new() -> Self;
    pub fn blocks(&self) -> &[TranscriptBlock];
    pub fn apply(&mut self, event: &SessionEvent) -> Vec<TranscriptOp>;
    pub fn push_complete(&mut self, kind: BlockKind, title: Option<&str>, text: &str) -> Vec<TranscriptOp>;
    pub fn abort_turn(&mut self, turn: u64, status: FinishStatus) -> Vec<TranscriptOp>;
    pub fn clear(&mut self) -> Vec<TranscriptOp>;
}
```
Invariant: every emitted `Append` is followed by exactly one `Finish`. Events up to and including a
closed turn are ignored.

## Module `slash` (`src/slash.rs`)

```rust
pub enum ArgKind {
    None, Backend, Model /* model then reasoning */, Mode, Session, Role,
    Path,                                  // driver completes from the filesystem
    Words(&'static [(&'static str, &'static str)]),
    Free,
}
pub struct SlashSpec {
    pub name: &'static str,                // includes leading slash
    pub aliases: &'static [&'static str],
    pub usage: &'static str, pub help: &'static str,
    pub busy: BusyPolicy, pub args: ArgKind,
}
impl SlashSpec {
    pub fn takes_arg(&self) -> bool;
    pub fn info(&self) -> CommandInfo;
}

pub const SLASH_COMMANDS: &[SlashSpec];

pub fn find_spec(name: &str) -> Option<&'static SlashSpec>; // canonical or alias
pub struct ParsedSlash { pub spec: &'static SlashSpec, pub args: String }
impl ParsedSlash { pub fn name(&self) -> &'static str; }     // canonical, no slash
pub fn parse_slash(line: &str) -> Option<ParsedSlash>;      // None for unknown/plain text; `!cmd` → /shell
pub fn help_text() -> String;

pub struct CompletionItem { pub insert: String, pub description: String, pub takes_arg: bool }
pub struct Completion {                            // Default
    pub start: usize, pub end: usize,              // byte range to replace
    pub items: Vec<CompletionItem>,
    pub path_prefix: Option<String>,               // set when the driver must complete a path
}
pub trait CompletionProvider: Send + Sync {
    fn complete(&self, line: &str, cursor: usize, catalog: &Catalog) -> Completion;
}
pub struct SlashCompleter;                         // Copy, Default
impl CompletionProvider for SlashCompleter { /* cursor clamped to a char boundary */ }
```
Registered commands: `/help /backend /model /mode /net /session` (aliases `/sessions`, `/resume`)
`/compact /settings` (alias `/config`) `/role /subagent /primer /skills /workers /fleet /ls /read
/shell /thoughts /history /status /stats` (alias `/usage`) `/debug /open /diff /servers /recordings
/replay /record /clear /exit /quit`.

`/settings` uses `ArgKind::Words(SETTINGS_WORDS)` (private const, `(word, description)` pairs completing the first argument: `show`, `account-strategy`, `compact`, `rtk`, `thoughts`, `compact-model`, `compact-reasoning`, `advisor-model`, `role`, `subagent`, `replay`, `reset`). The list is static and hand-maintained: `repl-core` has no `harness-agent` dependency, so it is not generated from `harness_agent::settings::SETTINGS_DESCRIPTORS`.

## Module `approval` (`src/approval.rs`) — fully re-exported

```rust
pub fn sha256_hex(data: &[u8]) -> String;          // lowercase hex

pub struct ApprovalView { pub id: u64, pub tool: String, pub summary: String, pub diff_hash: Option<String>, pub diff_path: Option<String> }

pub enum ApprovalError {
    Unknown { id: u64 },
    StaleHash { id: u64 },                          // decision refers to a different diff
    NothingToEdit { id: u64 },                      // AllowEdited on a request with no diff
}
// Display + std::error::Error

pub struct ApprovalQueue { /* opaque */ }           // Default
impl ApprovalQueue {
    pub fn new() -> Self;
    pub fn push(&mut self, view: ApprovalView);    // existing id replaces in place
    pub fn get(&self, id: u64) -> Option<&ApprovalView>;
    pub fn pending(&self) -> impl Iterator<Item = &ApprovalView>;
    pub fn is_empty(&self) -> bool;
    pub fn decide(&mut self, id: u64, shown_hash: Option<&str>, decision: &ApprovalDecision)
        -> Result<ApprovalView, ApprovalError>;
    pub fn drain(&mut self) -> Vec<ApprovalView>;
}
```
Error conditions: `Unknown` if no pending id; `StaleHash` if `shown_hash != diff_hash` (request
stays pending); `NothingToEdit` if `AllowEdited` on a request without a diff.

## Module `lock` (`src/lock.rs`) — re-exported

```rust
pub const DEFAULT_FRONTEND: &str = "terminal";

pub struct LockHolder { pub pid: u32, pub frontend: String }

pub enum LockError {
    AlreadyLocked { path: PathBuf, holder: Option<LockHolder> }, // holder None if incomplete
    NoLockDir,                                      // neither XDG_RUNTIME_DIR nor HOME set
    Unsupported,                                    // non-Unix
    Io { path: PathBuf, source: io::Error },
}
// Display + std::error::Error

pub struct SessionLock { /* opaque, released on drop */ }
impl SessionLock {
    pub fn try_acquire(server_url: &str, session_id: &str) -> Result<Self, LockError>;
    pub fn try_acquire_as(server_url: &str, session_id: &str, frontend: &str) -> Result<Self, LockError>;
    #[cfg(unix)]
    pub fn try_acquire_in(dir: &Path, server_url: &str, session_id: &str, frontend: &str)
        -> Result<Self, LockError>;
    #[cfg(not(unix))]
    pub fn try_acquire_in(..) -> Result<Self, LockError>;   // always Err(Unsupported)
    pub fn path(&self) -> &Path;
}
```
Preconditions: lock dir must be a real `0700` directory owned by the current user; the lock file is
`0600`, opened `O_NOFOLLOW`, regular file only. The lock is advisory (`flock`) and the file is never
unlinked.

## Module `confiner` (`src/confiner.rs`) — fully re-exported

```rust
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

pub enum ConfinedPath { InsideWorkspace(PathBuf), OutsideWorkspace(PathBuf) }

pub enum ConfineError {
    Io { path: PathBuf, source: io::Error },
    NotRegularFile(PathBuf),
    TooLarge { path: PathBuf, size: u64 },
}
// Display + std::error::Error

pub struct PathConfiner { /* opaque */ }
impl PathConfiner {
    pub fn new(workspace_root: impl AsRef<Path>) -> Result<Self, ConfineError>;
    pub fn root(&self) -> &Path;
    pub fn resolve(&self, path: &str) -> Result<ConfinedPath, ConfineError>;
}
```
`resolve` canonicalizes (symlinks, `..`) and enforces the regular-file and 50 MiB rules; it does not
deny outside paths.

## Module `record` (`src/record.rs`) — re-exported

```rust
pub struct RecordedEvent { pub t: f64, pub event: ReplEvent }

pub struct EventRecorder<W: Write> { /* opaque */ }
impl EventRecorder<BufWriter<File>> {
    pub fn create(path: &Path) -> anyhow::Result<Self>;   // 0600, create_new, O_NOFOLLOW
}
impl<W: Write> EventRecorder<W> {
    pub fn new(out: W) -> Self;
    pub fn record(&mut self, event: &ReplEvent) -> anyhow::Result<()>;
    pub fn record_at(&mut self, elapsed: Duration, event: &ReplEvent) -> anyhow::Result<()>;
    pub fn finish(self) -> anyhow::Result<W>;      // flushes held text; drop without it loses it
}

pub fn read_recording(reader: impl BufRead) -> anyhow::Result<Vec<RecordedEvent>>;
pub fn export_cast(events: &[RecordedEvent], width: u16, height: u16, out: impl Write) -> anyhow::Result<()>;
```
Recording lines are `{"t": f64, "event": ReplEvent}`; all string values are redacted. `read_recording`
rejects input over the shared `.cast` size limit. `export_cast` is deterministic (asciicast v2).

## Error conditions & invariants

- The core performs no I/O; only `lock`, `confiner`, `record` do.
- Approvals are accepted only on an exact hash match.
- Cancellation, turn end and late requests never leave the agent waiting on an approval.
- Stale-turn events cannot alter the transcript; every opened block is finished.
- Queue (`QUEUE_CAP`), block count, tool output and recording input are bounded.
