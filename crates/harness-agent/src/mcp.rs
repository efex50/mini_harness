use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::rpc::{BridgeToolCall, RpcClient, rpc_error, rpc_result};
use crate::tools::bug_report::{BUG_REPORT_TOOL, BugSink, run_bug_report};
use crate::tools::inbox::{INBOX_TOOL, run_inbox};
use crate::tools::knowledge::{KNOWLEDGE_TOOL, KnowledgeSink, run_knowledge};
use crate::tools::tg_reply::{TELEGRAM_REPLY_TOOL, TgReplySink, run_tg_reply};
use crate::tools::{
    AGENT_TOOL_DESCRIPTORS, AgentOffer, MCP_EXTRA_TOOLS_ENV, WorkspaceGuard, execute_tool,
    extra_tool_schema, parse_extra_tools, tool_schemas,
};
use harness_core::inbox::{AgentInbox, format_steer_injection};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

/// Configuration for a local MCP server session (never serialized, defaults to no `tg_reply`,
/// `knowledge`, `bug_report`, or `inbox`).
#[derive(Clone, Default)]
pub struct McpConfig {
    pub tools: Option<Vec<String>>,
    pub tg_reply: Option<Arc<dyn TgReplySink>>,
    pub knowledge: Option<Arc<dyn KnowledgeSink>>,
    pub bug_report: Option<Arc<dyn BugSink>>,
    pub inbox: Option<Arc<AgentInbox>>,
}

enum McpMode<'a> {
    /// `restrict`: only tools present in the served schema list may be called.
    Local(&'a WorkspaceGuard, bool, &'a McpConfig),
    Proxy(&'a RpcClient),
}

/// Computes the served MCP schemas and restriction flag from `config`.
fn resolve_local_schemas(config: &McpConfig) -> anyhow::Result<(Vec<Value>, bool)> {
    let (mut schemas, restrict) = match &config.tools {
        Some(names) => (select_tool_schemas(names)?, true),
        None => (tool_schemas(), false),
    };
    schemas.extend(
        AGENT_TOOL_DESCRIPTORS
            .iter()
            .filter(|descriptor| descriptor.is_extra())
            .filter(|descriptor| match descriptor.offer {
                AgentOffer::TelegramSink => config.tg_reply.is_some(),
                AgentOffer::KnowledgeSink => config.knowledge.is_some(),
                AgentOffer::BugSink => config.bug_report.is_some(),
                AgentOffer::SessionInbox => config.inbox.is_some(),
                _ => false,
            })
            .map(|descriptor| (descriptor.schema)()),
    );
    Ok((schemas, restrict))
}

/// Handles a single incoming MCP JSON-RPC 2.0 request against a local `WorkspaceGuard`.
///
/// Returns `None` for notifications (messages without a non-null `"id"` or
/// `"notifications/initialized"`).
pub async fn handle_mcp_request(guard: &WorkspaceGuard, msg: &Value) -> Option<Value> {
    let schemas = tool_schemas();
    handle_mcp_request_with_schemas(guard, &schemas, false, &McpConfig::default(), msg).await
}

/// Handles a single incoming MCP JSON-RPC 2.0 request using `config` (exposing
/// `telegram_reply` / `knowledge` / `inbox` if and only if attached).
pub async fn handle_mcp_request_with_config(
    guard: &WorkspaceGuard,
    config: &McpConfig,
    msg: &Value,
) -> Option<Value> {
    let (schemas, restrict) = match resolve_local_schemas(config) {
        Ok(v) => v,
        Err(err) => {
            let id = msg.get("id").filter(|v| !v.is_null())?;
            return Some(rpc_error(id, -32602, &format!("{err:#}")));
        }
    };
    handle_mcp_request_with_schemas(guard, &schemas, restrict, config, msg).await
}

/// Validates a `--tools` allowlist against the built-in tools and returns the matching schemas
/// (in the requested order, de-duplicated). Unknown names are an error listing the valid ones.
pub fn select_tool_schemas(names: &[String]) -> anyhow::Result<Vec<Value>> {
    let all = tool_schemas();
    let valid: Vec<String> = all
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut selected: Vec<String> = Vec::new();
    for raw in names {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        if !valid.iter().any(|v| v == name) {
            anyhow::bail!(
                "unknown MCP tool `{name}`; valid tools: {}",
                valid.join(", ")
            );
        }
        if !selected.iter().any(|s| s == name) {
            selected.push(name.to_string());
        }
    }
    if selected.is_empty() {
        anyhow::bail!("--tools list is empty; valid tools: {}", valid.join(", "));
    }
    Ok(selected
        .iter()
        .filter_map(|n| {
            all.iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(n.as_str()))
                .cloned()
        })
        .collect())
}

async fn handle_mcp_request_with_schemas(
    guard: &WorkspaceGuard,
    schemas: &[Value],
    restrict: bool,
    config: &McpConfig,
    msg: &Value,
) -> Option<Value> {
    let tg_reply = config.tg_reply.as_ref();
    let knowledge = config.knowledge.as_ref();
    let inbox = config.inbox.as_ref();
    let (id, method, params) = extract_request_parts(msg)?;
    if let Some(resp) = handle_common_method(id, method, params, schemas) {
        return Some(resp);
    }

    if method == "tools/call" {
        let (name, args) = match parse_tool_call_params(id, params) {
            Ok(parsed) => parsed,
            Err(err_resp) => return Some(err_resp),
        };
        let in_schemas = schemas
            .iter()
            .any(|t| t.get("name").and_then(Value::as_str) == Some(name));
        if restrict && !in_schemas {
            return Some(rpc_error(
                id,
                -32602,
                &format!("Tool `{name}` is not enabled on this MCP server"),
            ));
        }
        if name == INBOX_TOOL {
            let Some(inbox) = inbox.filter(|_| in_schemas) else {
                return Some(rpc_error(
                    id,
                    -32602,
                    &format!("Tool `{name}` is not enabled on this MCP server"),
                ));
            };
            let result = run_inbox(inbox.as_ref(), &args);
            return Some(call_tool_response(id, result.output, result.is_error));
        }
        let mut result = if name == TELEGRAM_REPLY_TOOL {
            let Some(sink) = tg_reply.filter(|_| in_schemas) else {
                return Some(rpc_error(
                    id,
                    -32602,
                    &format!("Tool `{name}` is not enabled on this MCP server"),
                ));
            };
            run_tg_reply(sink.as_ref(), &args).await
        } else if name == KNOWLEDGE_TOOL {
            let Some(sink) = knowledge.filter(|_| in_schemas) else {
                return Some(rpc_error(
                    id,
                    -32602,
                    &format!("Tool `{name}` is not enabled on this MCP server"),
                ));
            };
            run_knowledge(sink.as_ref(), &args).await
        } else if name == BUG_REPORT_TOOL {
            let Some(sink) = config.bug_report.as_ref().filter(|_| in_schemas) else {
                return Some(rpc_error(
                    id,
                    -32602,
                    &format!("Tool `{name}` is not enabled on this MCP server"),
                ));
            };
            run_bug_report(sink.as_ref(), &args).await
        } else {
            execute_tool(guard, name, args).await
        };
        if let Some(inbox) = inbox {
            let steers = inbox.drain_steers();
            if !steers.is_empty() {
                if !result.output.is_empty() {
                    result.output.push_str("\n\n");
                }
                result.output.push_str(&format_steer_injection(&steers));
            }
        }
        return Some(call_tool_response(id, result.output, result.is_error));
    }

    Some(rpc_error(id, -32601, "Method not found"))
}

/// Runs the built-in MCP NDJSON stdio server until stdin reaches EOF.
///
/// Diagnostics are never written to stdout because stdout carries protocol frames.
///
/// `tools` restricts both `tools/list` and `tools/call` to the named built-in tools
/// (`None` = all tools).
pub async fn run_mcp_stdio_server(
    guard: WorkspaceGuard,
    tools: Option<Vec<String>>,
) -> anyhow::Result<()> {
    run_mcp_stdio_server_with_config(
        guard,
        McpConfig {
            tools,
            tg_reply: None,
            knowledge: None,
            bug_report: None,
            inbox: None,
        },
    )
    .await
}

/// Runs the built-in MCP NDJSON stdio server with an explicit [`McpConfig`].
pub async fn run_mcp_stdio_server_with_config(
    guard: WorkspaceGuard,
    config: McpConfig,
) -> anyhow::Result<()> {
    let (schemas, restrict) = resolve_local_schemas(&config)?;
    run_stdio_loop(McpMode::Local(&guard, restrict, &config), &schemas).await
}

/// Runs an MCP NDJSON stdio proxy forwarding `tools/call` to a remote harness bridge.
pub async fn run_mcp_proxy_stdio(bridge_addr: &str) -> anyhow::Result<()> {
    run_mcp_proxy_stdio_with_tools(bridge_addr, None).await
}

/// Runs an MCP NDJSON stdio proxy forwarding `tools/call` to a remote harness bridge,
/// optionally restricting `tools/list` and `tools/call` to `tools`.
pub async fn run_mcp_proxy_stdio_with_tools(
    bridge_addr: &str,
    tools: Option<Vec<String>>,
) -> anyhow::Result<()> {
    let mut schemas = match tools {
        Some(names) => select_tool_schemas(&names)?,
        None => tool_schemas(),
    };
    if let Ok(raw) = std::env::var(MCP_EXTRA_TOOLS_ENV) {
        schemas.extend(
            parse_extra_tools(&raw)
                .into_iter()
                .filter_map(extra_tool_schema),
        );
    }
    run_mcp_proxy_stdio_with_schemas(bridge_addr, schemas, None).await
}

/// Runs an MCP NDJSON stdio proxy with a custom `tools/list` schema list and an
/// optional initial authentication JSON line written immediately after connecting.
pub async fn run_mcp_proxy_stdio_with_schemas(
    connect_addr: &str,
    schemas: Vec<Value>,
    initial_auth_line: Option<String>,
) -> anyhow::Result<()> {
    run_mcp_proxy_io_with_schemas(
        connect_addr,
        schemas,
        initial_auth_line,
        tokio::io::stdin(),
        tokio::io::stdout(),
    )
    .await
}

async fn run_mcp_proxy_io_with_schemas<R, W>(
    connect_addr: &str,
    schemas: Vec<Value>,
    initial_auth_line: Option<String>,
    stdin: R,
    stdout: W,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let stream = tokio::net::TcpStream::connect(connect_addr).await?;
    let (read_half, mut write_half) = stream.into_split();
    if let Some(mut auth_line) = initial_auth_line {
        if !auth_line.ends_with('\n') {
            auth_line.push('\n');
        }
        write_half.write_all(auth_line.as_bytes()).await?;
        write_half.flush().await?;
    }
    let (bridge_rpc, _req_rx, _notif_rx) = RpcClient::spawn(read_half, write_half);
    run_stdio_loop_with_io(McpMode::Proxy(&bridge_rpc), &schemas, stdin, stdout).await
}

async fn run_stdio_loop(mode: McpMode<'_>, schemas: &[Value]) -> anyhow::Result<()> {
    run_stdio_loop_with_io(mode, schemas, tokio::io::stdin(), tokio::io::stdout()).await
}

async fn run_stdio_loop_with_io<R, W>(
    mode: McpMode<'_>,
    schemas: &[Value],
    stdin: R,
    mut stdout: W,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(stdin).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("[mcp] ignoring invalid JSON line: {err}");
                continue;
            }
        };
        let response = match mode {
            McpMode::Local(guard, restrict, config) => {
                handle_mcp_request_with_schemas(guard, schemas, restrict, config, &msg).await
            }
            McpMode::Proxy(rpc) => handle_proxy_request(rpc, schemas, &msg).await,
        };
        if let Some(resp) = response {
            let out = serde_json::to_string(&resp)?;
            stdout.write_all(out.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }

    Ok(())
}

async fn handle_proxy_request(
    bridge_rpc: &RpcClient,
    schemas: &[Value],
    msg: &Value,
) -> Option<Value> {
    let (id, method, params) = extract_request_parts(msg)?;
    if let Some(resp) = handle_common_method(id, method, params, schemas) {
        return Some(resp);
    }

    if method == "tools/call" {
        let (name, args) = match parse_tool_call_params(id, params) {
            Ok(parsed) => parsed,
            Err(err_resp) => return Some(err_resp),
        };
        if !schemas
            .iter()
            .any(|s| s.get("name").and_then(Value::as_str) == Some(name))
        {
            return Some(rpc_error(
                id,
                -32602,
                &format!("Tool `{name}` is not enabled on this MCP server"),
            ));
        }
        let call = BridgeToolCall {
            name,
            arguments: &args,
        };
        let mut images = Vec::new();
        let (output, is_error) = match bridge_rpc
            .request(BridgeToolCall::METHOD, call.params())
            .await
        {
            Ok(val) => {
                let output = val
                    .get("output")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| val.to_string());
                let is_error = val
                    .get("isError")
                    .or_else(|| val.get("is_error"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                images = image_blocks(&val);
                (output, is_error)
            }
            Err(err) => (format!("Remote tool call failed: {err}"), true),
        };
        let mut response = call_tool_response(id, output, is_error);
        if let Some(content) = response
            .pointer_mut("/result/content")
            .and_then(Value::as_array_mut)
        {
            content.append(&mut images);
        }
        return Some(response);
    }

    Some(rpc_error(id, -32601, "Method not found"))
}

/// MCP image content blocks for the `images` of a bridge reply.
fn image_blocks(reply: &Value) -> Vec<Value> {
    reply
        .get("images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|image| {
            let mime = image.get("mimeType").and_then(Value::as_str)?;
            let data = image.get("data").and_then(Value::as_str)?;
            mime.starts_with("image/")
                .then(|| json!({ "type": "image", "data": data, "mimeType": mime }))
        })
        .collect()
}

fn extract_request_parts(msg: &Value) -> Option<(&Value, &str, &Value)> {
    let id = msg.get("id").filter(|v| !v.is_null())?;
    let method = msg.get("method").and_then(|v| v.as_str())?;
    if method == "notifications/initialized" {
        return None;
    }
    let params = msg.get("params").unwrap_or(&Value::Null);
    Some((id, method, params))
}

fn handle_common_method(
    id: &Value,
    method: &str,
    params: &Value,
    schemas: &[Value],
) -> Option<Value> {
    match method {
        "initialize" => {
            let protocol_version = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(rpc_result(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "mini-harness",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            ))
        }
        "ping" => Some(rpc_result(id, json!({}))),
        "tools/list" => Some(rpc_result(id, json!({ "tools": schemas }))),
        _ => None,
    }
}

fn parse_tool_call_params<'a>(id: &Value, params: &'a Value) -> Result<(&'a str, Value), Value> {
    let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
        return Err(rpc_error(id, -32602, "Invalid params: missing tool name"));
    };
    let args = match params.get("arguments") {
        Some(v) if !v.is_null() => v.clone(),
        _ => json!({}),
    };
    Ok((name, args))
}

fn call_tool_response(id: &Value, output: String, is_error: bool) -> Value {
    rpc_result(
        id,
        json!({
            "content": [{ "type": "text", "text": output }],
            "isError": is_error,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn handle_initialize_ping_and_notifications() {
        let dir = tempfile::TempDir::new().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        });
        let resp = handle_mcp_request(&guard, &init_req).await.unwrap();
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(resp["result"]["serverInfo"]["name"], "mini-harness");
        assert!(resp["result"]["capabilities"]["tools"].is_object());

        let init_default = json!({
            "jsonrpc": "2.0",
            "id": "init-2",
            "method": "initialize",
            "params": {}
        });
        let resp_default = handle_mcp_request(&guard, &init_default).await.unwrap();
        assert_eq!(resp_default["result"]["protocolVersion"], "2024-11-05");

        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        assert!(handle_mcp_request(&guard, &notif).await.is_none());

        let ping = json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" });
        let ping_resp = handle_mcp_request(&guard, &ping).await.unwrap();
        assert_eq!(
            ping_resp,
            json!({ "jsonrpc": "2.0", "id": 3, "result": {} })
        );

        let null_id = json!({ "id": null, "method": "ping" });
        assert!(handle_mcp_request(&guard, &null_id).await.is_none());
    }

    #[tokio::test]
    async fn handle_tools_list_and_calls() {
        let dir = tempfile::TempDir::new().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let list_req = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/list"
        });
        let list_resp = handle_mcp_request(&guard, &list_req).await.unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
            .collect();
        assert!(names.contains(&"ls"));
        assert!(names.contains(&"read"));
        assert!(names.contains(&"edit"));
        assert!(names.contains(&"shell"));

        let edit_req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "edit",
                "arguments": {
                    "path": "note.txt",
                    "old_text": "",
                    "new_text": "hello mcp\n",
                    "replace_all": false,
                    "create_if_missing": true
                }
            }
        });
        let edit_resp = handle_mcp_request(&guard, &edit_req).await.unwrap();
        assert_eq!(edit_resp["result"]["isError"], false);

        let ls_req = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "ls",
                "arguments": {
                    "path": ".",
                    "depth": 1,
                    "show_hidden": false,
                    "max_entries": 200
                }
            }
        });
        let ls_resp = handle_mcp_request(&guard, &ls_req).await.unwrap();
        assert_eq!(ls_resp["result"]["isError"], false);
        let ls_text = ls_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(ls_text.contains("note.txt"), "ls output: {ls_text}");

        let read_req = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "read",
                "arguments": {
                    "path": "note.txt",
                    "offset": 1,
                    "limit": 200
                }
            }
        });
        let read_resp = handle_mcp_request(&guard, &read_req).await.unwrap();
        assert_eq!(read_resp["result"]["isError"], false);
        let read_text = read_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(read_text.contains("hello mcp"), "read output: {read_text}");

        let shell_req = json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "shell",
                "arguments": {
                    "command": "echo mcp-shell-ok",
                    "cwd": ".",
                    "timeout_ms": 5000
                }
            }
        });
        let shell_resp = handle_mcp_request(&guard, &shell_req).await.unwrap();
        assert_eq!(shell_resp["result"]["isError"], false);
        let shell_text = shell_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            shell_text.contains("mcp-shell-ok"),
            "shell output: {shell_text}"
        );
    }

    #[tokio::test]
    async fn handle_unknown_method() {
        let dir = tempfile::TempDir::new().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let id = json!({ "opaque": [99, null] });
        let req = json!({ "id": id, "method": "nonexistent/method" });
        let resp = handle_mcp_request(&guard, &req).await.unwrap();
        assert_eq!(
            resp,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            })
        );
    }

    #[tokio::test]
    async fn proxy_writes_initial_auth_line_and_returns_custom_schemas() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();

            let first = lines.next_line().await.unwrap().unwrap();
            let auth_val: Value = serde_json::from_str(&first).unwrap();
            assert_eq!(auth_val["type"], "admin_bridge_auth");
            assert_eq!(auth_val["secret"], "sec-123");

            let rpc_line = lines.next_line().await.unwrap().unwrap();
            let rpc_req: Value = serde_json::from_str(&rpc_line).unwrap();
            assert_eq!(rpc_req["method"], "harness/tool_call");
            assert_eq!(rpc_req["params"]["name"], "custom_ping");

            let resp = json!({
                "jsonrpc": "2.0",
                "id": rpc_req["id"],
                "result": { "output": "pong", "isError": false }
            });
            writer
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
        });

        let custom_schemas = vec![json!({
            "name": "custom_ping",
            "description": "Custom test tool",
            "inputSchema": { "type": "object", "properties": {} }
        })];
        let auth_line = json!({"type": "admin_bridge_auth", "secret": "sec-123"}).to_string();

        let (mut stdin_writer, stdin_reader) = tokio::io::duplex(4096);
        let (stdout_writer, stdout_reader) = tokio::io::duplex(4096);

        let proxy_task = tokio::spawn(async move {
            run_mcp_proxy_io_with_schemas(
                &addr,
                custom_schemas,
                Some(auth_line),
                stdin_reader,
                stdout_writer,
            )
            .await
            .unwrap();
        });

        let list_req = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let call_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "custom_ping", "arguments": {} }
        });
        stdin_writer
            .write_all(format!("{list_req}\n{call_req}\n").as_bytes())
            .await
            .unwrap();
        stdin_writer.flush().await.unwrap();
        drop(stdin_writer);

        let mut out_lines = BufReader::new(stdout_reader).lines();
        let list_resp: Value =
            serde_json::from_str(&out_lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(list_resp["result"]["tools"][0]["name"], "custom_ping");

        let call_resp: Value =
            serde_json::from_str(&out_lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(call_resp["result"]["isError"], false);
        assert_eq!(call_resp["result"]["content"][0]["text"], "pong");

        proxy_task.await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn bridge_images_become_mcp_image_blocks() {
        let reply = json!({ "images": [
            { "mimeType": "image/png", "data": "AAAA" },
            { "mimeType": "text/html", "data": "AAAA" },
            { "data": "AAAA" },
        ]});
        assert_eq!(
            image_blocks(&reply),
            [json!({ "type": "image", "data": "AAAA", "mimeType": "image/png" })]
        );
        assert!(image_blocks(&json!({ "output": "x" })).is_empty());
    }

    #[test]
    fn select_tool_schemas_validates_names() {
        let ok = select_tool_schemas(&["read".into(), " ls ".into(), "read".into()]).unwrap();
        let names: Vec<&str> = ok.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["read", "ls"]);

        let err = select_tool_schemas(&["read".into(), "nope".into()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown MCP tool `nope`"), "{err}");
        assert!(err.contains("shell") && err.contains("edit"), "{err}");
        assert!(select_tool_schemas(&[]).is_err());
    }

    #[tokio::test]
    async fn tool_filter_limits_list_and_calls() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let schemas = select_tool_schemas(&["read".into()]).unwrap();
        let config = McpConfig::default();

        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let resp = handle_mcp_request_with_schemas(&guard, &schemas, true, &config, &list)
            .await
            .unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "read");

        let blocked = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "shell", "arguments": { "command": "echo hi" } }
        });
        let resp = handle_mcp_request_with_schemas(&guard, &schemas, true, &config, &blocked)
            .await
            .unwrap();
        assert_eq!(resp["error"]["code"], -32602);
        assert!(resp.get("result").is_none());

        let allowed = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "read", "arguments": { "path": "a.txt" } }
        });
        let resp = handle_mcp_request_with_schemas(&guard, &schemas, true, &config, &allowed)
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false, "{resp}");

        // Default (unrestricted) behaviour is unchanged.
        let resp = handle_mcp_request(&guard, &list).await.unwrap();
        assert!(resp["result"]["tools"].as_array().unwrap().len() > 1);
    }

    #[tokio::test]
    async fn handle_proxy_request_rejects_excluded_tool_before_forwarding() {
        let (a, _b) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(a);
        let (rpc, _req_rx, _notif_rx) = RpcClient::spawn(r, w);
        let schemas = select_tool_schemas(&["read".into()]).unwrap();

        let blocked = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "shell", "arguments": { "command": "echo nope" } }
        });
        let resp = handle_proxy_request(&rpc, &schemas, &blocked)
            .await
            .unwrap();
        assert_eq!(resp["id"], 7);
        assert_eq!(resp["error"]["code"], -32602);
        let msg = resp["error"]["message"].as_str().unwrap();
        assert!(msg.contains("Tool `shell` is not enabled"), "{msg}");
        assert!(resp.get("result").is_none());
    }

    struct TestTgSink(std::sync::Mutex<Vec<String>>);

    impl TgReplySink for TestTgSink {
        fn send(&self, text: String) -> crate::tools::TgReplyFuture<'_> {
            Box::pin(async move {
                self.0.lock().unwrap().push(text);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn tg_reply_absent_when_none_and_present_when_some_in_mcp() {
        let dir = tempfile::TempDir::new().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "telegram_reply", "arguments": { "text": "hello" } }
        });

        // Default / tg_reply = None: absent from tools/list, direct call errors.
        let default_cfg = McpConfig::default();
        assert!(default_cfg.tg_reply.is_none());
        let resp = handle_mcp_request_with_config(&guard, &default_cfg, &list)
            .await
            .unwrap();
        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(!names.contains(&TELEGRAM_REPLY_TOOL));

        let err_resp = handle_mcp_request_with_config(&guard, &default_cfg, &call)
            .await
            .unwrap();
        assert_eq!(err_resp["error"]["code"], -32602);
        assert!(err_resp.get("result").is_none());

        // tg_reply = Some(...): present in tools/list and callable.
        let sink = Arc::new(TestTgSink(std::sync::Mutex::new(Vec::new())));
        let enabled_cfg = McpConfig {
            tools: Some(vec!["read".into()]),
            tg_reply: Some(Arc::clone(&sink) as Arc<dyn TgReplySink>),
            knowledge: None,
            bug_report: None,
            inbox: None,
        };
        let resp = handle_mcp_request_with_config(&guard, &enabled_cfg, &list)
            .await
            .unwrap();
        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, ["read", "telegram_reply"]);

        let ok_resp = handle_mcp_request_with_config(&guard, &enabled_cfg, &call)
            .await
            .unwrap();
        assert_eq!(ok_resp["result"]["isError"], false, "{ok_resp}");
        assert_eq!(ok_resp["result"]["content"][0]["text"], "sent");
        assert_eq!(*sink.0.lock().unwrap(), vec!["hello"]);
    }

    #[tokio::test]
    async fn bug_report_mcp_tool_is_gated_by_sink() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let call = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "bug_report", "arguments": { "title": "t" } }
        });
        let mut config = McpConfig {
            tools: Some(vec!["read".to_string()]),
            ..Default::default()
        };
        let denied = handle_mcp_request_with_config(&guard, &config, &call)
            .await
            .unwrap();
        assert_eq!(denied["error"]["code"], -32602);

        config.bug_report = Some(Arc::new(
            crate::tools::bug_report::RecordingBugSink::default(),
        ));
        let ok = handle_mcp_request_with_config(&guard, &config, &call)
            .await
            .unwrap();
        assert_eq!(ok["result"]["isError"], false, "{ok}");
    }

    #[tokio::test]
    async fn knowledge_mcp_tool_is_gated_by_sink() {
        struct TestKbSink(std::sync::Mutex<Vec<Value>>);
        impl KnowledgeSink for TestKbSink {
            fn call(&self, args: Value) -> crate::tools::KnowledgeFuture<'_> {
                self.0.lock().unwrap().push(args);
                Box::pin(async { Ok("{\"ok\":true}".to_string()) })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let call = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "knowledge", "arguments": { "action": "index" } }
        });

        let default_cfg = McpConfig {
            tools: Some(vec!["read".into()]),
            ..Default::default()
        };
        let resp = handle_mcp_request_with_config(&guard, &default_cfg, &list)
            .await
            .unwrap();
        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(!names.contains(&KNOWLEDGE_TOOL));
        let err_resp = handle_mcp_request_with_config(&guard, &default_cfg, &call)
            .await
            .unwrap();
        assert_eq!(err_resp["error"]["code"], -32602);

        let sink = Arc::new(TestKbSink(std::sync::Mutex::new(Vec::new())));
        let enabled_cfg = McpConfig {
            tools: Some(vec!["read".into()]),
            tg_reply: None,
            knowledge: Some(Arc::clone(&sink) as Arc<dyn KnowledgeSink>),
            bug_report: None,
            inbox: None,
        };
        let resp = handle_mcp_request_with_config(&guard, &enabled_cfg, &list)
            .await
            .unwrap();
        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, ["read", "knowledge"]);

        let ok_resp = handle_mcp_request_with_config(&guard, &enabled_cfg, &call)
            .await
            .unwrap();
        assert_eq!(ok_resp["result"]["isError"], false, "{ok_resp}");
        assert_eq!(ok_resp["result"]["content"][0]["text"], "{\"ok\":true}");
        assert_eq!(sink.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn inbox_mcp_tool_and_steer_injection_on_tool_result() {
        use harness_core::inbox::InboxKind;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello world").unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
        let inbox = Arc::new(AgentInbox::with_defaults());

        let cfg = McpConfig {
            tools: Some(vec!["read".into()]),
            tg_reply: None,
            knowledge: None,
            bug_report: None,
            inbox: Some(Arc::clone(&inbox)),
        };

        // Enqueue both a queued and a steer message.
        inbox.push("user", InboxKind::Queued, "after turn").unwrap();
        inbox
            .push("user", InboxKind::Steer, "stop and check note")
            .unwrap();

        // Calling a normal tool (`read`) injects the steer message as <queued_messages>
        // while leaving the queued message intact for `inbox(action="read")`.
        let read_call = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "read", "arguments": { "path": "note.txt" } }
        });
        let read_resp = handle_mcp_request_with_config(&guard, &cfg, &read_call)
            .await
            .unwrap();
        let read_text = read_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(read_text.contains("hello world"));
        assert!(read_text.contains("<queued_messages>"));
        assert!(read_text.contains("stop and check note"));
        assert!(!read_text.contains("after turn"));

        // Now `inbox(action="read")` consumes the remaining queued message.
        let inbox_call = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "inbox", "arguments": { "action": "read" } }
        });
        let inbox_resp = handle_mcp_request_with_config(&guard, &cfg, &inbox_call)
            .await
            .unwrap();
        let inbox_text = inbox_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(inbox_text.contains("after turn"));
        assert!(inbox.is_empty());
    }

    #[test]
    fn local_workspace_inventory_never_advertises_worker_proxies() {
        let local = tool_schemas();
        assert!(
            local
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .all(|name| !name.starts_with("worker_")),
            "workspace MCP must stay local-only"
        );
        let err = select_tool_schemas(&["worker_read".into()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown MCP tool `worker_read`"), "{err}");
    }

    /// The Main profile serves a custom schema list; only names in that list may reach the
    /// bridge, and the nested proxy arguments are forwarded untouched.
    #[tokio::test]
    async fn proxy_forwards_only_listed_worker_proxies_with_nested_arguments() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let forwarded = json!({
            "name": "worker_read",
            "arguments": {
                "project_id": "api",
                "arguments": { "path": "src/lib.rs", "limit": 5 }
            }
        });

        let expected = forwarded.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let auth: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(auth["type"], "admin_bridge_auth");

            let req: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req["method"], "harness/tool_call");
            assert_eq!(req["params"], expected);
            let resp = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "output": "worker says hi", "isError": false }
            });
            writer
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();

            // Blocked calls were rejected locally, so nothing else may arrive.
            let extra =
                tokio::time::timeout(std::time::Duration::from_millis(300), lines.next_line())
                    .await;
            assert!(
                !matches!(extra, Ok(Ok(Some(_)))),
                "unlisted tool reached the bridge: {extra:?}"
            );
        });

        let schemas = vec![json!({
            "name": "worker_read",
            "description": "Read on a remote worker",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "worker_id": { "type": "string" },
                    "arguments": { "type": "object" }
                },
                "required": ["arguments"],
                "oneOf": [{ "required": ["project_id"] }, { "required": ["worker_id"] }],
                "additionalProperties": false
            }
        })];
        let auth_line = json!({ "type": "admin_bridge_auth", "secret": "sec-xyz" }).to_string();
        let (mut stdin_writer, stdin_reader) = tokio::io::duplex(8192);
        let (stdout_writer, stdout_reader) = tokio::io::duplex(8192);
        let proxy = tokio::spawn(async move {
            run_mcp_proxy_io_with_schemas(
                &addr,
                schemas,
                Some(auth_line),
                stdin_reader,
                stdout_writer,
            )
            .await
            .unwrap();
        });

        let call = |id: u64, name: &str, arguments: Value| {
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            })
        };
        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let requests = [
            list,
            call(
                2,
                "worker_shell",
                json!({ "worker_id": "w1", "arguments": {} }),
            ),
            call(3, "read", json!({ "path": "src/lib.rs" })),
            call(4, "worker_read", forwarded["arguments"].clone()),
        ];
        let mut payload = String::new();
        for request in &requests {
            payload.push_str(&format!("{request}\n"));
        }
        stdin_writer.write_all(payload.as_bytes()).await.unwrap();
        stdin_writer.flush().await.unwrap();
        drop(stdin_writer);

        let mut out = BufReader::new(stdout_reader).lines();
        let mut responses = Vec::new();
        for _ in 0..requests.len() {
            let line = out.next_line().await.unwrap().unwrap();
            responses.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        let tools = responses[0]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "worker_read");
        for (resp, id) in responses[1..3].iter().zip([2, 3]) {
            assert_eq!(resp["id"], id);
            assert_eq!(resp["error"]["code"], -32602, "{resp}");
            assert!(resp.get("result").is_none());
        }
        let ok = &responses[3];
        assert_eq!(ok["id"], 4);
        assert_eq!(ok["result"]["isError"], false);
        assert_eq!(ok["result"]["content"][0]["text"], "worker says hi");

        proxy.await.unwrap();
        server.await.unwrap();
    }
}
