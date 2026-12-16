//! Typed view of the Main Agent event stream (`main/event` ctl notifications).
//!
//! The wire frame is [`MainEventFrame`] `{id, ts_ms, kind, payload}`; [`MainEventFrame::body`]
//! gives the typed [`MainEventBody`]. Three payload families exist, which differ only in their
//! *inner* tag (the frame `kind` is always authoritative):
//!
//! * **Forwarded AdminAgent events** (`agent`, `thought`, `tool_call`, `tool_update`, `status`,
//!   `config_updated`, `blocked`, `approval_request`, `approval_resolved`, `tool`, `user`,
//!   `turn_start`, `reset`, `turn_done`, `error`): the payload carries `"kind": <kind>`.
//! * **Hub-native events** (`mode_changed`, `compacted`, `queue_updated`, `ask_human`,
//!   `ask_resolved`, `handoff_*`): the payload has no inner tag.
//! * **Fleet-forwarded events** (`provision_card`, `provision_resolved`, `worker_approval`,
//!   `worker_approval_resolved`): the payload is the server's `FleetEvent` JSON, tagged with
//!   `"type"` (e.g. `provision_requested` for `provision_card`).
//!
//! Compatibility rules:
//!
//! * Decoding never fails ([`MainEventBody::from_parts`]): an unknown kind, or a known kind whose
//!   payload is not an object / has a wrong-typed numeric field, becomes
//!   [`MainEventBody::Unknown`] carrying the raw payload unchanged.
//! * Payload structs ignore unknown fields (a newer server never breaks an older client) and
//!   default missing ones. Consequently re-encoding a known kind **drops** fields this crate does
//!   not know; only `Unknown` re-encodes byte-for-byte.
//! * Text, optional-text and bool fields are decoded leniently (a wrong-typed value never turns a
//!   whole event into `Unknown`): strings keep their value, `null`/missing become `""`/`None`/
//!   `false`, other JSON values become their compact JSON text (bools: `false`).
//! * Fields the producers always emit are always serialized (`Option` -> `null`); fields that are
//!   sometimes absent are skipped when `None`. Field order equals the producers' `json!` order.
//! * The inner tag is not a struct field: it is ignored on decode and re-added by
//!   [`MainEventBody::to_payload`].

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

// ---------------------------------------------------------------------------------------------
// Frame
// ---------------------------------------------------------------------------------------------

/// The exact wire frame of one `main/event` notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MainEventFrame {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub ts_ms: u64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub payload: Value,
}

impl MainEventFrame {
    /// Builds a frame from a typed body (`kind` and `payload` come from the body).
    pub fn new(id: u64, ts_ms: u64, body: &MainEventBody) -> Self {
        Self {
            id,
            ts_ms,
            kind: body.kind().to_owned(),
            payload: body.to_payload(),
        }
    }

    /// Typed view of this frame (never fails; see [`MainEventBody::from_parts`]).
    pub fn body(&self) -> MainEventBody {
        MainEventBody::from_parts(&self.kind, self.payload.clone())
    }
}

// ---------------------------------------------------------------------------------------------
// Lenient field decoders
// ---------------------------------------------------------------------------------------------

fn text_of(value: Value) -> String {
    match value {
        Value::String(s) => s,
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn lenient_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(text_of(Value::deserialize(d)?))
}

fn lenient_opt_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Null => None,
        Value::String(s) => Some(s),
        other => Some(other.to_string()),
    })
}

fn lenient_bool<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(matches!(Value::deserialize(d)?, Value::Bool(true)))
}

fn lenient_opt_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Bool(b) => Some(b),
        _ => None,
    })
}

fn lenient_string_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Array(items) => items.into_iter().map(text_of).collect(),
        _ => Vec::new(),
    })
}

fn lenient_values<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Value>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Array(items) => items,
        _ => Vec::new(),
    })
}

// ---------------------------------------------------------------------------------------------
// Payload structs: forwarded AdminAgent kinds (inner tag `"kind"`)
// ---------------------------------------------------------------------------------------------

/// `user`, `agent`, `thought`, `status`, `error`: `{text}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TextPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub text: String,
}

/// `tool_call`: `{id, title, status}` (all strings).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCallPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub id: String,
    #[serde(deserialize_with = "lenient_string")]
    pub title: String,
    #[serde(deserialize_with = "lenient_string")]
    pub status: String,
}

/// `tool_update`: `{id, title, status, output}`; the optional fields are always present (`null`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolUpdatePayload {
    #[serde(deserialize_with = "lenient_string")]
    pub id: String,
    #[serde(deserialize_with = "lenient_opt_string")]
    pub title: Option<String>,
    #[serde(deserialize_with = "lenient_opt_string")]
    pub status: Option<String>,
    #[serde(deserialize_with = "lenient_opt_string")]
    pub output: Option<String>,
}

/// `config_updated`: `{status}` where `status` is the server's opaque agent status object.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigUpdatedPayload {
    pub status: Value,
}

/// `blocked`: `{title, reason?}`; `reason` is absent for blocked ACP methods.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BlockedPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub title: String,
    #[serde(
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<String>,
}

/// `approval_request`: `{req_id, tool, summary, args, required_level}`.
///
/// `args` is the opaque approval view of the tool arguments (not blocklisted on the Main stream
/// today); `required_level` is the snake_case admin level (`viewer|operator|admin`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalRequestPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub req_id: String,
    #[serde(deserialize_with = "lenient_string")]
    pub tool: String,
    #[serde(deserialize_with = "lenient_string")]
    pub summary: String,
    pub args: Value,
    #[serde(deserialize_with = "lenient_string")]
    pub required_level: String,
}

/// `approval_resolved`: `{req_id, allowed, by, source}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalResolvedPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub req_id: String,
    #[serde(deserialize_with = "lenient_bool")]
    pub allowed: bool,
    #[serde(deserialize_with = "lenient_string")]
    pub by: String,
    #[serde(deserialize_with = "lenient_string")]
    pub source: String,
}

/// `tool`: `{name, summary, is_error}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolSummaryPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub name: String,
    #[serde(deserialize_with = "lenient_string")]
    pub summary: String,
    #[serde(deserialize_with = "lenient_bool")]
    pub is_error: bool,
}

/// `turn_start`: `{backend}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnStartPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub backend: String,
}

/// `reset`: no fields (only the inner `kind` tag).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ResetPayload {}

/// `turn_done`: `{ok, stop_reason?}` on success, `{ok:false, error?}` on failure.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnDonePayload {
    /// `None` when absent or not a JSON bool; see [`TurnDonePayload::ok_or_default`].
    #[serde(
        deserialize_with = "lenient_opt_bool",
        skip_serializing_if = "Option::is_none"
    )]
    pub ok: Option<bool>,
    #[serde(
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub stop_reason: Option<String>,
    #[serde(
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
}

impl TurnDonePayload {
    /// `ok` when present, otherwise "no error text means success".
    pub fn ok_or_default(&self) -> bool {
        self.ok
            .unwrap_or(self.error.as_deref().unwrap_or("").is_empty())
    }
}

// ---------------------------------------------------------------------------------------------
// Payload structs: hub-native kinds (no inner tag)
// ---------------------------------------------------------------------------------------------

/// `mode_changed`: `{approval_mode}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModeChangedPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub approval_mode: String,
}

/// `compacted`: `{turns, chars, reason, idle_secs}`; `idle_secs` is always present (`null`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactedPayload {
    pub turns: u64,
    pub chars: u64,
    #[serde(deserialize_with = "lenient_string")]
    pub reason: String,
    pub idle_secs: Option<u64>,
}

/// `queue_updated`: `{queued, items}`; `items` are opaque inbox messages.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueUpdatedPayload {
    pub queued: u64,
    #[serde(deserialize_with = "lenient_values")]
    pub items: Vec<Value>,
}

/// One pending human question (`ToolAsk` / `PendingAsk` on the server).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AskView {
    #[serde(deserialize_with = "lenient_string")]
    pub ask_id: String,
    #[serde(deserialize_with = "lenient_string")]
    pub question: String,
    #[serde(deserialize_with = "lenient_string_vec")]
    pub options: Vec<String>,
    pub expires_at: u64,
}

/// `ask_human`: `{ask}` for a tool ask, `{handoff_id, ask}` for a workflow ask.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AskHumanPayload {
    #[serde(
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub handoff_id: Option<String>,
    pub ask: AskView,
}

/// `ask_resolved`: `{ask_id}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AskResolvedPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub ask_id: String,
}

/// `handoff_note`: `{id, text}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffNotePayload {
    #[serde(deserialize_with = "lenient_string")]
    pub id: String,
    #[serde(deserialize_with = "lenient_string")]
    pub text: String,
}

/// Workflow progress note: `{id, phase, summary}`. `phase` and `summary` are *required* so the
/// untagged [`HandoffProgressPayload`] can tell this shape from [`HandoffStepPayload`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandoffPhasePayload {
    #[serde(default, deserialize_with = "lenient_string")]
    pub id: String,
    #[serde(deserialize_with = "lenient_string")]
    pub phase: String,
    #[serde(deserialize_with = "lenient_string")]
    pub summary: String,
}

/// Subagent progress tick: `{id, event, title}`; `event`/`title` are always present (`null`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffStepPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub id: String,
    pub event: Option<Value>,
    pub title: Option<Value>,
}

/// `handoff_progress`: two producer shapes, tried in order (`Phase`, then `Step`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HandoffProgressPayload {
    Phase(HandoffPhasePayload),
    Step(HandoffStepPayload),
}

/// `handoff_done`: `{id, state, outcome}`; `state` and `outcome` are opaque server values.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffDonePayload {
    #[serde(deserialize_with = "lenient_string")]
    pub id: String,
    pub state: Value,
    pub outcome: Value,
}

/// `handoff_error`: `{id, error}`; `error` is kept opaque.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffErrorPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub id: String,
    pub error: Value,
}

// ---------------------------------------------------------------------------------------------
// Payload structs: fleet-forwarded kinds (inner tag `"type"`)
// ---------------------------------------------------------------------------------------------

/// `provision_card` (`type: provision_requested`).
///
/// `request` is the server's `ProvisionKind` JSON, e.g. `{"kind":"worker","profile":"restricted",
/// "tags":["gpu"]}`; use [`ProvisionCardPayload::profile`] / [`ProvisionCardPayload::tags`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvisionCardPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub id: String,
    #[serde(deserialize_with = "lenient_string")]
    pub name: String,
    pub request: Value,
    #[serde(deserialize_with = "lenient_string")]
    pub origin: String,
    #[serde(deserialize_with = "lenient_string")]
    pub note: String,
    #[serde(deserialize_with = "lenient_string")]
    pub params_hash: String,
    pub expires_at: u64,
}

impl ProvisionCardPayload {
    /// `request.profile` when it is a string.
    pub fn profile(&self) -> Option<&str> {
        self.request.get("profile").and_then(Value::as_str)
    }

    /// `request.tags` (string entries only); empty when absent.
    pub fn tags(&self) -> Vec<String> {
        self.request
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// `provision_resolved` (`type: provision_resolved`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvisionResolvedPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub id: String,
    #[serde(deserialize_with = "lenient_bool")]
    pub approved: bool,
    #[serde(deserialize_with = "lenient_string")]
    pub by: String,
    #[serde(deserialize_with = "lenient_string")]
    pub source: String,
}

/// `worker_approval` (`type: worker_approval_requested`); `task_id` is always present (`null`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerApprovalPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub approval_id: String,
    #[serde(deserialize_with = "lenient_string")]
    pub worker_id: String,
    #[serde(deserialize_with = "lenient_opt_string")]
    pub task_id: Option<String>,
    #[serde(deserialize_with = "lenient_string")]
    pub owner: String,
    #[serde(deserialize_with = "lenient_string")]
    pub title: String,
    pub created_ms: u64,
}

/// `worker_approval_resolved` (`type: worker_approval_resolved`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerApprovalResolvedPayload {
    #[serde(deserialize_with = "lenient_string")]
    pub approval_id: String,
    #[serde(deserialize_with = "lenient_string")]
    pub worker_id: String,
    #[serde(deserialize_with = "lenient_bool")]
    pub allowed: bool,
    #[serde(deserialize_with = "lenient_string")]
    pub by: String,
    #[serde(deserialize_with = "lenient_string")]
    pub source: String,
}

// ---------------------------------------------------------------------------------------------
// Typed body
// ---------------------------------------------------------------------------------------------

/// Where the inner tag of a payload lives.
#[derive(Clone, Copy)]
enum Tag {
    /// Hub-native: no inner tag.
    None,
    /// Forwarded AdminAgent event: `"kind": <frame kind>`.
    Kind,
    /// Fleet-forwarded event: `"type": <FleetEvent tag>`.
    Type(&'static str),
}

/// Serializes `payload` and re-inserts the inner tag as the first key.
fn encode<T: Serialize>(payload: &T, tag: Tag, kind: &str) -> Value {
    let body = serde_json::to_value(payload).unwrap_or(Value::Null);
    let (key, value) = match tag {
        Tag::None => return body,
        Tag::Kind => ("kind", kind),
        Tag::Type(ty) => ("type", ty),
    };
    let Value::Object(fields) = body else {
        return body;
    };
    let mut out = Map::new();
    out.insert(key.to_owned(), Value::String(value.to_owned()));
    out.extend(fields);
    Value::Object(out)
}

/// Only JSON objects decode: serde would otherwise accept an array as a positional struct.
fn decode<T: DeserializeOwned>(payload: &Value) -> Option<T> {
    if !payload.is_object() {
        return None;
    }
    T::deserialize(payload).ok()
}

/// One row per known kind: `Variant(PayloadType) = "frame kind", inner tag;`.
macro_rules! main_events {
    ($($variant:ident($ty:ty) = $kind:literal, $tag:expr;)+) => {
        /// Typed Main Agent event; one variant per known frame kind.
        #[derive(Debug, Clone, PartialEq)]
        pub enum MainEventBody {
            $(
                #[doc = concat!("Frame kind `", $kind, "`.")]
                $variant($ty),
            )+
            /// Unknown kind, or a known kind whose payload did not decode. Keeps the raw payload.
            Unknown { kind: String, payload: Value },
        }

        /// Every known frame kind string.
        pub const KINDS: &[&str] = &[$($kind),+];

        impl MainEventBody {
            /// The frame `kind` of this event.
            pub fn kind(&self) -> &str {
                match self {
                    $(Self::$variant(_) => $kind,)+
                    Self::Unknown { kind, .. } => kind,
                }
            }

            /// The wire payload, with the inner tag (`kind` / `type`) re-inserted where the
            /// producer has one. `Unknown` returns its payload unchanged.
            pub fn to_payload(&self) -> Value {
                match self {
                    $(Self::$variant(p) => encode(p, $tag, $kind),)+
                    Self::Unknown { payload, .. } => payload.clone(),
                }
            }

            /// Decodes a frame `kind` + payload. Never fails: unknown kinds and payloads that do
            /// not decode (not an object, wrong-typed numbers, ...) become `Unknown`.
            pub fn from_parts(kind: &str, payload: Value) -> Self {
                let known = match kind {
                    $($kind => decode::<$ty>(&payload).map(Self::$variant),)+
                    _ => None,
                };
                known.unwrap_or_else(|| Self::Unknown {
                    kind: kind.to_owned(),
                    payload,
                })
            }
        }
    };
}

main_events! {
    User(TextPayload) = "user", Tag::Kind;
    Agent(TextPayload) = "agent", Tag::Kind;
    Thought(TextPayload) = "thought", Tag::Kind;
    Status(TextPayload) = "status", Tag::Kind;
    Error(TextPayload) = "error", Tag::Kind;
    ToolCall(ToolCallPayload) = "tool_call", Tag::Kind;
    ToolUpdate(ToolUpdatePayload) = "tool_update", Tag::Kind;
    ConfigUpdated(ConfigUpdatedPayload) = "config_updated", Tag::Kind;
    Blocked(BlockedPayload) = "blocked", Tag::Kind;
    ApprovalRequest(ApprovalRequestPayload) = "approval_request", Tag::Kind;
    ApprovalResolved(ApprovalResolvedPayload) = "approval_resolved", Tag::Kind;
    Tool(ToolSummaryPayload) = "tool", Tag::Kind;
    TurnStart(TurnStartPayload) = "turn_start", Tag::Kind;
    Reset(ResetPayload) = "reset", Tag::Kind;
    TurnDone(TurnDonePayload) = "turn_done", Tag::Kind;
    ModeChanged(ModeChangedPayload) = "mode_changed", Tag::None;
    Compacted(CompactedPayload) = "compacted", Tag::None;
    QueueUpdated(QueueUpdatedPayload) = "queue_updated", Tag::None;
    AskHuman(AskHumanPayload) = "ask_human", Tag::None;
    AskResolved(AskResolvedPayload) = "ask_resolved", Tag::None;
    HandoffNote(HandoffNotePayload) = "handoff_note", Tag::None;
    HandoffProgress(HandoffProgressPayload) = "handoff_progress", Tag::None;
    HandoffDone(HandoffDonePayload) = "handoff_done", Tag::None;
    HandoffError(HandoffErrorPayload) = "handoff_error", Tag::None;
    ProvisionCard(ProvisionCardPayload) = "provision_card", Tag::Type("provision_requested");
    ProvisionResolved(ProvisionResolvedPayload) = "provision_resolved", Tag::Type("provision_resolved");
    WorkerApproval(WorkerApprovalPayload) = "worker_approval", Tag::Type("worker_approval_requested");
    WorkerApprovalResolved(WorkerApprovalResolvedPayload) = "worker_approval_resolved", Tag::Type("worker_approval_resolved");
}
