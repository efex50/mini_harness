//! Types crossing the core boundary: commands in, events and effects out.

use harness_core::permission::PermissionMode;
use serde::{Deserialize, Serialize};

use crate::approval::ApprovalView;

/// Identifier of one transcript block, unique for the lifetime of a core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BlockId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    User,
    Assistant,
    Thought,
    Tool,
    Error,
    System,
}

/// How a block ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishStatus {
    Complete,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptBlock {
    pub id: BlockId,
    pub kind: BlockKind,
    /// Single-line label (tool blocks).
    pub title: Option<String>,
    pub text: String,
    /// `None` while the block is still open.
    pub status: Option<FinishStatus>,
}

/// Append-only transcript patches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TranscriptOp {
    Append { block: TranscriptBlock },
    Delta { id: BlockId, text: String },
    UpdateTitle { id: BlockId, title: String },
    Finish { id: BlockId, status: FinishStatus },
    Clear,
}

/// What happens to a command submitted while a turn is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusyPolicy {
    Immediate,
    QueueUntilIdle,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    /// Allow, replacing the proposed file content with the user's edit.
    AllowEdited {
        content: String,
    },
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}

/// One prompt or slash command waiting in the turn queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedItem {
    /// Stable monotonic identifier (avoids index races between UI and core).
    pub id: u64,
    /// Single-line display preview of the queued prompt/command.
    pub text: String,
}

/// Session facts shown in prompts and status lines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub backend: String,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub mode: Option<PermissionMode>,
    pub session_id: Option<String>,
    /// Owned by the core; values supplied through `SetStatus` are overwritten.
    pub busy: bool,
    /// Owned by the core, like `busy`.
    pub queued: usize,
    /// Owned by the core; previews of queued items in FIFO order.
    #[serde(default)]
    pub queued_items: Vec<QueuedItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogItem {
    pub id: String,
    pub description: String,
}

impl CatalogItem {
    pub fn new(id: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    pub aliases: Vec<String>,
    pub help: String,
    pub busy_policy: BusyPolicy,
    pub takes_arg: bool,
}

/// Cached values used for completion and pickers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Catalog {
    /// Filled by the core from the slash registry.
    pub commands: Vec<CommandInfo>,
    pub backends: Vec<CatalogItem>,
    pub models: Vec<CatalogItem>,
    pub reasoning: Vec<CatalogItem>,
    pub modes: Vec<CatalogItem>,
    pub sessions: Vec<CatalogItem>,
    pub roles: Vec<CatalogItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplCommand {
    Submit(String),
    /// Submit immediately: preempts any running turn without clearing the rest of the queue.
    SubmitNow(String),
    /// Promote a queued item (by stable id) to run immediately, preempting any running turn.
    SendQueuedNow(u64),
    /// Remove a queued item (by stable id) in any phase.
    DropQueued(u64),
    Cancel,
    DecideApproval {
        id: u64,
        /// Hash of the diff the user was looking at; `None` when no diff was shown.
        shown_hash: Option<String>,
        decision: ApprovalDecision,
    },
    PickResult {
        pick_id: u64,
        /// `None` when the picker was dismissed.
        value: Option<String>,
    },
    SetStatus(StatusSnapshot),
    UpdateCatalog(Catalog),
    Clear,
}

/// Requests for frontend-specific UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "intent", rename_all = "snake_case")]
pub enum UiIntent {
    OpenPicker {
        pick_id: u64,
        command: String,
        items: Vec<CatalogItem>,
    },
    /// Paths are unverified; resolve them with [`crate::PathConfiner`] before opening.
    OpenDiff {
        path: String,
    },
    OpenFile {
        path: String,
    },
    OpenReplay {
        target: Option<String>,
    },
    TogglePanel {
        panel: String,
    },
    OpenShellTerm {
        command: Option<String>,
    },
    OpenDebug {
        args: String,
    },
    /// Close turn-scoped pickers and diffs.
    Dismiss,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ReplEvent {
    Transcript(TranscriptOp),
    Notice { level: NoticeLevel, text: String },
    Status(StatusSnapshot),
    Catalog(Catalog),
    HistoryAppend(String),
    ApprovalRequested(ApprovalView),
    ApprovalResolved { id: u64 },
    Intent(UiIntent),
}

/// Streaming input from the agent session.
///
/// `turn` is the 1-based ordinal of the [`Effect::SendPrompt`] that started the turn; the driver
/// counts them so that late events from a cancelled turn can be told apart from the current one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    TextDelta {
        turn: u64,
        text: String,
    },
    ThoughtDelta {
        turn: u64,
        text: String,
    },
    ToolStart {
        turn: u64,
        call_id: String,
        title: String,
    },
    /// Updated title for an already open tool call.
    ToolTitle {
        turn: u64,
        call_id: String,
        title: String,
    },
    /// A chunk of tool output, appended to earlier chunks.
    ToolDelta {
        turn: u64,
        call_id: String,
        text: String,
    },
    ToolEnd {
        turn: u64,
        call_id: String,
        ok: bool,
    },
    TurnEnd {
        turn: u64,
    },
    /// Fatal for the turn. Non-fatal warnings must not be sent as this.
    Error {
        turn: u64,
        message: String,
    },
    Interrupted {
        turn: u64,
    },
    ApprovalRequested {
        turn: u64,
        view: ApprovalView,
    },
}

impl SessionEvent {
    pub fn turn(&self) -> u64 {
        match self {
            Self::TextDelta { turn, .. }
            | Self::ThoughtDelta { turn, .. }
            | Self::ToolStart { turn, .. }
            | Self::ToolTitle { turn, .. }
            | Self::ToolDelta { turn, .. }
            | Self::ToolEnd { turn, .. }
            | Self::TurnEnd { turn }
            | Self::Error { turn, .. }
            | Self::Interrupted { turn }
            | Self::ApprovalRequested { turn, .. } => *turn,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreInput {
    Cmd(ReplCommand),
    Session(SessionEvent),
    /// A timer requested by [`Effect::StartTimer`] fired.
    Timer(u64),
}

/// Work for the driver. Effects must be carried out in order, and a [`Effect::RunSlash`] must
/// complete before the following effect starts (queued commands and prompts rely on this).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Emit(ReplEvent),
    SendPrompt(String),
    CancelTurn,
    ReplyApproval {
        id: u64,
        decision: ApprovalDecision,
    },
    /// `name` is the canonical command name without the leading slash.
    RunSlash {
        name: String,
        args: String,
    },
    StartTimer {
        token: u64,
        after_ms: u64,
    },
    PersistHistory(String),
}
