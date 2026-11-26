use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionModels {
    pub has_config_options: bool,
    pub config_id: Option<String>,
    pub current_model: Option<String>,
    pub available: Vec<ModelInfo>,
    pub reasoning_config_id: Option<String>,
    pub current_reasoning: Option<String>,
    pub available_reasoning: Vec<ModelInfo>,
}

impl SessionModels {
    /// Applies a parsed `SessionModels` snapshot from an ACP response or `config_option_update`.
    ///
    /// When `updated.has_config_options` is `true`, the server sent a full `configOptions` snapshot
    /// for the active model, so reasoning fields are replaced outright (clearing stale values when
    /// switching to a model without reasoning support). Legacy responses preserve prior values
    /// unless explicitly provided.
    pub fn apply_update(
        &mut self,
        updated: SessionModels,
        merged_available: Option<Vec<ModelInfo>>,
    ) {
        if let Some(cid) = updated.config_id {
            self.config_id = Some(cid);
        }
        if let Some(cm) = updated.current_model {
            self.current_model = Some(cm);
        }
        if let Some(avail) = merged_available {
            if !avail.is_empty() {
                self.available = avail;
            }
        } else if !updated.available.is_empty() {
            self.available = updated.available;
        }

        if updated.has_config_options {
            self.has_config_options = true;
            self.reasoning_config_id = updated.reasoning_config_id;
            self.current_reasoning = updated.current_reasoning;
            self.available_reasoning = updated.available_reasoning;
        } else {
            if let Some(rcid) = updated.reasoning_config_id {
                self.reasoning_config_id = Some(rcid);
            }
            if let Some(cr) = updated.current_reasoning {
                self.current_reasoning = Some(cr);
            }
            if !updated.available_reasoning.is_empty() {
                self.available_reasoning = updated.available_reasoning;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionUpdateEvent {
    AgentMessageChunk(String),
    AgentThoughtChunk(String),
    ToolCall {
        id: String,
        title: String,
        kind: Option<String>,
        status: String,
    },
    ToolCallUpdate {
        id: String,
        title: Option<String>,
        status: Option<String>,
        output: Option<String>,
    },
    Plan(String),
    ConfigOptionsUpdated(SessionModels),
    Unknown(String),
}

/// Parses an ACP v1 `session/update` notification `params` object.
///
/// Accepts both `{ "sessionId": "...", "update": { "sessionUpdate": "...", ... } }`
/// and flat `{ "sessionUpdate": "...", ... }` payloads.
pub fn parse_session_update(params: &Value) -> SessionUpdateEvent {
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    match kind {
        "agent_message_chunk" => {
            SessionUpdateEvent::AgentMessageChunk(extract_text(update.get("content")))
        }
        "agent_thought_chunk" => {
            SessionUpdateEvent::AgentThoughtChunk(extract_text(update.get("content")))
        }
        "tool_call" => {
            let id = update
                .get("toolCallId")
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let title = update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let tool_kind = update
                .get("kind")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_string();
            SessionUpdateEvent::ToolCall {
                id,
                title,
                kind: tool_kind,
                status,
            }
        }
        "tool_call_update" => {
            let id = update
                .get("toolCallId")
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let output = extract_tool_output(update);
            SessionUpdateEvent::ToolCallUpdate {
                id,
                title,
                status,
                output,
            }
        }
        "plan" => SessionUpdateEvent::Plan(extract_plan_text(update)),
        "config_option_update" => {
            SessionUpdateEvent::ConfigOptionsUpdated(parse_session_models(params))
        }
        other => SessionUpdateEvent::Unknown(other.to_string()),
    }
}

pub fn parse_session_models(val: &Value) -> SessionModels {
    let config_options = val
        .get("configOptions")
        .or_else(|| val.get("update").and_then(|u| u.get("configOptions")))
        .and_then(Value::as_array);

    let mut parsed = SessionModels {
        has_config_options: config_options.is_some(),
        ..Default::default()
    };

    if let Some(items) = config_options {
        if let Some(model_opt) = items.iter().find(|item| {
            item.get("category").and_then(Value::as_str) == Some("model")
                || item.get("id").and_then(Value::as_str) == Some("model")
        }) {
            parsed.config_id = model_opt
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            parsed.current_model = model_opt
                .get("currentValue")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if let Some(opts) = model_opt.get("options").and_then(Value::as_array) {
                parse_config_option_entries(opts, &mut parsed.available);
            }
        }

        if let Some(reasoning_opt) = items.iter().find(|item| {
            item.get("category").and_then(Value::as_str) == Some("thought_level")
                || matches!(
                    item.get("id").and_then(Value::as_str),
                    Some("thought_level" | "effort" | "reasoning")
                )
        }) {
            parsed.reasoning_config_id = reasoning_opt
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            parsed.current_reasoning = reasoning_opt
                .get("currentValue")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if let Some(opts) = reasoning_opt.get("options").and_then(Value::as_array) {
                parse_config_option_entries(opts, &mut parsed.available_reasoning);
            }
        }
    }

    if parsed.current_model.is_none() && parsed.available.is_empty() {
        let legacy_models = val
            .get("models")
            .or_else(|| val.get("update").and_then(|u| u.get("models")));

        if let Some(models) = legacy_models {
            parsed.current_model = models
                .get("currentModelId")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if let Some(items) = models.get("availableModels").and_then(Value::as_array) {
                for item in items {
                    if let Some(id) = item.get("modelId").and_then(Value::as_str) {
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(id)
                            .to_string();
                        let description = item
                            .get("description")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        parsed.available.push(ModelInfo {
                            id: id.to_string(),
                            name,
                            description,
                        });
                    }
                }
            }
        }
    }

    parsed
}

fn parse_config_option_entries(options: &[Value], out: &mut Vec<ModelInfo>) {
    for opt in options {
        if let Some(nested) = opt.get("options").and_then(Value::as_array) {
            parse_config_option_entries(nested, out);
        } else if let Some(value_id) = opt.get("value").and_then(Value::as_str) {
            let name = opt
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(value_id)
                .to_string();
            let description = opt
                .get("description")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            out.push(ModelInfo {
                id: value_id.to_string(),
                name,
                description,
            });
        }
    }
}

fn extract_text(content: Option<&Value>) -> String {
    let Some(value) = content else {
        return String::new();
    };
    match value {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                return text.to_string();
            }
            if let Some(inner) = map.get("content") {
                return extract_text(Some(inner));
            }
            String::new()
        }
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                let piece = extract_text(Some(item));
                if !piece.is_empty() {
                    out.push_str(&piece);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn extract_tool_output(update: &Value) -> Option<String> {
    if let Some(output) = update.get("output") {
        let text = extract_text(Some(output));
        if !text.is_empty() {
            return Some(text);
        }
        if !output.is_null() {
            return Some(output.to_string());
        }
    }
    if let Some(content) = update.get("content") {
        let text = extract_text(Some(content));
        if !text.is_empty() {
            return Some(text);
        }
    }
    if let Some(raw_output) = update.get("rawOutput") {
        if let Some(s) = raw_output.as_str() {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        } else if !raw_output.is_null() {
            return Some(raw_output.to_string());
        }
    }
    None
}

fn extract_plan_text(update: &Value) -> String {
    if let Some(entries) = update.get("entries").and_then(Value::as_array) {
        let lines: Vec<String> = entries
            .iter()
            .filter_map(|entry| {
                let content = entry.get("content").and_then(Value::as_str)?;
                let status = entry
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("pending");
                Some(format!("[{status}] {content}"))
            })
            .collect();
        if !lines.is_empty() {
            return lines.join("\n");
        }
    }
    let text = extract_text(update.get("content"));
    if !text.is_empty() {
        return text;
    }
    update
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn canonical_harness_tool(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ls" => Some("ls"),
        "read" => Some("read"),
        "edit" => Some("edit"),
        "search" => Some("search"),
        "shell" => Some("shell"),
        "subagent" => Some("subagent"),
        _ => None,
    }
}

fn is_harness_server_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "mini-harness" || lower == "mini_harness"
}

fn extract_prefixed_harness_tool(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    for needle in ["mini-harness", "mini_harness"] {
        if let Some(idx) = lower.find(needle) {
            let after = &lower[idx + needle.len()..];
            let trimmed = after.trim_start_matches(['_', '/', ':', '-', '.', ' ']);
            let token: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if let Some(tool) = canonical_harness_tool(&token) {
                return Some(tool);
            }
        }
    }
    None
}

/// Strictly determines whether an ACP tool call belongs to our `mini-harness`
/// MCP server (`ls`, `read`, `edit`, `search`, `shell`, `subagent`), returning `None` for agent built-ins.
pub fn is_harness_mcp_tool(title: &str, raw_input: &Value, meta: &Value) -> Option<&'static str> {
    if let Some(found) = extract_prefixed_harness_tool(title) {
        return Some(found);
    }

    if let Some(meta_obj) = meta.as_object() {
        for key in ["toolName", "name"] {
            if let Some(val) = meta_obj.get(key).and_then(Value::as_str)
                && let Some(found) = extract_prefixed_harness_tool(val)
            {
                return Some(found);
            }
        }

        let server_matches = ["serverName", "mcpServer"]
            .iter()
            .filter_map(|k| meta_obj.get(*k).and_then(Value::as_str))
            .any(is_harness_server_name);

        if server_matches {
            for key in ["toolName", "name"] {
                if let Some(val) = meta_obj.get(key).and_then(Value::as_str)
                    && let Some(found) = canonical_harness_tool(val)
                {
                    return Some(found);
                }
            }

            if let Some(found) = canonical_harness_tool(title) {
                return Some(found);
            }

            if let Some(raw_obj) = raw_input.as_object() {
                for key in ["toolName", "tool", "name"] {
                    if let Some(val) = raw_obj.get(key).and_then(Value::as_str)
                        && let Some(found) = extract_prefixed_harness_tool(val)
                            .or_else(|| canonical_harness_tool(val))
                    {
                        return Some(found);
                    }
                }
            }
        }
    }

    None
}

pub fn initialize_params_for(allow_agent_tools: bool) -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": {
                "readTextFile": allow_agent_tools,
                "writeTextFile": allow_agent_tools
            },
            "terminal": allow_agent_tools
        },
        "clientInfo": {
            "name": "mini_harness",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

pub fn initialize_params() -> Value {
    initialize_params_for(true)
}

pub fn new_session_params(cwd: &str, mcp_servers: Vec<Value>) -> Value {
    json!({
        "cwd": cwd,
        "mcpServers": mcp_servers
    })
}

pub fn load_session_params(session_id: &str, cwd: &str, mcp_servers: Vec<Value>) -> Value {
    json!({
        "sessionId": session_id,
        "cwd": cwd,
        "mcpServers": mcp_servers
    })
}

pub fn agent_supports_load_session(init_result: &Value) -> bool {
    let Some(caps) = init_result.get("agentCapabilities") else {
        return false;
    };
    if caps.get("loadSession").and_then(Value::as_bool) == Some(true)
        || caps.get("load_session").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    caps.get("sessionCapabilities")
        .and_then(|s| s.get("load"))
        .is_some_and(Value::is_object)
        || caps
            .get("session_capabilities")
            .and_then(|s| s.get("load"))
            .is_some_and(Value::is_object)
}

pub fn mcp_server_stdio(name: &str, command: &str, args: Vec<String>) -> Value {
    json!({
        "name": name,
        "command": command,
        "args": args,
        "env": []
    })
}

pub fn prompt_params(session_id: &str, text: &str) -> Value {
    json!({
        "sessionId": session_id,
        "prompt": [{
            "type": "text",
            "text": text
        }]
    })
}

pub fn set_config_option_params(session_id: &str, config_id: &str, value: &str) -> Value {
    json!({
        "sessionId": session_id,
        "configId": config_id,
        "value": value
    })
}

/// Native ACP session modes (`modes: { currentModeId, availableModes: [{ id, name }] }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionModes {
    pub current: Option<String>,
    pub available: Vec<ModelInfo>,
}

impl SessionModes {
    pub fn has(&self, id: &str) -> bool {
        self.available.iter().any(|m| m.id == id)
    }
}

/// Parses `modes` from a `session/new` / `session/load` response (or a wrapped update).
pub fn parse_session_modes(val: &Value) -> SessionModes {
    let mut parsed = SessionModes::default();
    let Some(modes) = val
        .get("modes")
        .or_else(|| val.get("update").and_then(|u| u.get("modes")))
    else {
        return parsed;
    };
    parsed.current = modes
        .get("currentModeId")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if let Some(items) = modes.get("availableModes").and_then(Value::as_array) {
        for item in items {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                parsed.available.push(ModelInfo {
                    id: id.to_string(),
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(id)
                        .to_string(),
                    description: item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                });
            }
        }
    }
    parsed
}

pub fn set_mode_params(session_id: &str, mode_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "modeId": mode_id
    })
}

pub fn set_model_params(session_id: &str, model_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "modelId": model_id
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_modes() {
        let res = json!({
            "sessionId": "s1",
            "modes": {
                "currentModeId": "default",
                "availableModes": [
                    { "id": "default", "name": "Default", "description": "Ask" },
                    { "id": "plan", "name": "Plan" }
                ]
            }
        });
        let m = parse_session_modes(&res);
        assert_eq!(m.current.as_deref(), Some("default"));
        assert_eq!(m.available.len(), 2);
        assert!(m.has("plan"));
        assert!(!m.has("bypass"));
        assert_eq!(m.available[0].description.as_deref(), Some("Ask"));
        assert_eq!(m.available[1].name, "Plan");
        assert_eq!(
            parse_session_modes(&json!({ "sessionId": "s" })),
            SessionModes::default()
        );
        assert_eq!(
            set_mode_params("s1", "plan"),
            json!({ "sessionId": "s1", "modeId": "plan" })
        );
    }

    #[test]
    fn approves_mini_harness_mcp_tools() {
        let null = Value::Null;
        assert_eq!(
            is_harness_mcp_tool("mcp__mini-harness__ls", &null, &null),
            Some("ls")
        );
        assert_eq!(
            is_harness_mcp_tool("mini-harness/read", &null, &null),
            Some("read")
        );
        assert_eq!(
            is_harness_mcp_tool("mini-harness:edit", &null, &null),
            Some("edit")
        );
        assert_eq!(
            is_harness_mcp_tool("mcp_mini-harness_shell", &null, &null),
            Some("shell")
        );
        assert_eq!(
            is_harness_mcp_tool("MCP__MINI_HARNESS__READ", &null, &null),
            Some("read")
        );
        assert_eq!(
            is_harness_mcp_tool("mcp__mini-harness__subagent", &null, &null),
            Some("subagent")
        );
        assert_eq!(
            is_harness_mcp_tool("mcp__mini-harness__search", &null, &null),
            Some("search")
        );
        assert_eq!(
            is_harness_mcp_tool("mini-harness/search", &null, &null),
            Some("search")
        );
        assert_eq!(
            is_harness_mcp_tool("MCP__MINI_HARNESS__SEARCH", &null, &null),
            Some("search")
        );

        let meta = json!({ "serverName": "mini-harness", "toolName": "edit" });
        assert_eq!(is_harness_mcp_tool("Edit file", &null, &meta), Some("edit"));

        let search_meta = json!({ "serverName": "mini-harness", "toolName": "search" });
        assert_eq!(
            is_harness_mcp_tool("Search workspace", &null, &search_meta),
            Some("search")
        );

        let subagent_meta = json!({ "serverName": "mini-harness", "toolName": "subagent" });
        assert_eq!(
            is_harness_mcp_tool("Delegate task", &null, &subagent_meta),
            Some("subagent")
        );

        let meta_only_server = json!({ "mcpServer": "mini-harness" });
        let raw_input = json!({ "tool": "shell", "command": "ls" });
        assert_eq!(
            is_harness_mcp_tool("Run tool", &raw_input, &meta_only_server),
            Some("shell")
        );
    }

    #[test]
    fn rejects_agent_builtin_tools() {
        let null = Value::Null;
        for builtin in [
            "Read",
            "Edit",
            "Bash",
            "Agent",
            "Task",
            "invoke_subagent",
            "subagent",
            "read_file",
            "run_command",
            "edit_file",
            "write_file",
            "Grep",
            "Glob",
            "search",
            "mcp__other-server__read",
            "mcp__other-server__search",
            "mcp__other-server__subagent",
            "mini-harness/read_file",
            "mini-harness/invoke_subagent",
        ] {
            assert_eq!(
                is_harness_mcp_tool(builtin, &null, &null),
                None,
                "expected builtin `{builtin}` to be rejected"
            );
        }

        let other_meta = json!({ "serverName": "filesystem", "toolName": "read" });
        assert_eq!(is_harness_mcp_tool("read", &null, &other_meta), None);
    }

    #[test]
    fn parses_session_models_modern_and_legacy() {
        let flat = json!({
            "sessionId": "s1",
            "configOptions": [
                {
                    "id": "mode",
                    "category": "mode",
                    "currentValue": "code",
                    "options": [{ "value": "code", "name": "Code" }]
                },
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "gemini-2.5-pro",
                    "options": [
                        { "value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro", "description": "Reasoning" },
                        { "value": "gemini-2.5-flash", "name": "Gemini 2.5 Flash" }
                    ]
                }
            ]
        });
        let parsed_flat = parse_session_models(&flat);
        assert_eq!(parsed_flat.config_id.as_deref(), Some("model"));
        assert_eq!(parsed_flat.current_model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(
            parsed_flat.available,
            vec![
                ModelInfo {
                    id: "gemini-2.5-pro".to_string(),
                    name: "Gemini 2.5 Pro".to_string(),
                    description: Some("Reasoning".to_string()),
                },
                ModelInfo {
                    id: "gemini-2.5-flash".to_string(),
                    name: "Gemini 2.5 Flash".to_string(),
                    description: None,
                },
            ]
        );

        let grouped = json!({
            "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    {
                        "id": "session_model",
                        "category": "model",
                        "currentValue": "claude-sonnet-4",
                        "options": [
                            {
                                "group": "Anthropic",
                                "options": [
                                    { "value": "claude-sonnet-4", "name": "Claude Sonnet 4" },
                                    { "value": "claude-opus-4", "name": "Claude Opus 4", "description": "Flagship" }
                                ]
                            }
                        ]
                    }
                ]
            }
        });
        let parsed_grouped = parse_session_models(&grouped);
        assert_eq!(parsed_grouped.config_id.as_deref(), Some("session_model"));
        assert_eq!(
            parsed_grouped.current_model.as_deref(),
            Some("claude-sonnet-4")
        );
        assert_eq!(parsed_grouped.available.len(), 2);
        assert_eq!(parsed_grouped.available[1].id, "claude-opus-4");
        assert_eq!(
            parsed_grouped.available[1].description.as_deref(),
            Some("Flagship")
        );

        assert_eq!(
            parse_session_update(&grouped),
            SessionUpdateEvent::ConfigOptionsUpdated(parsed_grouped)
        );

        let legacy = json!({
            "sessionId": "s2",
            "models": {
                "currentModelId": "sonnet",
                "availableModels": [
                    { "modelId": "sonnet", "name": "Sonnet", "description": "Fast" },
                    { "modelId": "opus", "name": "Opus" }
                ]
            }
        });
        let parsed_legacy = parse_session_models(&legacy);
        assert_eq!(parsed_legacy.config_id, None);
        assert_eq!(parsed_legacy.current_model.as_deref(), Some("sonnet"));
        assert_eq!(
            parsed_legacy.available,
            vec![
                ModelInfo {
                    id: "sonnet".to_string(),
                    name: "Sonnet".to_string(),
                    description: Some("Fast".to_string()),
                },
                ModelInfo {
                    id: "opus".to_string(),
                    name: "Opus".to_string(),
                    description: None,
                },
            ]
        );
    }

    #[test]
    fn parses_wrapped_and_flat_session_updates() {
        let msg = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "hello " }
            }
        });
        assert_eq!(
            parse_session_update(&msg),
            SessionUpdateEvent::AgentMessageChunk("hello ".to_string())
        );

        let thought = json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": [{ "type": "text", "text": "thinking..." }]
        });
        assert_eq!(
            parse_session_update(&thought),
            SessionUpdateEvent::AgentThoughtChunk("thinking...".to_string())
        );

        let tool = json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc1",
                "title": "mcp__mini-harness__read",
                "kind": "read",
                "status": "in_progress"
            }
        });
        assert_eq!(
            parse_session_update(&tool),
            SessionUpdateEvent::ToolCall {
                id: "tc1".to_string(),
                title: "mcp__mini-harness__read".to_string(),
                kind: Some("read".to_string()),
                status: "in_progress".to_string(),
            }
        );

        let tool_update = json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc1",
                "status": "completed",
                "content": [{ "type": "text", "text": "file body" }]
            }
        });
        assert_eq!(
            parse_session_update(&tool_update),
            SessionUpdateEvent::ToolCallUpdate {
                id: "tc1".to_string(),
                title: None,
                status: Some("completed".to_string()),
                output: Some("file body".to_string()),
            }
        );

        let plan = json!({
            "update": {
                "sessionUpdate": "plan",
                "entries": [{ "content": "Inspect code", "status": "completed" }]
            }
        });
        assert_eq!(
            parse_session_update(&plan),
            SessionUpdateEvent::Plan("[completed] Inspect code".to_string())
        );
    }

    #[test]
    fn detects_load_session_capability_and_builds_params() {
        let params = load_session_params(
            "sess-42",
            "/work/dir",
            vec![json!({ "name": "mini-harness" })],
        );
        assert_eq!(
            params,
            json!({
                "sessionId": "sess-42",
                "cwd": "/work/dir",
                "mcpServers": [{ "name": "mini-harness" }]
            })
        );

        // Typical `agy acp` initialize response shape.
        let agy_init = json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "agy", "version": "1.0.0" },
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": { "embeddedContext": true, "image": true },
                "mcpCapabilities": { "http": true, "sse": true }
            }
        });
        assert!(agent_supports_load_session(&agy_init));

        // Snake-case variant and sessionCapabilities.load object variants.
        assert!(agent_supports_load_session(&json!({
            "agentCapabilities": { "load_session": true }
        })));
        assert!(agent_supports_load_session(&json!({
            "agentCapabilities": { "sessionCapabilities": { "load": {} } }
        })));
        assert!(agent_supports_load_session(&json!({
            "agentCapabilities": { "session_capabilities": { "load": {} } }
        })));

        // Minimal agent without loadSession capability.
        let minimal_init = json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "minimal-agent" },
            "agentCapabilities": {
                "loadSession": false
            }
        });
        assert!(!agent_supports_load_session(&minimal_init));
        assert!(!agent_supports_load_session(
            &json!({ "protocolVersion": 1 })
        ));
    }

    #[test]
    fn parses_reasoning_config_options_for_agy_and_claude() {
        let agy = json!({
            "sessionId": "s-agy",
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "gemini-2.5-pro",
                    "options": [
                        { "value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro" }
                    ]
                },
                {
                    "id": "thought_level",
                    "currentValue": "medium",
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" },
                        { "value": "xhigh", "name": "Extra High" }
                    ]
                }
            ]
        });
        let parsed_agy = parse_session_models(&agy);
        assert_eq!(parsed_agy.config_id.as_deref(), Some("model"));
        assert_eq!(parsed_agy.current_model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(
            parsed_agy.reasoning_config_id.as_deref(),
            Some("thought_level")
        );
        assert_eq!(parsed_agy.current_reasoning.as_deref(), Some("medium"));
        let agy_levels: Vec<&str> = parsed_agy
            .available_reasoning
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(agy_levels, vec!["low", "medium", "high", "xhigh"]);

        let claude = json!({
            "sessionId": "s-claude",
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "claude-sonnet-4",
                    "options": [
                        { "value": "claude-sonnet-4", "name": "Claude Sonnet 4" }
                    ]
                },
                {
                    "id": "effort",
                    "category": "thought_level",
                    "currentValue": "default",
                    "options": [
                        { "value": "default", "name": "Default" },
                        { "value": "low", "name": "Low" },
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" },
                        { "value": "xhigh", "name": "Extra High" },
                        { "value": "max", "name": "Max" }
                    ]
                }
            ]
        });
        let parsed_claude = parse_session_models(&claude);
        assert_eq!(parsed_claude.reasoning_config_id.as_deref(), Some("effort"));
        assert_eq!(parsed_claude.current_reasoning.as_deref(), Some("default"));
        let claude_levels: Vec<&str> = parsed_claude
            .available_reasoning
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(
            claude_levels,
            vec!["default", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn parse_session_models_sets_has_config_options_and_apply_update_clears_stale_reasoning() {
        let with_cfg_no_reasoning = json!({
            "sessionId": "s-no-reason",
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "gpt-oss-120b-medium",
                    "options": [
                        { "value": "gpt-oss-120b-medium", "name": "GPT OSS 120B Medium" }
                    ]
                }
            ]
        });
        let parsed_with_cfg = parse_session_models(&with_cfg_no_reasoning);
        assert!(parsed_with_cfg.has_config_options);
        assert_eq!(parsed_with_cfg.reasoning_config_id, None);
        assert_eq!(parsed_with_cfg.current_reasoning, None);
        assert!(parsed_with_cfg.available_reasoning.is_empty());

        let legacy = json!({
            "sessionId": "s-legacy",
            "models": {
                "currentModelId": "sonnet",
                "availableModels": [
                    { "modelId": "sonnet", "name": "Sonnet" }
                ]
            }
        });
        let parsed_legacy = parse_session_models(&legacy);
        assert!(!parsed_legacy.has_config_options);

        let mut state = SessionModels {
            has_config_options: true,
            config_id: Some("model".to_string()),
            current_model: Some("gemini-4-neon".to_string()),
            available: vec![],
            reasoning_config_id: Some("thought_level".to_string()),
            current_reasoning: Some("xhigh".to_string()),
            available_reasoning: vec![ModelInfo {
                id: "xhigh".to_string(),
                name: "Extra High".to_string(),
                description: None,
            }],
        };

        // Legacy update without configOptions preserves existing reasoning.
        state.apply_update(parsed_legacy, None);
        assert_eq!(state.reasoning_config_id.as_deref(), Some("thought_level"));
        assert_eq!(state.current_reasoning.as_deref(), Some("xhigh"));
        assert_eq!(state.available_reasoning.len(), 1);

        // Full configOptions snapshot without thought_level clears stale reasoning.
        state.apply_update(parsed_with_cfg, None);
        assert!(state.has_config_options);
        assert_eq!(state.current_model.as_deref(), Some("gpt-oss-120b-medium"));
        assert_eq!(state.reasoning_config_id, None);
        assert_eq!(state.current_reasoning, None);
        assert!(state.available_reasoning.is_empty());
    }

    #[test]
    fn initialize_params_reflects_allow_agent_tools() {
        let strict = initialize_params_for(false);
        assert_eq!(strict["clientCapabilities"]["fs"]["readTextFile"], false);
        assert_eq!(strict["clientCapabilities"]["fs"]["writeTextFile"], false);
        assert_eq!(strict["clientCapabilities"]["terminal"], false);

        let permissive = initialize_params_for(true);
        assert_eq!(permissive["clientCapabilities"]["fs"]["readTextFile"], true);
        assert_eq!(
            permissive["clientCapabilities"]["fs"]["writeTextFile"],
            true
        );
        assert_eq!(permissive["clientCapabilities"]["terminal"], true);

        assert_eq!(initialize_params(), permissive);
    }
}
