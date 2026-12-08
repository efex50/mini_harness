//! Design-loop output tools (`design_review`, `design_edit`) and their per-call capture slot.
//!
//! The tools have no side effect: the harness only records the first valid payload of a call.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use workflow_core::design_loop::{
    DesignEditPayload, DesignReviewPayload, MAX_DRAFT_BYTES, MAX_REVIEW_BYTES, parse_fenced_edit,
    parse_fenced_review,
};

use super::{DESIGN_EDIT_TOOL, DESIGN_REVIEW_TOOL, Toolset};

/// Serialized size cap of an edit call (the draft plus dispositions and changelog).
const MAX_EDIT_CALL_BYTES: usize = MAX_DRAFT_BYTES + 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesignTool {
    Review,
    Edit,
}

impl DesignTool {
    pub fn name(self) -> &'static str {
        match self {
            Self::Review => DESIGN_REVIEW_TOOL,
            Self::Edit => DESIGN_EDIT_TOOL,
        }
    }

    pub fn toolset(self) -> Toolset {
        match self {
            Self::Review => Toolset::DesignReview,
            Self::Edit => Toolset::DesignEdit,
        }
    }
}

/// Slot for one `call_id`: accepts at most one valid payload.
#[derive(Debug)]
pub struct DesignCapture {
    tool: DesignTool,
    call_id: String,
    slot: Mutex<Option<Value>>,
}

impl DesignCapture {
    pub fn new(tool: DesignTool, call_id: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            tool,
            call_id: call_id.into(),
            slot: Mutex::new(None),
        })
    }

    pub fn tool(&self) -> DesignTool {
        self.tool
    }

    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// The accepted payload, if any.
    pub fn payload(&self) -> Option<Value> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn validate(&self, args: &Value) -> Result<(), String> {
        let size = args.to_string().len();
        match self.tool {
            DesignTool::Review => {
                if size > MAX_REVIEW_BYTES {
                    return Err(format!("payload exceeds {MAX_REVIEW_BYTES} bytes"));
                }
                let review: DesignReviewPayload = serde_json::from_value(args.clone())
                    .map_err(|e| format!("invalid payload: {e}"))?;
                self.check_call_id(&review)
            }
            DesignTool::Edit => {
                if size > MAX_EDIT_CALL_BYTES {
                    return Err(format!("payload exceeds {MAX_EDIT_CALL_BYTES} bytes"));
                }
                let edit: DesignEditPayload = serde_json::from_value(args.clone())
                    .map_err(|e| format!("invalid payload: {e}"))?;
                if edit.draft_markdown.len() > MAX_DRAFT_BYTES {
                    return Err(format!("draft_markdown exceeds {MAX_DRAFT_BYTES} bytes"));
                }
                Ok(())
            }
        }
    }

    fn check_call_id(&self, review: &DesignReviewPayload) -> Result<(), String> {
        if review.call_id != self.call_id {
            return Err(format!("call_id must be `{}`", self.call_id));
        }
        Ok(())
    }

    /// A tool call by the session. Invalid calls leave the slot free for a corrected one.
    pub fn submit(&self, tool_name: &str, args: &Value) -> Result<String, String> {
        if tool_name != self.tool.name() {
            return Err(format!("`{tool_name}` is not active for this call"));
        }
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return Err(format!(
                "{tool_name} was already accepted for call `{}`",
                self.call_id
            ));
        }
        self.validate(args)?;
        *slot = Some(args.clone());
        Ok(format!("{tool_name} recorded"))
    }

    /// Fallback for backends without MCP: the last fenced block of the final message.
    pub fn submit_fenced(&self, text: &str) -> Result<(), String> {
        let payload = match self.tool {
            DesignTool::Review => {
                let review = parse_fenced_review(text)?;
                self.check_call_id(&review)?;
                serde_json::to_value(review)
            }
            DesignTool::Edit => serde_json::to_value(parse_fenced_edit(text)?),
        }
        .map_err(|e| e.to_string())?;
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert(payload);
        Ok(())
    }
}

pub fn review_schema() -> Value {
    json!({
        "name": DESIGN_REVIEW_TOOL,
        "description": "Submit your review of the current design draft. Call exactly once, echoing call_id and draft_sha from the prompt.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "call_id": { "type": "string" },
                "draft_sha": { "type": "string" },
                "verdict": { "type": "string", "enum": ["approve", "request_changes", "comment", "abstain", "escalate"] },
                "checked": { "type": "array", "items": { "type": "object", "properties": {
                    "section": { "type": "string" },
                    "evidence": { "type": "array", "items": { "type": "string" } }
                }, "required": ["section"], "additionalProperties": false } },
                "issues": { "type": "array", "items": { "type": "object", "properties": {
                    "severity": { "type": "string", "enum": ["blocking", "non_blocking"] },
                    "section": { "type": "string" },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "evidence": { "type": "array", "items": { "type": "string" } },
                    "proposed_text": { "type": "string" },
                    "alternatives": { "type": "array", "items": { "type": "object", "properties": {
                        "label": { "type": "string" },
                        "tradeoff": { "type": "string" }
                    }, "required": ["label"], "additionalProperties": false } }
                }, "required": ["severity", "title"], "additionalProperties": false } },
                "issue_updates": { "type": "array", "items": { "type": "object", "properties": {
                    "id": { "type": "string" },
                    "action": { "type": "string", "enum": ["verify", "reopen", "withdraw", "insist"] },
                    "note": { "type": "string" }
                }, "required": ["id", "action"], "additionalProperties": false } },
                "escalation": { "type": "object", "properties": {
                    "question": { "type": "string" },
                    "options": { "type": "array", "items": { "type": "string" } }
                }, "required": ["question", "options"], "additionalProperties": false },
                "notes_to_self": { "type": "string" }
            },
            "required": ["call_id", "draft_sha", "verdict"],
            "additionalProperties": false
        }
    })
}

pub fn edit_schema() -> Value {
    json!({
        "name": DESIGN_EDIT_TOOL,
        "description": "Submit the next design draft with a disposition for every open issue. Call exactly once, with base_sha from the prompt.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "base_sha": { "type": "string" },
                "draft_markdown": { "type": "string" },
                "dispositions": { "type": "array", "items": { "type": "object", "properties": {
                    "id": { "type": "string" },
                    "action": { "type": "string", "enum": ["accepted", "rejected", "needs_human"] },
                    "rationale": { "type": "string" }
                }, "required": ["id", "action"], "additionalProperties": false } },
                "changelog": { "type": "string" }
            },
            "required": ["base_sha", "draft_markdown"],
            "additionalProperties": false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_accepts_one_valid_call_bound_to_call_id() {
        let cap = DesignCapture::new(DesignTool::Review, "dl:r1:a");
        let review = |id: &str| json!({ "call_id": id, "draft_sha": "ab", "verdict": "abstain" });
        assert!(cap.submit(DESIGN_EDIT_TOOL, &review("dl:r1:a")).is_err());
        assert!(cap.submit(DESIGN_REVIEW_TOOL, &review("other")).is_err());
        let mut extra = review("dl:r1:a");
        extra["surprise"] = json!(1);
        assert!(cap.submit(DESIGN_REVIEW_TOOL, &extra).is_err());
        assert!(cap.payload().is_none());
        cap.submit(DESIGN_REVIEW_TOOL, &review("dl:r1:a")).unwrap();
        let err = cap
            .submit(DESIGN_REVIEW_TOOL, &review("dl:r1:a"))
            .unwrap_err();
        assert!(err.contains("already accepted"), "{err}");
    }

    #[test]
    fn fenced_fallback_reads_only_the_last_block() {
        let cap = DesignCapture::new(DesignTool::Review, "c1");
        let good = "```design_review\n{\"call_id\":\"c1\",\"draft_sha\":\"s\",\"verdict\":\"comment\"}\n```";
        assert!(
            cap.submit_fenced(&format!("{good}\n```sh\nls\n```"))
                .is_err()
        );
        cap.submit_fenced(good).unwrap();
        assert_eq!(cap.payload().unwrap()["verdict"], "comment");
    }
}
