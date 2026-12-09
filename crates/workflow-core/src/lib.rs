//! Sans-IO workflow seam (orchestrator plan §6).
//!
//! A [`Workflow`] is a deterministic state machine: it receives [`WorkflowEvent`]s and returns
//! [`WorkflowStep`] effects for an executor to run. It never touches the network, filesystem or
//! clock; time arrives as `now_ms` inside events, and the whole state is one JSON value that the
//! executor persists after every call.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod design_loop;
pub mod direct;

pub use design_loop::DesignLoop;
pub use direct::Direct;

pub trait Workflow: Send + Sync {
    fn name(&self) -> &'static str;
    fn start(&self, ctx: &WorkflowCtx) -> (Value, Vec<WorkflowStep>);
    fn on_event(&self, state: &mut Value, ev: WorkflowEvent) -> Vec<WorkflowStep>;
}

/// Serializes a workflow's typed state, returning a structured error state and `Outcome::Failed`
/// step if serialization fails instead of silently falling back to `Value::Null`.
pub(crate) fn serialize_state<T: Serialize>(
    workflow_name: &str,
    state: &T,
) -> Result<Value, (Value, WorkflowStep)> {
    serde_json::to_value(state).map_err(|err| {
        let value = serde_json::json!({
            "error": "serialization_failed",
            "detail": err.to_string(),
        });
        let step = WorkflowStep::Done(Outcome::Failed {
            reason: format!("failed to serialize {workflow_name} state: {err}"),
        });
        (value, step)
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowCtx {
    pub id: String,
    pub now_ms: u64,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WorkflowStep {
    PromptManager(String),
    PromptMain(String),
    AskHuman {
        ask_id: String,
        question: String,
        options: Vec<String>,
        ttl_secs: u64,
    },
    /// Run concurrently; deliver exactly one `AgentResult` per `call_id`.
    RunAgents(Vec<AgentCall>),
    WriteArtifact {
        key: ArtifactKey,
        bytes: Vec<u8>,
        sha256: [u8; 32],
    },
    Emit(ProgressNote),
    Wait,
    Done(Outcome),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentCall {
    pub call_id: String,
    pub target: AgentTarget,
    pub prompt: String,
    pub tools: ToolGrant,
    pub output: OutputContract,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTarget {
    Main,
    Manager,
    /// Isolated snapshot/fork Chair session seeded from `initiator`. The executor must never
    /// resume or mutate the initiator's live session (`project.manager_session_id`).
    ChairIsolated {
        initiator: Box<AgentTarget>,
    },
    /// `spec_ref` is resolved against operator configuration only.
    Panelist {
        id: String,
        spec_ref: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGrant {
    None,
    ReadOnly,
    DesignReview,
    DesignEdit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputContract {
    /// Name of the validated tool; a fenced block of the same name is the fallback.
    ToolCall(String),
    Fenced(String),
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKey {
    Brief,
    Draft(u32),
    Ledger,
    Review { round: u32, panelist: String },
    Final,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressNote {
    pub phase: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed {
        summary: String,
    },
    Adopted {
        sha256: String,
        artifact_key: ArtifactKey,
        summary: String,
    },
    SavedOnly {
        sha256: String,
        artifact_key: ArtifactKey,
    },
    Cancelled {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WorkflowEvent {
    ManagerReport(Value),
    HumanReply {
        ask_id: String,
        choice: Option<usize>,
        text: Option<String>,
        now_ms: u64,
    },
    MainNote(String),
    Timeout {
        now_ms: u64,
    },
    AgentResult {
        call_id: String,
        now_ms: u64,
        outcome: AgentOutcome,
    },
    ArtifactWritten {
        key: ArtifactKey,
        ok: bool,
    },
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentOutcome {
    Ok {
        /// Validated tool-call input, or `null` to fall back to the fenced block in `text_tail`.
        payload: Value,
        text_tail: String,
        usage: AgentUsage,
        effective_target: String,
    },
    /// The executor reports this only after its fallback chain is exhausted.
    Failed { kind: FailKind, detail: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    Quota,
    Timeout,
    InvalidOutput,
    BackendCrash,
    Unavailable,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentUsage {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cost_usd: f64,
}

#[derive(Clone, Default)]
pub struct WorkflowRegistry(BTreeMap<&'static str, Arc<dyn Workflow>>);

impl WorkflowRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtins() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(Direct));
        registry.register(Arc::new(DesignLoop));
        registry
    }

    /// Registers under `workflow.name()`, replacing any previous entry.
    pub fn register(&mut self, workflow: Arc<dyn Workflow>) {
        self.0.insert(workflow.name(), workflow);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Workflow>> {
        self.0.get(name).cloned()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.0.keys().copied().collect()
    }
}

pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    sha256_bytes(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_and_sha256() {
        assert_eq!(
            WorkflowRegistry::with_builtins().names(),
            ["design_loop", "direct"]
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    struct FailingSerialize;

    impl Serialize for FailingSerialize {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("boom"))
        }
    }

    #[test]
    fn serialize_state_failure_returns_structured_error() {
        let err = serialize_state("direct", &FailingSerialize).unwrap_err();
        assert_eq!(
            err.0,
            serde_json::json!({
                "error": "serialization_failed",
                "detail": "boom",
            })
        );
        assert!(matches!(
            err.1,
            WorkflowStep::Done(Outcome::Failed { ref reason })
                if reason.contains("failed to serialize direct state: boom")
        ));
    }
}
