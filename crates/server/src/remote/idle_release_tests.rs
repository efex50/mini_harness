//! C16 end to end: a real server, a scripted ACP agent and a raw `connect` client.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

use super::{ServerConfig, serve_with_listener};
use crate::config::BackendPreset;
use crate::fleet::proto::FleetServerConfig;
use crate::fleet::server::FleetState;

const MOCK: &str = r#"
import json, os, sys
load = sys.argv[1] == "load"
def send(m):
    sys.stdout.write(json.dumps(m) + "\n")
    sys.stdout.flush()
loaded = []
for line in sys.stdin:
    req = json.loads(line)
    method, rid, params = req.get("method"), req.get("id"), req.get("params") or {}
    ok = lambda result: send({"jsonrpc": "2.0", "id": rid, "result": result})
    def chunk(sid, text):
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid,
              "update": {"sessionUpdate": "agent_message_chunk",
                         "content": {"type": "text", "text": text}}}})
    if method == "initialize":
        ok({"protocolVersion": 1, "agentCapabilities": {"loadSession": load}})
    elif method == "session/new":
        ok({"sessionId": "s-%d" % os.getpid()})
    elif method == "session/load":
        chunk(params["sessionId"], "replayed history")
        loaded.append(params["sessionId"])
        ok({})
    elif method == "session/prompt":
        sid = params["sessionId"]
        text = "".join(b["text"] for b in params["prompt"])
        chunk(sid, json.dumps({"pid": os.getpid(), "sid": sid, "loaded": loaded, "text": text}))
        ok({"stopReason": "end_turn"})
"#;

struct Server {
    addr: std::net::SocketAddr,
    state: Arc<FleetState>,
    _dir: tempfile::TempDir,
}

async fn start(mode: &str, idle_release: Duration) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mock.py");
    std::fs::write(&script, MOCK).unwrap();
    let fleet = FleetServerConfig {
        max_acp: 1,
        ..FleetServerConfig::default()
    };
    let state = Arc::new(FleetState::new(fleet.clone(), None));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = ServerConfig {
        listen: addr.to_string(),
        token: None,
        default_backend: BackendPreset::Custom,
        custom_cmd: Some(format!("python3 -I {} {mode}", script.display())),
        allow_agent_tools: false,
        fleet,
        tls: None,
        idle_release,
        remote_use_accounts: true,
        remote_allow_account_pin: true,
        ..Default::default()
    };
    tokio::spawn(serve_with_listener(listener, cfg, Arc::clone(&state)));
    Server {
        addr,
        state,
        _dir: dir,
    }
}

impl Server {
    fn slot_free(&self) -> bool {
        self.state.try_acquire_acp_slot().is_some()
    }

    async fn wait_slot_free(&self) {
        for _ in 0..300 {
            if self.slot_free() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("slot was never released");
    }
}

struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Client {
    async fn connect(server: &Server) -> Self {
        let (reader, writer) = TcpStream::connect(server.addr).await.unwrap().into_split();
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
        };
        client.send(&json!({"type": "hello", "token": null})).await;
        assert_eq!(client.recv().await["ok"], true);
        client
    }

    async fn send(&mut self, msg: &Value) {
        let line = format!("{msg}\n");
        self.writer.write_all(line.as_bytes()).await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
            .await
            .expect("server reply")
            .unwrap()
            .expect("connection open");
        serde_json::from_str(&line).unwrap()
    }

    /// Returns the response plus the notifications that preceded it.
    async fn call(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let mut notes = Vec::new();
        loop {
            let msg = self.recv().await;
            if msg["id"] == id {
                assert!(msg.get("error").is_none(), "{msg}");
                return (msg["result"].clone(), notes);
            }
            notes.push(msg);
        }
    }

    async fn open(&mut self) -> String {
        self.call("initialize", json!({})).await;
        let (res, _) = self.call("session/new", json!({})).await;
        res["sessionId"].as_str().unwrap().to_string()
    }

    /// The mock's report for one prompt; asserts the client only ever sees its own sid.
    async fn prompt(&mut self, sid: &str, text: &str) -> Value {
        let params = json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]});
        let (_, notes) = self.call("session/prompt", params).await;
        assert_eq!(notes.len(), 1, "restore replay must not leak: {notes:?}");
        assert_eq!(notes[0]["params"]["sessionId"], sid);
        let report = notes[0]["params"]["update"]["content"]["text"].as_str();
        serde_json::from_str(report.unwrap()).unwrap()
    }
}

#[tokio::test]
async fn slot_is_lazy_released_when_idle_and_restored_with_session_load() {
    let server = start("load", Duration::from_millis(200)).await;
    let mut a = Client::connect(&server).await;
    assert!(server.slot_free(), "no slot before the first request");
    a.call("ping", json!({})).await;
    assert!(server.slot_free(), "heartbeats take no slot");

    let sid = a.open().await;
    assert!(!server.slot_free());
    let first = a.prompt(&sid, "one").await;
    server.wait_slot_free().await;

    // The only slot can now serve another client.
    let mut b = Client::connect(&server).await;
    let other = b.open().await;
    b.prompt(&other, "b").await;
    server.wait_slot_free().await;

    let second = a.prompt(&sid, "two").await;
    assert_ne!(first["pid"], second["pid"]);
    assert_eq!(second["loaded"], json!([sid]));
    assert_eq!(second["text"], "two");
}

#[tokio::test]
async fn without_load_support_a_fresh_session_gets_the_history() {
    let server = start("noload", Duration::from_millis(200)).await;
    let mut a = Client::connect(&server).await;
    let sid = a.open().await;
    a.prompt(&sid, "remember-me").await;
    server.wait_slot_free().await;

    let second = a.prompt(&sid, "next").await;
    assert_ne!(
        second["sid"],
        sid.as_str(),
        "mapped to a new backend session"
    );
    let text = second["text"].as_str().unwrap();
    assert!(
        text.starts_with("[Previous Conversation History]"),
        "{text}"
    );
    assert!(text.contains("remember-me") && text.ends_with("next"));
}

#[tokio::test]
async fn zero_idle_release_keeps_the_slot() {
    let server = start("load", Duration::ZERO).await;
    let mut a = Client::connect(&server).await;
    a.open().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!server.slot_free());
    drop(a);
    server.wait_slot_free().await;
}
