use harness_core::fleet::redact::redact_secrets;
use harness_core::rpc::{BridgeToolCall, rpc_error, rpc_result};

use super::*;

const BRIDGE_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const BRIDGE_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Whether an ACP permission request for the recognized admin MCP tool `name` may be allowed
/// for an agent with `main_tools`. Worker workspace proxies exist only on the Main Agent; every
/// other agent (Admin, Telegram) must never auto-allow them. All other recognized names keep
/// their historical behavior (the call itself is still admitted or refused by the tool handler).
pub(super) fn acp_permission_admits(main_tools: bool, name: &str) -> bool {
    main_tools || !name.starts_with(crate::ops::WORKER_PROXY_PREFIX)
}

impl AdminAgent {
    pub(super) fn spawn_acp_dispatcher(
        self: &Arc<Self>,
        mut req_rx: mpsc::UnboundedReceiver<IncomingRequest>,
        mut notif_rx: mpsc::UnboundedReceiver<IncomingNotification>,
    ) -> Vec<JoinHandle<()>> {
        let notif_agent = Arc::clone(self);
        let notif_task = tokio::spawn(async move {
            while let Some(notif) = notif_rx.recv().await {
                notif_agent.handle_acp_notification(notif);
            }
        });

        let req_agent = Arc::clone(self);
        let req_task = tokio::spawn(async move {
            while let Some(req) = req_rx.recv().await {
                let agent = Arc::clone(&req_agent);
                tokio::spawn(async move {
                    agent.handle_acp_request(req).await;
                });
            }
        });

        vec![notif_task, req_task]
    }

    pub(super) fn handle_acp_notification(&self, notif: IncomingNotification) {
        if notif.method != "session/update" {
            return;
        }
        let suppress = self.suppress_replay.load(Ordering::SeqCst);
        match parse_session_update(&notif.params) {
            SessionUpdateEvent::AgentMessageChunk(text) => {
                if !suppress && !text.is_empty() {
                    self.emit(json!({ "kind": "agent", "text": text }));
                }
            }
            SessionUpdateEvent::AgentThoughtChunk(text) => {
                if !suppress && !text.is_empty() {
                    self.emit(json!({ "kind": "thought", "text": text }));
                }
            }
            SessionUpdateEvent::ToolCall {
                id,
                title,
                kind: _,
                status,
            } => {
                if !suppress {
                    self.emit(json!({
                        "kind": "tool_call",
                        "id": id,
                        "title": title,
                        "status": status,
                    }));
                }
            }
            SessionUpdateEvent::ToolCallUpdate {
                id,
                title,
                status,
                output,
            } => {
                if !suppress {
                    let capped = output.as_deref().map(|s| truncate_utf8_bytes(s, 4096));
                    self.emit(json!({
                        "kind": "tool_update",
                        "id": id,
                        "title": title,
                        "status": status,
                        "output": capped,
                    }));
                }
            }
            SessionUpdateEvent::Plan(plan) => {
                if !suppress && !plan.is_empty() {
                    self.emit(json!({
                        "kind": "status",
                        "text": format!("Plan:\n{plan}"),
                    }));
                }
            }
            SessionUpdateEvent::ConfigOptionsUpdated(updated) => {
                {
                    let mut st = self
                        .status_state
                        .lock()
                        .expect("status_state lock poisoned");
                    let merged_available =
                        merge_available_for_backend(&updated.available, st.backend);
                    st.models.apply_update(updated, merged_available);
                }
                self.emit(json!({
                    "kind": "config_updated",
                    "status": self.status(),
                }));
            }
            SessionUpdateEvent::Unknown(_) => {}
        }
    }

    pub(super) async fn handle_acp_request(&self, req: IncomingRequest) {
        match req.method.as_str() {
            "session/request_permission" => {
                let tool_call = req.params.get("toolCall").unwrap_or(&Value::Null);
                let title = tool_call
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let raw_input = tool_call.get("rawInput").unwrap_or(&Value::Null);
                let meta = tool_call.get("_meta");
                let options: Vec<PermissionOption> = req
                    .params
                    .get("options")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();

                let resp = if is_admin_mcp_tool(title, raw_input, meta)
                    .is_some_and(|name| acp_permission_admits(self.cfg.policy.main_tools, name))
                {
                    allow_permission_response(&options)
                } else {
                    let kind = tool_call.get("kind").and_then(Value::as_str).unwrap_or("-");
                    let meta_keys: Vec<&str> = meta
                        .and_then(Value::as_object)
                        .map(|o| o.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    let redacted_title = redact_secrets(title);
                    eprintln!(
                        "[admin-agent] blocked non-admin tool: title={redacted_title} kind={kind} meta_keys={meta_keys:?}"
                    );
                    self.admin.audit.denied(
                        "admin_agent.acp_blocked",
                        self.audit_actor(),
                        None,
                        json!({
                            "title": truncate_detail(&redacted_title),
                            "kind": kind,
                            "meta_keys": meta_keys,
                            "on_behalf_of": self.on_behalf_of(),
                        }),
                        "non-admin tool blocked by policy",
                    );
                    self.emit(json!({
                        "kind": "blocked",
                        "title": redacted_title,
                        "reason": "non-admin tool blocked by policy",
                    }));
                    reject_permission_response(&options)
                };
                let _ = req.responder.ok(resp).await;
            }
            other => {
                self.emit(json!({
                    "kind": "blocked",
                    "title": other,
                }));
                let _ = req
                    .responder
                    .err(-32601, format!("method disabled for admin agent: {other}"))
                    .await;
            }
        }
    }

    /// Spawns the loopback MCP bridge of one ACP session. `bridge_epoch` is the `session_epoch`
    /// at spawn time: every tool call relayed through this bridge is dispatched against it, so a
    /// bridge that outlives its session (reset, recycle, discard) can only be refused.
    pub(super) async fn spawn_admin_mcp_bridge(
        self: &Arc<Self>,
        expected_secret: String,
        bridge_epoch: u64,
    ) -> Result<(String, JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?.to_string();
        let agent = Arc::clone(self);

        let task = tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                let agent_conn = Arc::clone(&agent);
                let secret = expected_secret.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut buf_reader = BufReader::new(reader);

                    let first_line = match tokio::time::timeout(
                        BRIDGE_AUTH_TIMEOUT,
                        read_line_capped(&mut buf_reader, 64 * 1024),
                    )
                    .await
                    {
                        Ok(Ok(Some(line))) => line,
                        _ => return,
                    };

                    let Ok(auth_msg) = serde_json::from_str::<Value>(first_line.trim()) else {
                        return;
                    };
                    if auth_msg.get("type").and_then(Value::as_str) != Some("admin_bridge_auth") {
                        return;
                    }
                    let Some(presented) = auth_msg.get("secret").and_then(Value::as_str) else {
                        return;
                    };
                    if !constant_time_eq(presented.as_bytes(), secret.as_bytes()) {
                        return;
                    }

                    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                    let writer_task = tokio::spawn(async move {
                        while let Some(mut line) = out_rx.recv().await {
                            if !line.ends_with('\n') {
                                line.push('\n');
                            }
                            if writer.write_all(line.as_bytes()).await.is_err() {
                                break;
                            }
                            if writer.flush().await.is_err() {
                                break;
                            }
                        }
                    });

                    while let Ok(Some(line)) =
                        read_line_capped(&mut buf_reader, BRIDGE_MAX_LINE_BYTES).await
                    {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        let Some(id) = val.get("id").cloned() else {
                            continue;
                        };
                        let method = val
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let params = val.get("params").cloned().unwrap_or(Value::Null);

                        let agent_req = Arc::clone(&agent_conn);
                        let tx = out_tx.clone();
                        // Turn generation is captured when the request arrives, before the
                        // handler task is spawned, so a turn that starts later cannot adopt it.
                        let turn_gen = agent_req.turn_generation.load(Ordering::SeqCst);
                        tokio::spawn(async move {
                            let resp = if method == BridgeToolCall::METHOD {
                                match agent_req
                                    .handle_admin_tool_call_at(&params, bridge_epoch, turn_gen)
                                    .await
                                {
                                    Ok(result) => rpc_result(&id, result),
                                    Err((code, message)) => rpc_error(&id, code, &message),
                                }
                            } else {
                                rpc_error(
                                    &id,
                                    -32601,
                                    &format!("unsupported admin bridge method: {method}"),
                                )
                            };
                            if let Ok(encoded) = serde_json::to_string(&resp) {
                                let _ = tx.send(encoded);
                            }
                        });
                    }

                    writer_task.abort();
                });
            }
        });

        Ok((addr, task))
    }
}

pub(super) fn loopback_dial_addr(raw: &str) -> String {
    let norm = normalize_fleet_server_addr(raw);
    if let Some(port) = norm.strip_prefix("0.0.0.0:") {
        return format!("127.0.0.1:{port}");
    }
    if let Some(port) = norm.strip_prefix("[::]:") {
        return format!("[::1]:{port}");
    }
    norm
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::proto::FleetServerConfig;
    use crate::fleet::server::FleetState;

    fn test_agent() -> Arc<AdminAgent> {
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        AdminAgent::new(
            state.admin_core(),
            AdminAgentConfig {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some("cat".to_string()),
                fleet_addr: "127.0.0.1:1".to_string(),
                fleet_tls: None,
                ..AdminAgentConfig::default()
            },
        )
    }

    async fn bridge_request_line(addr: &str, secret: &str, request: Value) -> String {
        let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (reader, mut writer) = stream.into_split();
        let auth = json!({ "type": "admin_bridge_auth", "secret": secret });
        writer
            .write_all(format!("{auth}\n{request}\n").as_bytes())
            .await
            .expect("write");
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        let count = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("bridge reply in time")
            .expect("read");
        assert!(count > 0, "expected a reply line");
        line
    }

    /// One authenticated `harness/tool_call` over a fresh loopback bridge connection.
    async fn bridge_call(addr: &str, secret: &str, name: &str, arguments: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "harness/tool_call",
            "params": { "name": name, "arguments": arguments },
        });
        let line = bridge_request_line(addr, secret, request).await;
        serde_json::from_str(&line).expect("json reply")
    }

    fn refused(resp: &Value) -> bool {
        resp.get("error").is_some() || resp["result"]["isError"] == true
    }

    #[test]
    fn worker_proxies_are_never_auto_allowed_for_non_main_agents() {
        assert!(!acp_permission_admits(false, "worker_read"));
        assert!(acp_permission_admits(true, "worker_read"));
        assert!(acp_permission_admits(false, "fleet"));
    }

    #[tokio::test]
    async fn bridge_error_lines_preserve_ids_and_messages() {
        let agent = test_agent();
        let epoch = agent.session_epoch.load(Ordering::SeqCst);
        let secret = "bridge-secret";
        let (addr, task) = agent
            .spawn_admin_mcp_bridge(secret.to_string(), epoch)
            .await
            .expect("bridge");

        let unknown = json!({ "id": null, "method": "custom/missing" });
        let expected = json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": { "code": -32601, "message": "unsupported admin bridge method: custom/missing" }
        });
        assert_eq!(
            bridge_request_line(&addr, secret, unknown).await,
            format!("{expected}\n")
        );

        let id = json!({ "opaque": [1, null] });
        let missing_name = json!({ "jsonrpc": "1.0", "id": id, "method": "harness/tool_call" });
        let expected = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32602, "message": "missing 'name' parameter" }
        });
        assert_eq!(
            bridge_request_line(&addr, secret, missing_name).await,
            format!("{expected}\n")
        );
        task.abort();
    }

    #[tokio::test]
    async fn bridge_outliving_its_session_epoch_is_refused() {
        let agent = test_agent();
        let epoch = agent.session_epoch.load(Ordering::SeqCst);
        let (addr, task) = agent
            .spawn_admin_mcp_bridge("bridge-secret".to_string(), epoch)
            .await
            .expect("bridge");

        let live = bridge_call(&addr, "bridge-secret", "inbox", json!({ "action": "peek" })).await;
        assert!(!refused(&live), "live bridge must serve: {live}");

        // reset / recycle / discard all bump the epoch; the old bridge is now stale.
        agent.session_epoch.fetch_add(1, Ordering::SeqCst);
        let stale = bridge_call(&addr, "bridge-secret", "inbox", json!({ "action": "peek" })).await;
        assert!(refused(&stale), "stale bridge must be refused: {stale}");

        // A bridge spawned for the new epoch works again.
        let new_epoch = agent.session_epoch.load(Ordering::SeqCst);
        let (addr2, task2) = agent
            .spawn_admin_mcp_bridge("bridge-secret-2".to_string(), new_epoch)
            .await
            .expect("bridge");
        let fresh = bridge_call(
            &addr2,
            "bridge-secret-2",
            "inbox",
            json!({ "action": "peek" }),
        )
        .await;
        assert!(!refused(&fresh), "{fresh}");

        task.abort();
        task2.abort();
    }
}
