//! C16: what a `connect` client keeps while it holds no ACP slot.
//!
//! The state lives as long as the client connection. Client-visible session ids stay stable;
//! the ids of whatever agent process currently serves them are mapped in both directions.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Value, json};

/// Char budget of the conversation replayed into a fresh session when `session/load` fails.
const REPLAY_CHARS: usize = 20_000;

#[derive(Debug, Clone, Default)]
pub(crate) struct SessionState {
    pub backend_sid: String,
    /// `session/new` params as forwarded (already sanitized), without a session id.
    pub open_params: Value,
    /// Latest `session/set_*` requests, so a restored session keeps model and mode.
    pub settings: BTreeMap<String, (String, Value)>,
    transcript: Vec<(&'static str, String)>,
    /// Put in front of the next prompt after a restore without native load.
    pub pending_replay: Option<String>,
    /// Assistant text accumulated during the active `session/prompt` turn.
    pub current_turn_text: String,
    latest_cost_usd: Option<f64>,
    billed_cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InboundTurnEvent {
    pub method: String,
    pub error_text: Option<String>,
    pub assistant_text: String,
    pub turn_usage: Option<crate::acp::types::TokenUsage>,
    pub cost_delta_usd: Option<f64>,
}

impl SessionState {
    fn push(&mut self, role: &'static str, text: &str) {
        match self.transcript.last_mut() {
            Some((last, buf)) if *last == role && role == "Assistant" => buf.push_str(text),
            _ => self.transcript.push((role, text.to_string())),
        }
        let mut total: usize = self.transcript.iter().map(|(_, t)| t.len()).sum();
        while total > REPLAY_CHARS && self.transcript.len() > 1 {
            total -= self.transcript.remove(0).1.len();
        }
        if total > REPLAY_CHARS
            && let Some((_, t)) = self.transcript.first_mut()
        {
            let mut cut = t.len() - REPLAY_CHARS;
            while !t.is_char_boundary(cut) {
                cut += 1;
            }
            t.drain(..cut);
        }
    }

    pub fn replay_text(&self) -> Option<String> {
        if self.transcript.is_empty() {
            return None;
        }
        let mut out = String::from("[Previous Conversation History]\n");
        for (role, text) in &self.transcript {
            out.push_str(&format!("{role}: {}\n", text.trim()));
        }
        out.push_str("[End of Previous Conversation History]\n\n");
        Some(out)
    }
}

#[derive(Debug)]
struct Pending {
    method: String,
    sid: Option<String>,
    params: Value,
}

#[derive(Debug, Default)]
pub(crate) struct ConnState {
    pub init_params: Option<Value>,
    pub supports_load: bool,
    /// Keyed by the client-visible session id.
    pub sessions: BTreeMap<String, SessionState>,
    /// Client requests the agent has not answered.
    inflight: HashMap<String, Pending>,
    /// Agent requests (permission, fs, ...) the client has not answered.
    agent_requests: HashSet<String>,
    /// Bumped on every activity; an idle timer only counts for the value it captured.
    generation: u64,
}

fn id_key(msg: &Value) -> Option<String> {
    msg.get("id").filter(|v| !v.is_null()).map(Value::to_string)
}

fn session_id_of(v: &Value) -> Option<String> {
    v.get("sessionId")
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

pub(crate) fn is_heartbeat(msg: &Value) -> bool {
    matches!(
        msg.get("method").and_then(Value::as_str),
        Some("ping" | "$/ping" | "heartbeat")
    )
}

fn is_jsonrpc_protocol_error(err: &Value) -> bool {
    matches!(
        err.get("code").and_then(Value::as_i64),
        Some(-32700 | -32600 | -32601 | -32602)
    )
}

impl ConnState {
    pub fn touch(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    pub fn is_quiescent(&self) -> bool {
        self.inflight.is_empty() && self.agent_requests.is_empty()
    }

    /// Whether the idle timer armed at `generation` may still release the slot.
    pub fn may_release(&self, generation: u64) -> bool {
        generation == self.generation && self.is_quiescent()
    }

    /// Forgets outstanding requests of an agent process that is gone.
    pub fn agent_gone(&mut self) {
        self.inflight.clear();
        self.agent_requests.clear();
        for s in self.sessions.values_mut() {
            s.current_turn_text.clear();
            s.latest_cost_usd = None;
            s.billed_cost_usd = 0.0;
        }
    }

    /// Records a client message and rewrites it for the current agent process.
    pub fn map_outbound(&mut self, msg: &mut Value) {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let Some(method) = method else {
            if let Some(key) = id_key(msg) {
                self.agent_requests.remove(&key);
            }
            return;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let sid = session_id_of(&params);
        if method == "initialize" {
            self.init_params = Some(params.clone());
        }
        if let Some(key) = id_key(msg) {
            self.inflight.insert(
                key,
                Pending {
                    method: method.clone(),
                    sid: sid.clone(),
                    params: params.clone(),
                },
            );
        }
        let Some(state) = sid.and_then(|s| self.sessions.get_mut(&s)) else {
            return;
        };
        if let Some(obj) = msg.get_mut("params").and_then(Value::as_object_mut) {
            obj.insert("sessionId".to_string(), json!(state.backend_sid));
            if method == "session/prompt" {
                state.current_turn_text.clear();
                if let Some(blocks) = obj.get_mut("prompt").and_then(Value::as_array_mut) {
                    let text: String = blocks
                        .iter()
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect();
                    if let Some(replay) = state.pending_replay.take() {
                        blocks.insert(0, json!({ "type": "text", "text": replay }));
                    }
                    state.push("User", &text);
                }
            }
        }
    }

    fn client_sid(&self, backend_sid: &str) -> Option<&str> {
        self.sessions
            .iter()
            .find(|(_, s)| s.backend_sid == backend_sid)
            .map(|(id, _)| id.as_str())
    }

    /// Records an agent message and rewrites it for the client. Returns `(modified, event)`.
    pub fn map_inbound(&mut self, msg: &mut Value) -> (bool, Option<InboundTurnEvent>) {
        if msg.get("method").is_some() {
            if let Some(key) = id_key(msg) {
                self.agent_requests.insert(key);
            }
            let Some(backend_sid) = msg.get("params").and_then(session_id_of) else {
                return (false, None);
            };
            let Some(client_sid) = self.client_sid(&backend_sid).map(ToString::to_string) else {
                return (false, None);
            };
            let update = &msg["params"]["update"];
            if update["sessionUpdate"] == "agent_message_chunk"
                && let Some(text) = update["content"]["text"].as_str().map(ToString::to_string)
                && let Some(state) = self.sessions.get_mut(&client_sid)
            {
                state.push("Assistant", &text);
                state.current_turn_text.push_str(&text);
            } else if let Some(upd) = crate::acp::types::parse_usage_update(&msg["params"])
                && let Some(cost) = upd.cost_usd
                && let Some(state) = self.sessions.get_mut(&client_sid)
            {
                state.latest_cost_usd = Some(cost);
            }
            if client_sid == backend_sid {
                return (false, None);
            }
            msg["params"]["sessionId"] = json!(client_sid);
            return (true, None);
        }
        let Some(pending) = id_key(msg).and_then(|k| self.inflight.remove(&k)) else {
            return (false, None);
        };
        if let Some(err) = msg.get("error") {
            if let Some(state) = pending
                .sid
                .as_deref()
                .and_then(|s| self.sessions.get_mut(s))
            {
                state.current_turn_text.clear();
            }
            let event = (pending.method == "session/prompt" && !is_jsonrpc_protocol_error(err))
                .then(|| InboundTurnEvent {
                    method: pending.method,
                    error_text: Some(err.to_string()),
                    assistant_text: String::new(),
                    turn_usage: None,
                    cost_delta_usd: None,
                });
            return (false, event);
        }
        let Some(result) = msg.get("result") else {
            return (false, None);
        };
        match pending.method.as_str() {
            "initialize" => {
                self.supports_load = crate::acp::types::agent_supports_load_session(result);
            }
            "session/new" | "session/load" | "session/fork" => {
                let returned = session_id_of(result);
                // A load keeps the id the client asked for.
                let client_sid = match pending.method.as_str() {
                    "session/load" => pending.sid.clone(),
                    _ => returned.clone(),
                };
                let Some(client_sid) = client_sid else {
                    return (false, None);
                };
                let mut open_params = pending.params;
                if let Some(obj) = open_params.as_object_mut() {
                    obj.remove("sessionId");
                }
                let state = self.sessions.entry(client_sid.clone()).or_default();
                state.backend_sid = returned.unwrap_or_else(|| client_sid.clone());
                state.open_params = open_params;
                if msg["result"].get("sessionId").is_some()
                    && msg["result"]["sessionId"] != client_sid
                {
                    msg["result"]["sessionId"] = json!(client_sid);
                    return (true, None);
                }
            }
            "session/prompt" => {
                let (assistant_text, cost_delta_usd) = pending
                    .sid
                    .as_deref()
                    .and_then(|s| self.sessions.get_mut(s))
                    .map(|state| {
                        let text = std::mem::take(&mut state.current_turn_text);
                        let delta = state.latest_cost_usd.and_then(|total| {
                            let delta = total - state.billed_cost_usd;
                            state.billed_cost_usd = state.billed_cost_usd.max(total);
                            (delta > 0.0).then_some(delta)
                        });
                        (text, delta)
                    })
                    .unwrap_or_default();
                let turn_usage = crate::acp::types::parse_prompt_usage(result);
                return (
                    false,
                    Some(InboundTurnEvent {
                        method: pending.method,
                        error_text: None,
                        assistant_text,
                        turn_usage,
                        cost_delta_usd,
                    }),
                );
            }
            m if m.starts_with("session/set_") => {
                if let Some(state) = pending.sid.and_then(|s| self.sessions.get_mut(&s)) {
                    let option = pending.params["configId"].as_str().unwrap_or("");
                    state.settings.insert(
                        format!("{m}:{option}"),
                        (m.to_string(), pending.params.clone()),
                    );
                }
            }
            _ => {}
        }
        (false, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(state: &mut ConnState, id: u64, sid: &str) {
        let mut req = json!({"id": id, "method": "session/new", "params": {"cwd": "/x"}});
        state.map_outbound(&mut req);
        state.map_inbound(&mut json!({"id": id, "result": {"sessionId": sid}}));
    }

    #[test]
    fn generation_guard_ignores_stale_idle_timers() {
        let mut state = ConnState::default();
        let armed = state.touch();
        assert!(state.may_release(armed));
        // A request arriving after the timer was armed invalidates it.
        let newer = state.touch();
        assert!(!state.may_release(armed));
        assert!(state.may_release(newer));
    }

    #[test]
    fn inflight_requests_and_pending_permissions_block_release() {
        let mut state = ConnState::default();
        state.map_outbound(&mut json!({"id": 1, "method": "session/prompt", "params": {}}));
        let generation = state.touch();
        assert!(!state.may_release(generation));
        state.map_inbound(
            &mut json!({"id": 9, "method": "session/request_permission", "params": {}}),
        );
        state.map_inbound(&mut json!({"id": 1, "result": {}}));
        assert!(!state.may_release(generation), "permission still pending");
        state.map_outbound(&mut json!({"id": 9, "result": {}}));
        assert!(state.may_release(generation));
    }

    #[test]
    fn session_ids_are_mapped_both_ways_and_replay_is_injected_once() {
        let mut state = ConnState::default();
        open(&mut state, 1, "client-sid");
        let session = state.sessions.get_mut("client-sid").unwrap();
        session.backend_sid = "backend-2".to_string();
        session.pending_replay = Some("history".to_string());

        let mut prompt = json!({"id": 2, "method": "session/prompt",
            "params": {"sessionId": "client-sid", "prompt": [{"type": "text", "text": "go"}]}});
        state.map_outbound(&mut prompt);
        assert_eq!(prompt["params"]["sessionId"], "backend-2");
        assert_eq!(prompt["params"]["prompt"][0]["text"], "history");

        let mut update = json!({"method": "session/update", "params": {"sessionId": "backend-2",
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"text": "done"}}}});
        assert!(state.map_inbound(&mut update).0);
        assert_eq!(update["params"]["sessionId"], "client-sid");
        let replay = state.sessions["client-sid"].replay_text().unwrap();
        assert!(replay.contains("User: go\nAssistant: done"), "{replay}");
        assert!(state.sessions["client-sid"].pending_replay.is_none());
    }

    #[test]
    fn prompt_turn_event_captures_text_usage_cost_and_errors() {
        let mut state = ConnState::default();
        open(&mut state, 1, "s1");

        state.map_outbound(&mut json!({
            "id": 2,
            "method": "session/prompt",
            "params": {"sessionId": "s1", "prompt": [{"type": "text", "text": "hi"}]}
        }));
        assert_eq!(
            state.map_inbound(&mut json!({
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {"sessionUpdate": "agent_message_chunk", "content": {"text": "hel"}}
                }
            })),
            (false, None)
        );
        assert_eq!(
            state.map_inbound(&mut json!({
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {"sessionUpdate": "agent_message_chunk", "content": {"text": "lo"}}
                }
            })),
            (false, None)
        );
        assert_eq!(state.map_inbound(&mut json!({
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "usage_update", "cost": {"currency": "USD", "amount": 0.25}}
            }
        })), (false, None));

        let (modified, ev) = state.map_inbound(&mut json!({
            "id": 2,
            "result": {"stopReason": "end_turn", "usage": {"inputTokens": 12, "outputTokens": 5}}
        }));
        assert!(!modified);
        let ev = ev.expect("prompt event");
        assert_eq!(ev.method, "session/prompt");
        assert_eq!(ev.error_text, None);
        assert_eq!(ev.assistant_text, "hello");
        assert_eq!(ev.cost_delta_usd, Some(0.25));
        let usage = ev.turn_usage.expect("token usage");
        assert_eq!(usage.input, 12);
        assert_eq!(usage.output, 5);
        assert!(state.sessions["s1"].current_turn_text.is_empty());

        // Second turn error emits error_text and clears partial text.
        state.map_outbound(&mut json!({
            "id": 3,
            "method": "session/prompt",
            "params": {"sessionId": "s1", "prompt": [{"type": "text", "text": "next"}]}
        }));
        state.map_inbound(&mut json!({
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"text": "partial"}}
            }
        }));
        let (modified, ev) = state.map_inbound(&mut json!({
            "id": 3,
            "error": {"code": -32000, "message": "HTTP 429 rate limit exceeded"}
        }));
        assert!(!modified);
        let ev = ev.expect("error event");
        assert_eq!(ev.method, "session/prompt");
        assert!(ev.error_text.as_deref().unwrap().contains("429"));
        assert!(state.sessions["s1"].current_turn_text.is_empty());
    }

    #[test]
    fn protocol_and_non_prompt_errors_do_not_emit_turn_events() {
        let mut state = ConnState::default();
        open(&mut state, 1, "s1");

        let mut next_id = 10_u64;
        for code in [-32700_i64, -32600, -32601, -32602] {
            next_id += 1;
            state.map_outbound(&mut json!({
                "id": next_id,
                "method": "session/prompt",
                "params": {"sessionId": "s1", "prompt": [{"type": "text", "text": "hi"}]}
            }));
            let res = state.map_inbound(&mut json!({
                "id": next_id,
                "error": {
                    "code": code,
                    "message": "HTTP 429 rate limit exceeded. Retry-After: 604800"
                }
            }));
            assert_eq!(res, (false, None), "protocol code {code} must be ignored");
        }

        for method in ["session/set_model", "session/load", "unknown/method"] {
            next_id += 1;
            state.map_outbound(&mut json!({
                "id": next_id,
                "method": method,
                "params": {"sessionId": "s1"}
            }));
            let res = state.map_inbound(&mut json!({
                "id": next_id,
                "error": {
                    "code": -32000,
                    "message": "HTTP 429 rate limit exceeded. Retry-After: 604800"
                }
            }));
            assert_eq!(res, (false, None), "non-prompt {method} must be ignored");
        }
    }
}
