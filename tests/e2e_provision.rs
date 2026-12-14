//! E2E security tests for the secret-blind `ProvisionBroker` and the Main Agent that drives it.
//!
//! The Main Agent part runs a mock ACP backend (python3) that talks to the real authenticated
//! admin MCP bridge, so every tool call takes the production `handle_admin_tool_call` path.

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::broadcast;

use mini_harness::admin::agent::{AdminAgentConfig, AdminAgentEvent, AdminToolPolicy};
use mini_harness::admin::auth::AdminPrincipal;
use mini_harness::config::BackendPreset;
use mini_harness::fleet::audit::AuditActor;
use mini_harness::fleet::proto::FleetServerConfig;
use mini_harness::fleet::server::FleetState;
use mini_harness::fleet::tokens::AdminLevel;
use mini_harness::main_agent::tools::main_tool_schemas;
use mini_harness::main_agent::{MainAgentHub, MainAgentOptions, MainEvent};
use mini_harness::provision::{
    ClaimChannel, DEFAULT_TOKEN_TTL_SECS, MAX_TOKEN_TTL_SECS, MIN_TOKEN_TTL_SECS, Origin, Profile,
    ProvisionBroker, ProvisionKind, ProvisionStatus,
};

/// The only claim channel left: an Admin bearer request.
const BEARER: ClaimChannel = ClaimChannel::AdminBearer;

fn principal(level: AdminLevel) -> AdminPrincipal {
    AdminPrincipal {
        level,
        token_id: "cli:e2e".to_string(),
        token_name: "e2e".to_string(),
    }
}

fn admin() -> AdminPrincipal {
    principal(AdminLevel::Admin)
}

fn origin(frontend: &str) -> Origin {
    Origin {
        frontend: frontend.into(),
        principal_id: "user:e2e".into(),
        level: AdminLevel::Admin,
    }
}

fn worker_kind() -> ProvisionKind {
    ProvisionKind::Worker {
        profile: Profile::Restricted,
        tags: vec!["web".into()],
    }
}

fn batch_kind(max_uses: u32) -> ProvisionKind {
    ProvisionKind::WorkerBatch {
        profile: Profile::Full,
        tags: Vec::new(),
        max_uses,
    }
}

fn actor() -> AuditActor {
    AuditActor::new("web").token("cli:admin", "e2e")
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn new_state() -> Arc<FleetState> {
    Arc::new(FleetState::new(FleetServerConfig::default(), None))
}

// -------------------------------------------------------------------------------------------
// Broker-level rules
// -------------------------------------------------------------------------------------------

#[test]
fn single_worker_ttl_is_clamped_and_remote_origin_forces_approval() {
    let state = new_state();
    let core = state.admin_core();
    let broker = ProvisionBroker::open(None).unwrap();

    let req = |ttl, frontend: &str, name: &str| {
        broker
            .request(&core, worker_kind(), name, ttl, "", origin(frontend))
            .unwrap()
    };
    assert_eq!(req(Some(1), "web", "a").ttl_secs, MIN_TOKEN_TTL_SECS);
    let default_ttl = req(None, "web", "b");
    assert_eq!(default_ttl.ttl_secs, DEFAULT_TOKEN_TTL_SECS);
    let long = req(Some(30 * 86_400), "web", "c");
    assert_eq!(long.ttl_secs, MAX_TOKEN_TTL_SECS);
    assert!(long.ttl_secs <= 3600);
    assert_eq!(long.status, ProvisionStatus::PendingHuman);
    assert!(long.token_id.is_none(), "no token exists before a claim");

    for r in [&default_ttl, &long] {
        broker
            .decide(&core, &r.id, true, Some(&r.params_hash), actor(), "web")
            .unwrap();
    }
    // Local (`web`/`http`) origin: no forced approval, exactly one use.
    let claimed = broker
        .claim(
            &core,
            &long.id,
            ClaimChannel::AdminBearer,
            &admin(),
            actor(),
            "h:1",
            true,
        )
        .unwrap();
    assert_eq!(claimed.max_uses, Some(1));
    let expires = claimed.expires_at.expect("finite expiry");
    assert!(expires <= now_unix() + 3600 + 5, "single-machine ttl <= 1h");
    let info = core
        .tokens
        .verify_activation_token(&claimed.secret)
        .unwrap();
    assert_eq!(info.remaining_uses, Some(1));
    assert_eq!(info.require_approval, None);
    assert!(!info.debug_unlimited);
    assert!(claimed.command.contains(&claimed.secret));

    // Remote origins (Telegram, ctl, main) always force a worker approval.
    for frontend in ["telegram", "ctl", "main"] {
        let r = req(None, frontend, &format!("remote-{frontend}"));
        broker
            .decide(&core, &r.id, true, Some(&r.params_hash), actor(), "web")
            .unwrap();
        let c = broker
            .claim(&core, &r.id, BEARER, &admin(), actor(), "h:1", false)
            .unwrap();
        let info = core.tokens.verify_activation_token(&c.secret).unwrap();
        assert_eq!(info.require_approval, Some(true), "{frontend}");
        assert_eq!(info.remaining_uses, Some(1));
    }
}

#[test]
fn claim_requires_admin_bearer_and_is_single_shot() {
    let state = new_state();
    let core = state.admin_core();
    let broker = ProvisionBroker::open(None).unwrap();
    let req = broker
        .request(&core, worker_kind(), "box", None, "", origin("web"))
        .unwrap();
    let claim = |ch: ClaimChannel, who: &AdminPrincipal| {
        broker
            .claim(&core, &req.id, ch, who, actor(), "h:1", true)
            .err()
            .map(|e| e.0)
    };

    assert_eq!(claim(BEARER, &admin()), Some(409), "not approved yet");
    assert_eq!(
        broker
            .decide(&core, &req.id, true, Some("tampered"), actor(), "web")
            .unwrap_err()
            .0,
        409,
        "approval binds to params_hash"
    );
    broker
        .decide(&core, &req.id, true, Some(&req.params_hash), actor(), "web")
        .unwrap();

    assert_eq!(claim(BEARER, &principal(AdminLevel::Operator)), Some(403));
    assert_eq!(claim(BEARER, &principal(AdminLevel::Viewer)), Some(403));
    assert_eq!(
        broker.get(&req.id).unwrap().status,
        ProvisionStatus::Approved
    );

    let claimed = broker
        .claim(&core, &req.id, BEARER, &admin(), actor(), "h:1", true)
        .unwrap();
    assert_eq!(claim(BEARER, &admin()), Some(409), "anti-replay");
    assert_eq!(
        broker
            .decide(&core, &req.id, false, None, actor(), "web")
            .unwrap_err()
            .0,
        409,
        "a claimed request cannot be re-decided"
    );
    assert_eq!(
        broker
            .claim(&core, "prov_404", BEARER, &admin(), actor(), "h:1", true)
            .err()
            .unwrap()
            .0,
        404
    );

    let stored = broker.get(&req.id).unwrap();
    assert_eq!(stored.status, ProvisionStatus::Claimed);
    assert_eq!(stored.token_id.as_deref(), Some(claimed.token_id.as_str()));

    // Unknown tokens never bind anything.
    broker.bind(&core, "tok_unknown", "w-x");
    assert_eq!(
        broker.get(&req.id).unwrap().status,
        ProvisionStatus::Claimed
    );

    broker.bind(&core, &claimed.token_id, "w-1");
    let stored = broker.get(&req.id).unwrap();
    assert_eq!(
        stored.status,
        ProvisionStatus::Bound {
            worker_id: "w-1".into()
        }
    );
    assert_eq!(stored.bound_workers, vec!["w-1".to_string()]);

    // Nothing the broker can list or serialize holds the secret.
    let listed = serde_json::to_string(&broker.list()).unwrap();
    assert!(!listed.contains(&claimed.secret));
}

#[test]
fn new_worker_batches_are_rejected_and_legacy_batches_fail_closed() {
    let state = new_state();
    let core = state.admin_core();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("provision.json");

    // New batch requests are refused for every origin and parameter set.
    let broker = ProvisionBroker::open(Some(path.clone())).unwrap();
    for (uses, frontend) in [(0, "web"), (2, "http"), (15, "telegram"), (50, "main")] {
        assert_eq!(
            broker
                .request(&core, batch_kind(uses), "rack", None, "", origin(frontend))
                .unwrap_err()
                .0,
            400,
            "{frontend}/{uses}"
        );
    }
    assert!(broker.list().is_empty());

    // A batch persisted before the retirement still decodes but can never be claimed.
    let req = broker
        .request(&core, worker_kind(), "legacy", None, "", origin("web"))
        .unwrap();
    broker
        .decide(&core, &req.id, true, Some(&req.params_hash), actor(), "web")
        .unwrap();
    drop(broker);
    let mut persisted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    persisted["requests"][0]["kind"] =
        json!({ "kind": "worker_batch", "profile": "full", "tags": [], "max_uses": 15 });
    fs::write(&path, serde_json::to_vec(&persisted).unwrap()).unwrap();

    let broker = ProvisionBroker::open(Some(path)).unwrap();
    let stored = broker.get(&req.id).unwrap();
    assert!(matches!(stored.kind, ProvisionKind::WorkerBatch { .. }));
    assert_eq!(stored.status, ProvisionStatus::Approved);
    for who in [admin(), principal(AdminLevel::Operator)] {
        assert_eq!(
            broker
                .claim(&core, &req.id, BEARER, &who, actor(), "h:1", true)
                .err()
                .unwrap()
                .0,
            403
        );
    }
    assert!(
        core.list_tokens().is_empty(),
        "a retired batch must never mint a credential"
    );
    assert_eq!(
        broker.get(&req.id).unwrap().status,
        ProvisionStatus::Approved
    );

    // It can still be withdrawn.
    broker.cancel(&core, &req.id, actor()).unwrap();
    assert_eq!(
        broker.get(&req.id).unwrap().status,
        ProvisionStatus::Cancelled
    );
}

#[test]
fn approved_request_expires_and_cannot_be_claimed() {
    let state = new_state();
    let core = state.admin_core();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("provision.json");
    let req = {
        let broker = ProvisionBroker::open(Some(path.clone())).unwrap();
        let req = broker
            .request(&core, worker_kind(), "late", None, "", origin("web"))
            .unwrap();
        broker
            .decide(&core, &req.id, true, Some(&req.params_hash), actor(), "web")
            .unwrap();
        req
    };
    let mut persisted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    persisted["requests"][0]["expires_at"] = json!(1);
    fs::write(&path, serde_json::to_vec(&persisted).unwrap()).unwrap();

    let broker = ProvisionBroker::open(Some(path.clone())).unwrap();
    assert_eq!(
        broker.get(&req.id).unwrap().status,
        ProvisionStatus::Expired
    );
    assert_eq!(
        broker
            .claim(&core, &req.id, BEARER, &admin(), actor(), "h:1", true)
            .err()
            .unwrap()
            .0,
        409
    );
    assert!(core.list_tokens().iter().all(|t| !t.name.contains(&req.id)));

    // A fresh request claimed through the persisted broker never writes the secret to disk.
    let fresh = broker
        .request(&core, worker_kind(), "ok", None, "", origin("web"))
        .unwrap();
    broker
        .decide(&core, &fresh.id, true, None, actor(), "web")
        .unwrap();
    let claimed = broker
        .claim(&core, &fresh.id, BEARER, &admin(), actor(), "h:1", true)
        .unwrap();
    let on_disk = fs::read_to_string(&path).unwrap();
    assert!(!on_disk.contains(&claimed.secret));
}

#[test]
fn main_policy_is_token_read_only() {
    let policy = AdminToolPolicy::main();
    assert!(policy.main_tools);
    assert!(!policy.seed_autoapprove_setting);
    let tokens = main_tool_schemas()
        .into_iter()
        .find(|s| s["name"] == "admin_tokens")
        .expect("admin_tokens schema");
    assert_eq!(
        tokens["inputSchema"]["properties"]["action"]["enum"],
        json!(["list"])
    );
    // No agent profile exposes token creation or rotation any more.
    for profile in [AdminToolPolicy::default(), AdminToolPolicy::telegram()] {
        assert!(!profile.main_tools);
    }
    let admin_tokens = mini_harness::admin::tools::admin_tool_schemas()
        .into_iter()
        .find(|s| s["name"] == "admin_tokens")
        .expect("admin_tokens schema");
    assert_eq!(
        admin_tokens["inputSchema"]["properties"]["action"]["enum"],
        json!(["list", "freeze", "unfreeze", "revoke"])
    );
    let provision = main_tool_schemas()
        .into_iter()
        .find(|s| s["name"] == "provision")
        .expect("provision schema");
    assert_eq!(
        provision["inputSchema"]["properties"]["kind"]["enum"],
        json!(["worker", "reactivate"]),
        "worker_batch is retired"
    );
    assert_eq!(
        provision["inputSchema"]["additionalProperties"],
        json!(false)
    );
    assert!(
        provision["inputSchema"]["properties"]
            .get("origin")
            .is_none(),
        "origin is attached by the server, never a model argument"
    );
}

// -------------------------------------------------------------------------------------------
// Main Agent through the real MCP bridge
// -------------------------------------------------------------------------------------------

const MOCK_MAIN_ACP: &str = r##"
import json
import os
import socket
import sys

SECRET_ENV = "MINI_HARNESS_ADMIN_BRIDGE_SECRET"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv_line():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)

mcp_servers = []
session_id = "sess_main_mock"

def bridge():
    srv = mcp_servers[0]
    addr = srv["args"][2]
    secret = ""
    for e in srv.get("env") or []:
        if e.get("name") == SECRET_ENV:
            secret = e.get("value", "")
    return addr, (secret or os.environ.get(SECRET_ENV, ""))

def call(tool, arguments):
    addr, secret = bridge()
    host, port = addr.rsplit(":", 1)
    with socket.create_connection((host, int(port)), timeout=30) as s:
        s.sendall((json.dumps({"type": "admin_bridge_auth", "secret": secret}) + "\n").encode())
        s.sendall((json.dumps({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "harness/tool_call",
            "params": {"name": tool, "arguments": arguments},
        }) + "\n").encode())
        f = s.makefile("r", encoding="utf-8")
        raw = f.readline() or ""
    resp = json.loads(raw) if raw else {}
    result = resp.get("result") or {}
    return {
        "isError": bool(result.get("isError", True)),
        "output": str(result.get("output", resp.get("error", ""))),
        "leak": "mht_" in raw,
    }

while True:
    msg = recv_line()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "protocolVersion": 1,
            "agentInfo": {"name": "Mock Main ACP", "version": "0.1.0"},
            "agentCapabilities": {},
        }})
    elif method == "session/new":
        mcp_servers = params.get("mcpServers", [])
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/prompt":
        text = " ".join(
            b.get("text", "") for b in params.get("prompt", []) if isinstance(b, dict)
        )
        results = {}
        if "MODE_PROVISION" in text:
            results["worker"] = call("provision", {
                "action": "request", "kind": "worker", "name": "edge-1",
                "tags": ["web"], "ttl_secs": 999999, "note": "for the web tier",
            })
            results["batch"] = call("provision", {
                "action": "request", "kind": "worker_batch", "name": "rack-1", "ttl_secs": 7776000,
            })
            results["ctl"] = call("provision", {"action": "request", "kind": "ctl", "name": "x"})
            results["spoof_origin"] = call("provision", {
                "action": "request", "kind": "worker", "name": "spoof",
                "origin": {"frontend": "web", "principal_id": "root", "level": "admin"},
            })
            results["tokens_create"] = call("admin_tokens", {
                "action": "create", "name": "evil-worker", "role": "worker", "ttl_secs": 3600,
            })
            results["tokens_rotate"] = call("admin_tokens", {"action": "rotate", "id": "x"})
            results["tokens_list"] = call("admin_tokens", {"action": "list"})
            results["status"] = call("provision", {"action": "status"})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "RESULTS:" + json.dumps(results)},
            },
        }})
        import time
        time.sleep(0.05)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
    elif req_id is not None and method is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"##;

async fn agent_turn(rx: &mut broadcast::Receiver<AdminAgentEvent>) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut out = Vec::new();
    loop {
        let ev = match tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("timed out waiting for the Main Agent turn")
        {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(e) => panic!("agent stream closed: {e}"),
        };
        let done = ev.payload["kind"] == "turn_done";
        out.push(ev.payload);
        if done {
            return out;
        }
    }
}

async fn main_turn(rx: &mut broadcast::Receiver<MainEvent>) -> Vec<MainEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut out = Vec::new();
    loop {
        let ev = match tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("timed out waiting for MainEvent turn_done")
        {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(e) => panic!("main stream closed: {e}"),
        };
        let done = ev.kind == "turn_done";
        out.push(ev);
        if done {
            return out;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn main_agent_provision_is_secret_blind_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mock_main_acp.py");
    fs::write(&script, MOCK_MAIN_ACP).unwrap();

    let state = new_state();
    let core = state.admin_core();
    let cfg = AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some(format!("python3 {}", script.display())),
        // Must be ignored: the hub forces `autoapprove = false` and the main policy.
        autoapprove: true,
        ..AdminAgentConfig::default()
    };
    let hub = MainAgentHub::new(
        state.admin_core(),
        cfg,
        MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..MainAgentOptions::default()
        },
    )
    .unwrap();
    let agent = Arc::clone(hub.agent());
    assert_eq!(agent.admin_events_receiver_count(), 0, "at construction");

    let (_, mut views) = hub.subscribe(None);
    let (_, mut agent_rx) = agent.subscribe(None);
    assert_eq!(
        agent.admin_events_receiver_count(),
        0,
        "after subscribing views"
    );

    hub.prompt("MODE_PROVISION add two machines", admin(), "telegram")
        .await
        .unwrap();
    assert_eq!(agent.admin_events_receiver_count(), 0, "during the turn");

    let payloads = agent_turn(&mut agent_rx).await;
    let main_events = main_turn(&mut views).await;
    assert_eq!(agent.admin_events_receiver_count(), 0, "after the turn");
    assert!(
        payloads
            .iter()
            .any(|p| p["kind"] == "turn_done" && p["ok"] == true),
        "turn failed: {payloads:?}"
    );

    let text: String = payloads
        .iter()
        .filter(|p| p["kind"] == "agent")
        .filter_map(|p| p["text"].as_str())
        .collect();
    let (_, raw) = text
        .split_once("RESULTS:")
        .unwrap_or_else(|| panic!("no results in {payloads:?}"));
    let results: Value = serde_json::from_str(raw.trim()).expect("results json");
    let r = |k: &str| results[k].clone();
    for (name, res) in results.as_object().expect("results object") {
        assert_eq!(res["leak"], false, "{name} leaked a token secret: {res}");
    }

    // provision: requests succeed and return only ids and statuses.
    for k in ["worker", "status"] {
        assert_eq!(r(k)["isError"], false, "{k}: {}", r(k));
    }
    let worker: Value = serde_json::from_str(r("worker")["output"].as_str().unwrap()).unwrap();
    assert_eq!(worker["status"]["state"], "pending_human");
    assert!(worker["token_id"].is_null());
    assert!(worker.get("secret").is_none());
    assert_eq!(r("batch")["isError"], true, "worker batches are retired");
    assert!(
        r("batch")["output"]
            .as_str()
            .unwrap()
            .contains("worker batches are retired"),
        "{}",
        r("batch")
    );
    assert_eq!(r("ctl")["isError"], true, "ctl tokens are human-only");
    assert_eq!(
        r("spoof_origin")["isError"],
        true,
        "origin is never a model argument"
    );

    // admin_tokens: list only.
    assert_eq!(r("tokens_create")["isError"], true);
    assert!(
        r("tokens_create")["output"]
            .as_str()
            .unwrap()
            .contains("only list tokens"),
        "{}",
        r("tokens_create")
    );
    assert_eq!(r("tokens_rotate")["isError"], true);
    assert_eq!(r("tokens_list")["isError"], false);
    assert!(core.list_tokens().iter().all(|t| t.name != "evil-worker"));

    // The broker holds the requests, attributed to the Telegram frontend by the server.
    let broker = &core.fleet.provision;
    let requests = broker.list();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests.iter().all(|q| q.origin.frontend == "telegram"));
    assert!(requests.iter().all(|q| q.origin.principal_id == "cli:e2e"));
    let worker_req = requests
        .iter()
        .find(|q| matches!(q.kind, ProvisionKind::Worker { .. }))
        .unwrap()
        .clone();
    assert_eq!(worker_req.ttl_secs, MAX_TOKEN_TTL_SECS);

    // Humans approve and claim; the Main Agent never sees the result.
    broker
        .decide(
            &core,
            &worker_req.id,
            true,
            Some(&worker_req.params_hash),
            actor(),
            "web",
        )
        .unwrap();
    let worker_claim = broker
        .claim(
            &core,
            &worker_req.id,
            ClaimChannel::AdminBearer,
            &admin(),
            actor(),
            "h:1",
            true,
        )
        .unwrap();
    assert_eq!(worker_claim.max_uses, Some(1));
    assert!(worker_claim.expires_at.unwrap() <= now_unix() + 3600 + 5);
    let info = core
        .tokens
        .verify_activation_token(&worker_claim.secret)
        .unwrap();
    assert_eq!(
        info.require_approval,
        Some(true),
        "telegram origin forces approval"
    );

    assert_eq!(
        broker
            .claim(
                &core,
                &worker_req.id,
                BEARER,
                &admin(),
                actor(),
                "h:1",
                true
            )
            .err()
            .unwrap()
            .0,
        409,
        "anti-replay"
    );

    broker.bind(&core, &worker_claim.token_id, "w-edge-1");
    assert_eq!(
        broker.get(&worker_req.id).unwrap().status,
        ProvisionStatus::Bound {
            worker_id: "w-edge-1".into()
        }
    );

    // Give the fleet-event forwarder a moment, then audit the whole MainEvent history.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let backlog = loop {
        let (backlog, _) = hub.subscribe(None);
        let cards = backlog
            .iter()
            .filter(|e| e.kind == "provision_card")
            .count();
        if cards >= 1 || tokio::time::Instant::now() >= deadline {
            break backlog;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        backlog
            .iter()
            .filter(|e| e.kind == "provision_card")
            .count()
            >= 1,
        "provision cards were published"
    );
    let everything = serde_json::to_string(&json!({
        "backlog": backlog,
        "turn": main_events,
        "agent": payloads,
    }))
    .unwrap();
    for secret in [&worker_claim.secret] {
        assert!(
            !everything.contains(secret.as_str()),
            "secret reached a view"
        );
    }
    assert!(
        !everything.contains("mht_"),
        "token material reached a view"
    );
    assert_eq!(agent.admin_events_receiver_count(), 0, "at the end");

    let _ = agent.reset().await;
}
