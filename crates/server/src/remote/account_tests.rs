//! End-to-end tests for server role resolution, account routing, leases, audit & redaction.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harness_agent::accounts::{
    self, AccountBackend, AccountStore, AccountStrategy, AffinityHint, affinity_key,
    affinity_live_count, in_flight_count, usage_report,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

use super::{ServerConfig, resolve_neutral_dir, serve_with_listener_and_accounts};
use crate::config::BackendPreset;
use crate::fleet::audit::{AuditOutcome, AuditQuery};
use crate::fleet::proto::FleetServerConfig;
use crate::fleet::server::FleetState;
use crate::settings::HarnessSettings;

const MOCK: &str = r#"
import json, os, sys

def send(m):
    sys.stdout.write(json.dumps(m) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    req = json.loads(line)
    method, rid, params = req.get("method"), req.get("id"), req.get("params") or {}
    ok = lambda result: send({"jsonrpc": "2.0", "id": rid, "result": result})
    def chunk(sid, text):
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text},
                },
            },
        })
    if method == "initialize":
        marker = os.environ.get("TEST_POISON_RESTORE_MARKER")
        if marker and os.path.exists(marker):
            send({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {
                    "code": -32000,
                    "message": "HTTP 429 rate limit exceeded. Retry-After: 604800",
                },
            })
        else:
            ok({"protocolVersion": 1, "agentCapabilities": {"loadSession": False}})
    elif method == "session/new":
        ok({"sessionId": "s-%d" % os.getpid()})
    elif method == "session/set_model":
        send({
            "jsonrpc": "2.0",
            "id": rid,
            "error": {
                "code": -32000,
                "message": "HTTP 429 rate limit exceeded. Retry-After: 604800",
            },
        })
    elif method == "session/prompt":
        sid = params["sessionId"]
        text = "".join(b.get("text", "") for b in params.get("prompt", []))
        if "trigger-429-7d" in text:
            send({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {
                    "code": -32000,
                    "message": "HTTP 429 rate limit exceeded. Retry-After: 604800",
                },
            })
        elif "trigger-429" in text:
            send({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {
                    "code": -32000,
                    "message": "HTTP 429 rate limit exceeded. Retry-After: 3600",
                },
            })
        elif "trigger-proto:" in text:
            code = int(text.split("trigger-proto:", 1)[1].strip())
            send({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {
                    "code": code,
                    "message": "HTTP 429 rate limit exceeded. Retry-After: 604800",
                },
            })
        elif "in-band-with-usage" in text:
            chunk(sid, "\u26a0 Individual quota reached for gemini-4-neon. Resets in 7d.")
            ok({
                "stopReason": "end_turn",
                "usage": {"inputTokens": 4, "outputTokens": 2},
            })
        elif "in-band-7d" in text:
            chunk(sid, "\u26a0 Individual quota reached for gemini-4-neon. Resets in 7d.")
            ok({"stopReason": "end_turn"})
        elif "in-band-quota" in text:
            chunk(sid, "\u26a0 Individual quota reached for gemini-4-neon. Resets in 1h.")
            ok({"stopReason": "end_turn"})
        elif "spoof-account" in text:
            send({
                "jsonrpc": "2.0",
                "method": "harness/account",
                "params": {"account": "spoofed-acc", "backend": "claude"},
            })
            chunk(sid, json.dumps({"spoofed": True}))
            ok({"stopReason": "end_turn"})
        elif "leak-error" in text:
            cfg_dir = os.environ.get("CLAUDE_CONFIG_DIR") or ""
            send({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {
                    "code": -32000,
                    "message": "failed dir=" + cfg_dir + " sk=sk-ant-api03-supersecretkeyvalue1234567890",
                    "data": {
                        "bearer": "Bearer mht_tk_1234_a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4",
                        "nested": [cfg_dir],
                    },
                },
            })
        else:
            accounts_root = os.environ.get("TEST_ACCOUNTS_ROOT")
            accounts_entries = (
                sorted(os.listdir(accounts_root))
                if accounts_root and os.path.isdir(accounts_root)
                else None
            )
            report = {
                "pid": os.getpid(),
                "sid": sid,
                "text": text,
                "mh_account": os.environ.get("MH_ACCOUNT"),
                "claude_config_dir": os.environ.get("CLAUDE_CONFIG_DIR"),
                "anthropic_api_key": os.environ.get("ANTHROPIC_API_KEY"),
                "gemini_api_key": os.environ.get("GEMINI_API_KEY"),
                "accounts_dir_entries": accounts_entries,
            }
            chunk(sid, json.dumps(report))
            ok({
                "stopReason": "end_turn",
                "usage": {"inputTokens": 10, "outputTokens": 5},
            })
"#;

struct EnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    async fn enter(vars: &[(&'static str, Option<&str>)]) -> Self {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let lock = LOCK.lock().await;
        let mut saved = Vec::with_capacity(vars.len());
        for &(key, val) in vars {
            saved.push((key, std::env::var_os(key)));
            // SAFETY: serialized via LOCK across env-mutating tests and restored on Drop.
            unsafe {
                match val {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
        Self { _lock: lock, saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, prev) in self.saved.iter().rev() {
            // SAFETY: serialized via LOCK and restores original values on exit/panic.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

struct ServerOpts {
    default_backend: BackendPreset,
    custom_cmd: Option<String>,
    idle_release: Duration,
    remote_use_accounts: bool,
    remote_allow_account_pin: bool,
    max_acp: usize,
    settings: HarnessSettings,
}

impl Default for ServerOpts {
    fn default() -> Self {
        Self {
            default_backend: BackendPreset::Claude,
            custom_cmd: None,
            idle_release: Duration::ZERO,
            remote_use_accounts: true,
            remote_allow_account_pin: true,
            max_acp: 1,
            settings: HarnessSettings::default(),
        }
    }
}

struct Server {
    addr: std::net::SocketAddr,
    state: Arc<FleetState>,
    _dir: tempfile::TempDir,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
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

fn write_mock(dir: &Path) -> String {
    let script = dir.join("mock.py");
    std::fs::write(&script, MOCK).unwrap();
    format!("python3 -I {}", script.display())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn add_account(store: &AccountStore, name: &str, backend: AccountBackend, enabled: bool) {
    store.add(name, backend, BTreeSet::new()).unwrap();
    if enabled {
        store.set_enabled(name, true).unwrap();
    }
}

async fn start_server(
    dir: tempfile::TempDir,
    store: Option<AccountStore>,
    opts: ServerOpts,
) -> Server {
    let fleet = FleetServerConfig {
        max_acp: opts.max_acp,
        ..FleetServerConfig::default()
    };
    let state = Arc::new(FleetState::new(fleet.clone(), None));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = ServerConfig {
        listen: addr.to_string(),
        token: None,
        default_backend: opts.default_backend,
        custom_cmd: opts.custom_cmd,
        allow_agent_tools: false,
        fleet,
        tls: None,
        idle_release: opts.idle_release,
        remote_use_accounts: opts.remote_use_accounts,
        remote_allow_account_pin: opts.remote_allow_account_pin,
        ..Default::default()
    };
    let task = tokio::spawn(serve_with_listener_and_accounts(
        listener,
        cfg,
        Arc::clone(&state),
        store,
        Some(opts.settings),
    ));
    Server {
        addr,
        state,
        _dir: dir,
        task,
    }
}

struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Client {
    async fn handshake(server: &Server, hello: &Value) -> (Self, Value) {
        let (reader, writer) = TcpStream::connect(server.addr).await.unwrap().into_split();
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
        };
        client.send(hello).await;
        let welcome = client.recv().await;
        (client, welcome)
    }

    async fn connect(server: &Server, hello: &Value) -> (Self, Value) {
        let (client, welcome) = Self::handshake(server, hello).await;
        assert_eq!(welcome["ok"], true, "{welcome}");
        (client, welcome)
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

    async fn call_raw(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.send(&req).await;
        let mut notes = Vec::new();
        loop {
            let msg = self.recv().await;
            if msg["id"] == id {
                return (msg, notes);
            }
            notes.push(msg);
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let (msg, notes) = self.call_raw(method, params).await;
        assert!(msg.get("error").is_none(), "{msg}");
        (msg["result"].clone(), notes)
    }

    async fn open(&mut self) -> (String, Option<Value>) {
        let (_, init_notes) = self.call("initialize", json!({})).await;
        let account_notif = init_notes
            .into_iter()
            .find(|n| n.get("method").and_then(Value::as_str) == Some("harness/account"));
        let (res, _) = self.call("session/new", json!({})).await;
        (
            res["sessionId"].as_str().unwrap().to_string(),
            account_notif,
        )
    }

    async fn prompt_report(&mut self, sid: &str, text: &str) -> (Value, Option<Value>) {
        let params = json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": text }] });
        let (_, notes) = self.call("session/prompt", params).await;
        let mut account_notif = None;
        let mut chunk_report = None;
        for note in notes {
            match note.get("method").and_then(Value::as_str) {
                Some("harness/account") => account_notif = Some(note),
                Some("session/update") => {
                    assert_eq!(note["params"]["sessionId"], sid);
                    let raw = note["params"]["update"]["content"]["text"]
                        .as_str()
                        .unwrap();
                    chunk_report = Some(serde_json::from_str(raw).unwrap());
                }
                _ => {}
            }
        }
        (chunk_report.expect("prompt chunk"), account_notif)
    }
}

#[tokio::test]
async fn role_resolution_on_server_and_health_rerouting() {
    let dir = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(dir.path());
    let store = AccountStore::open(dir.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);
    add_account(&store, "acc-b", AccountBackend::Claude, true);
    add_account(&store, "agy-disabled", AccountBackend::Agy, false);

    let _env = EnvGuard::enter(&[("CLAUDE_ACP_CMD", Some(mock_cmd.as_str()))]).await;

    let settings = HarnessSettings {
        subagent_default_backend: Some("claude".into()),
        ..HarnessSettings::default()
    };
    let server = start_server(
        dir,
        Some(store.clone()),
        ServerOpts {
            default_backend: BackendPreset::Agy,
            settings,
            ..ServerOpts::default()
        },
    )
    .await;

    let (mut client, welcome) = Client::connect(
        &server,
        &json!({ "type": "hello", "token": null, "role": "coder", "cwd": "/repo/role" }),
    )
    .await;
    assert_eq!(welcome["backend"], "claude");
    assert_eq!(welcome["model"], "sonnet");
    assert_eq!(welcome["reasoning"], "high");
    assert_eq!(welcome["role"], "coder");
    assert_eq!(welcome["role_fallback"], "coder");
    assert!(welcome.get("account").is_none());
    assert!(server.slot_free(), "C16: hello must not acquire a slot");
    assert_eq!(in_flight_count(&store, "acc-a"), 0);
    assert_eq!(in_flight_count(&store, "acc-b"), 0);

    let (sid, account_notif) = client.open().await;
    let notif = account_notif.expect("harness/account notification");
    let chosen = notif["params"]["account"].as_str().unwrap().to_string();
    assert!(chosen == "acc-a" || chosen == "acc-b", "{chosen}");
    assert_eq!(notif["params"]["backend"], "claude");

    let (report, _) = client.prompt_report(&sid, "role-check").await;
    assert_eq!(report["mh_account"], chosen);
    assert_eq!(
        report["claude_config_dir"],
        store.home(&chosen).to_string_lossy().as_ref()
    );
    drop(client);
    server.wait_slot_free().await;
    drop(server);

    // When preferred `agy` is missing or has all accounts disabled, health probe reroutes to `claude`.
    let dir2 = tempfile::tempdir().unwrap();
    let mock_cmd2 = write_mock(dir2.path());
    let store2 = AccountStore::open(dir2.path().join("accounts"));
    add_account(&store2, "acc-a", AccountBackend::Claude, true);
    add_account(&store2, "agy-disabled", AccountBackend::Agy, false);
    drop(_env);
    let _env2 = EnvGuard::enter(&[("CLAUDE_ACP_CMD", Some(mock_cmd2.as_str()))]).await;

    let settings2 = HarnessSettings {
        subagent_default_backend: Some("agy".into()),
        ..HarnessSettings::default()
    };
    let server2 = start_server(
        dir2,
        Some(store2),
        ServerOpts {
            default_backend: BackendPreset::Agy,
            settings: settings2,
            ..ServerOpts::default()
        },
    )
    .await;
    let (mut client2, welcome2) = Client::connect(
        &server2,
        &json!({ "type": "hello", "token": null, "role": "coder" }),
    )
    .await;
    assert_eq!(welcome2["backend"], "claude");
    assert_eq!(welcome2["role"], "coder");
    assert_eq!(welcome2["role_fallback"], "coder");
    let note2 = welcome2["role_note"].as_str().unwrap();
    assert!(note2.contains("claude"), "{welcome2}");
    let (sid2, notif2) = client2.open().await;
    assert_eq!(notif2.unwrap()["params"]["account"], "acc-a");
    let (report2, _) = client2.prompt_report(&sid2, "rerouted").await;
    assert_eq!(report2["mh_account"], "acc-a");
    drop(client2);
    server2.wait_slot_free().await;
}

#[tokio::test]
async fn pinned_account_sets_config_dir_and_scrubs_host_api_key() {
    let dir = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(dir.path());
    let store = AccountStore::open(dir.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);
    add_account(&store, "acc-b", AccountBackend::Claude, true);

    let _env = EnvGuard::enter(&[
        ("CLAUDE_ACP_CMD", Some(mock_cmd.as_str())),
        ("ANTHROPIC_API_KEY", Some("sk-ant-leaked-secret")),
    ])
    .await;

    let server = start_server(dir, Some(store.clone()), ServerOpts::default()).await;
    let (mut client, welcome) = Client::connect(
        &server,
        &json!({
            "type": "hello",
            "token": null,
            "backend": "claude",
            "account": "acc-b",
        }),
    )
    .await;
    assert_eq!(welcome["backend"], "claude");
    assert_eq!(welcome["account"], "acc-b");

    let (sid, notif) = client.open().await;
    let notif = notif.expect("harness/account");
    assert_eq!(notif["params"]["account"], "acc-b");
    assert_eq!(notif["params"]["backend"], "claude");

    let (report, _) = client.prompt_report(&sid, "pin-check").await;
    assert_eq!(report["mh_account"], "acc-b");
    assert_eq!(
        report["claude_config_dir"],
        store.home("acc-b").to_string_lossy().as_ref()
    );
    assert!(report["anthropic_api_key"].is_null(), "{report}");

    drop(client);
    server.wait_slot_free().await;
}

#[tokio::test]
async fn pinning_policy_rejects_bad_pins_and_audits_denial() {
    let dir = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(dir.path());
    let store = AccountStore::open(dir.path().join("accounts"));
    add_account(&store, "acc-claude", AccountBackend::Claude, true);
    add_account(&store, "acc-disabled", AccountBackend::Claude, false);
    add_account(&store, "acc-agy", AccountBackend::Agy, true);
    let store_root = store.root().to_string_lossy().into_owned();

    let _env = EnvGuard::enter(&[("CLAUDE_ACP_CMD", Some(mock_cmd.as_str()))]).await;

    let server = start_server(dir, Some(store.clone()), ServerOpts::default()).await;
    for bad in ["unknown-acc", "acc-disabled", "acc-agy", "../escape"] {
        let (_client, welcome) = Client::handshake(
            &server,
            &json!({
                "type": "hello",
                "token": null,
                "backend": "claude",
                "account": bad,
            }),
        )
        .await;
        assert_eq!(welcome["ok"], false, "expected rejection for {bad}");
        let err = welcome["error"].as_str().unwrap();
        assert!(!err.contains(&store_root), "leaked store path: {err}");
        assert!(!err.contains("/accounts"), "leaked accounts path: {err}");
        assert!(!err.contains("acc-claude"), "leaked sibling name: {err}");
    }
    let denied = server.state.audit.recent(&AuditQuery {
        action_prefix: Some("remote.account.pin".into()),
        outcome: Some(AuditOutcome::Denied),
        limit: 20,
        ..Default::default()
    });
    assert_eq!(denied.len(), 4, "{denied:?}");
    drop(server);

    // Operator policy disabling account pinning rejects valid accounts too.
    let dir2 = tempfile::tempdir().unwrap();
    let server2 = start_server(
        dir2,
        Some(store),
        ServerOpts {
            remote_allow_account_pin: false,
            ..ServerOpts::default()
        },
    )
    .await;
    let (_client2, welcome2) = Client::handshake(
        &server2,
        &json!({
            "type": "hello",
            "token": null,
            "backend": "claude",
            "account": "acc-claude",
        }),
    )
    .await;
    assert_eq!(welcome2["ok"], false, "{welcome2}");
    let denied2 = server2.state.audit.recent(&AuditQuery {
        action_prefix: Some("remote.account.pin".into()),
        outcome: Some(AuditOutcome::Denied),
        limit: 10,
        ..Default::default()
    });
    assert_eq!(denied2.len(), 1, "{denied2:?}");
    assert_eq!(denied2[0].target.as_deref(), Some("acc-claude"));
}

#[tokio::test]
async fn audit_trail_logs_account_select_without_paths_or_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(dir.path());
    let store = AccountStore::open(dir.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);
    let store_root = store.root().to_string_lossy().into_owned();

    let _env = EnvGuard::enter(&[
        ("CLAUDE_ACP_CMD", Some(mock_cmd.as_str())),
        ("ANTHROPIC_API_KEY", Some("sk-ant-never-audit-this")),
    ])
    .await;

    let settings = HarnessSettings {
        subagent_default_backend: Some("claude".into()),
        ..HarnessSettings::default()
    };
    let server = start_server(
        dir,
        Some(store),
        ServerOpts {
            settings,
            ..ServerOpts::default()
        },
    )
    .await;

    let (mut client, _) = Client::connect(
        &server,
        &json!({ "type": "hello", "token": null, "role": "coder" }),
    )
    .await;
    let (sid, _) = client.open().await;
    client.prompt_report(&sid, "audit-turn").await;

    let records = server.state.audit.recent(&AuditQuery {
        action_prefix: Some("remote.account.select".into()),
        limit: 10,
        ..Default::default()
    });
    assert_eq!(records.len(), 1, "{records:?}");
    let rec = &records[0];
    assert_eq!(rec.action, "remote.account.select");
    assert_eq!(rec.outcome, AuditOutcome::Ok);
    assert_eq!(rec.target.as_deref(), Some("acc-a"));
    assert_eq!(
        rec.detail,
        json!({
            "account": "acc-a",
            "backend": "claude",
            "role": "coder",
            "pinned": false,
        })
    );
    let encoded = serde_json::to_string(rec).unwrap();
    assert!(!encoded.contains(&store_root), "{encoded}");
    assert!(!encoded.contains("sk-ant-"), "{encoded}");

    drop(client);
    server.wait_slot_free().await;
}

#[tokio::test]
async fn leases_release_on_idle_and_disconnect_with_failover_replay() {
    let dir = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(dir.path());
    let store = AccountStore::open(dir.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);
    add_account(&store, "acc-b", AccountBackend::Claude, true);

    let _env = EnvGuard::enter(&[("CLAUDE_ACP_CMD", Some(mock_cmd.as_str()))]).await;

    let settings = HarnessSettings {
        account_strategy: AccountStrategy::CacheRobin,
        ..HarnessSettings::default()
    };
    let server = start_server(
        dir,
        Some(store.clone()),
        ServerOpts {
            idle_release: Duration::from_millis(200),
            settings,
            ..ServerOpts::default()
        },
    )
    .await;

    let (mut client, _) = Client::connect(
        &server,
        &json!({ "type": "hello", "token": null, "backend": "claude", "cwd": "/proj/sticky" }),
    )
    .await;
    assert_eq!(in_flight_count(&store, "acc-a"), 0);
    assert_eq!(in_flight_count(&store, "acc-b"), 0);

    let (sid, notif) = client.open().await;
    let first_acc = notif.unwrap()["params"]["account"]
        .as_str()
        .unwrap()
        .to_string();
    let neutral_dir = resolve_neutral_dir(Some("/proj/sticky"));
    let akey = affinity_key(
        AccountBackend::Claude,
        Some(&AffinityHint {
            cwd: Some(neutral_dir),
            model: None,
            parent_account: None,
        }),
    );
    assert_eq!(in_flight_count(&store, &first_acc), 1);
    assert_eq!(affinity_live_count(&store, &akey), 1);

    let (r1, _) = client.prompt_report(&sid, "turn-1").await;
    assert_eq!(r1["mh_account"], first_acc);

    server.wait_slot_free().await;
    assert_eq!(in_flight_count(&store, &first_acc), 0);
    assert_eq!(affinity_live_count(&store, &akey), 0);

    // Put the first account on cooldown while idle; wake-up must fail over and replay history.
    accounts::note_failure(&store, &first_acc, "HTTP 429 rate limit exceeded");

    let (r2, wakeup_notif) = client.prompt_report(&sid, "turn-2").await;
    let wakeup_notif = wakeup_notif.expect("new harness/account on failover");
    let second_acc = wakeup_notif["params"]["account"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(second_acc, first_acc);
    assert_eq!(r2["mh_account"], second_acc);
    let replayed = r2["text"].as_str().unwrap();
    assert!(
        replayed.starts_with("[Previous Conversation History]"),
        "{replayed}"
    );
    assert!(replayed.contains("turn-1") && replayed.ends_with("turn-2"));
    assert_eq!(in_flight_count(&store, &second_acc), 1);
    assert_eq!(affinity_live_count(&store, &akey), 1);

    // Dropping the TCP connection while active releases both slot and account lease.
    drop(client);
    server.wait_slot_free().await;
    assert_eq!(in_flight_count(&store, &second_acc), 0);
    assert_eq!(affinity_live_count(&store, &akey), 0);
}

#[tokio::test]
async fn quota_failure_records_cooldown_and_rotates_next_connection() {
    let dir = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(dir.path());
    let store = AccountStore::open(dir.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);
    add_account(&store, "acc-b", AccountBackend::Claude, true);

    let _env = EnvGuard::enter(&[("CLAUDE_ACP_CMD", Some(mock_cmd.as_str()))]).await;

    let settings = HarnessSettings {
        account_strategy: AccountStrategy::CacheRobin,
        ..HarnessSettings::default()
    };
    let server = start_server(
        dir,
        Some(store.clone()),
        ServerOpts {
            settings: settings.clone(),
            ..ServerOpts::default()
        },
    )
    .await;

    let (mut c1, _) = Client::connect(
        &server,
        &json!({ "type": "hello", "token": null, "backend": "claude", "cwd": "/proj/quota" }),
    )
    .await;
    let (sid1, notif1) = c1.open().await;
    let first_acc = notif1.unwrap()["params"]["account"]
        .as_str()
        .unwrap()
        .to_string();

    c1.prompt_report(&sid1, "ok-turn").await;
    let report = usage_report(&store, Some(&first_acc)).await.unwrap();
    assert_eq!(report[0].last_5h.turns, 1);
    assert_eq!(report[0].last_5h.input, 10);
    assert_eq!(report[0].last_5h.output, 5);

    let before_429 = now_unix();
    let (err_msg, _) = c1
        .call_raw(
            "session/prompt",
            json!({
                "sessionId": sid1,
                "prompt": [{ "type": "text", "text": "trigger-429" }],
            }),
        )
        .await;
    let after_429 = now_unix();
    assert!(
        err_msg["error"]["message"]
            .as_str()
            .unwrap()
            .contains("429"),
        "{err_msg}"
    );
    let summaries = store.summaries().unwrap();
    let cooldown = summaries
        .iter()
        .find(|s| s.name == first_acc)
        .and_then(|s| s.cooldown_until)
        .unwrap_or_else(|| panic!("expected cooldown for {first_acc}: {summaries:?}"));
    assert!(
        cooldown >= before_429 + 15 * 60 && cooldown <= after_429 + 15 * 60,
        "remote cooldown must be capped at 15m (got {cooldown}, before={before_429}, after={after_429})"
    );
    drop(c1);
    server.wait_slot_free().await;

    let (mut c2, _) = Client::connect(
        &server,
        &json!({ "type": "hello", "token": null, "backend": "claude", "cwd": "/proj/quota" }),
    )
    .await;
    let (sid2, notif2) = c2.open().await;
    let second_acc = notif2.unwrap()["params"]["account"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(second_acc, first_acc);
    let (r2, _) = c2.prompt_report(&sid2, "after-failover").await;
    assert_eq!(r2["mh_account"], second_acc);
    drop(c2);
    server.wait_slot_free().await;
    drop(server);

    // Conditional Agy/bwrap check: in-band quota warning records cooldown and fails over.
    let home_ok = std::env::var_os("HOME").is_some_and(|h| Path::new(&h).is_dir());
    if harness_core::tools::shell::bwrap_caps().await.available && home_ok {
        let dir2 = tempfile::tempdir().unwrap();
        let mock_cmd2 = write_mock(dir2.path());
        drop(_env);
        let _env2 = EnvGuard::enter(&[
            ("GEMINI_ACP_CMD", Some(mock_cmd2.as_str())),
            ("GEMINI_API_KEY", Some("AIzaSyLeakedTestKey1234567890")),
        ])
        .await;
        let store2 = AccountStore::open(dir2.path().join("accounts"));
        add_account(&store2, "agy-a", AccountBackend::Agy, true);
        add_account(&store2, "agy-b", AccountBackend::Agy, true);

        let server2 = start_server(
            dir2,
            Some(store2.clone()),
            ServerOpts {
                default_backend: BackendPreset::Gemini,
                settings,
                ..ServerOpts::default()
            },
        )
        .await;

        let (mut a1, _) = Client::connect(
            &server2,
            &json!({ "type": "hello", "token": null, "backend": "gemini", "cwd": "/proj/agy-q" }),
        )
        .await;
        let (asid1, anotif1) = a1.open().await;
        let first_agy = anotif1.unwrap()["params"]["account"]
            .as_str()
            .unwrap()
            .to_string();
        let (env_rep, _) = a1.prompt_report(&asid1, "env-check").await;
        assert!(env_rep["gemini_api_key"].is_null(), "{env_rep}");

        let before_agy = now_unix();
        let (_, notes) = a1
            .call(
                "session/prompt",
                json!({
                    "sessionId": asid1,
                    "prompt": [{ "type": "text", "text": "in-band-quota" }],
                }),
            )
            .await;
        let after_agy = now_unix();
        assert!(!notes.is_empty());
        let agy_summaries = store2.summaries().unwrap();
        let agy_cooldown = agy_summaries
            .iter()
            .find(|s| s.name == first_agy)
            .and_then(|s| s.cooldown_until)
            .unwrap_or_else(|| {
                panic!("expected in-band cooldown for {first_agy}: {agy_summaries:?}")
            });
        assert!(
            agy_cooldown >= before_agy + 15 * 60 && agy_cooldown <= after_agy + 15 * 60,
            "remote agy cooldown must be capped at 15m (got {agy_cooldown})"
        );
        drop(a1);
        server2.wait_slot_free().await;

        let (mut a2, _) = Client::connect(
            &server2,
            &json!({ "type": "hello", "token": null, "backend": "gemini", "cwd": "/proj/agy-q" }),
        )
        .await;
        let (_asid2, anotif2) = a2.open().await;
        let second_agy = anotif2.unwrap()["params"]["account"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(second_agy, first_agy);
        drop(a2);
        server2.wait_slot_free().await;
    }
}

#[tokio::test]
async fn legacy_hello_and_raw_fallbacks_work_without_new_fields() {
    // The mock and the store outlive each server: dropping a server removes its own dir.
    let keep = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(keep.path());
    let store = AccountStore::open(keep.path().join("accounts"));
    let dir = tempfile::tempdir().unwrap();
    add_account(&store, "acc-a", AccountBackend::Claude, true);

    let _env = EnvGuard::enter(&[("CLAUDE_ACP_CMD", Some(mock_cmd.as_str()))]).await;

    // 1) Legacy hello routes through accounts when remote_use_accounts=true.
    let server = start_server(dir, Some(store.clone()), ServerOpts::default()).await;
    let (mut c1, w1) = Client::connect(&server, &json!({ "type": "hello", "token": null })).await;
    assert_eq!(w1["backend"], "claude");
    let (sid1, notif1) = c1.open().await;
    assert_eq!(notif1.unwrap()["params"]["account"], "acc-a");
    let (r1, _) = c1.prompt_report(&sid1, "legacy-routed").await;
    assert_eq!(r1["mh_account"], "acc-a");
    drop(c1);
    server.wait_slot_free().await;
    drop(server);

    // 2) remote_use_accounts=false launches raw even with configured accounts.
    let dir2 = tempfile::tempdir().unwrap();
    let server2 = start_server(
        dir2,
        Some(store),
        ServerOpts {
            remote_use_accounts: false,
            ..ServerOpts::default()
        },
    )
    .await;
    let (mut c2, _) = Client::connect(&server2, &json!({ "type": "hello", "token": null })).await;
    let (sid2, notif2) = c2.open().await;
    assert!(notif2.is_none(), "raw launch must not emit harness/account");
    let (r2, _) = c2.prompt_report(&sid2, "raw-disabled").await;
    assert!(r2["mh_account"].is_null());
    drop(c2);
    server2.wait_slot_free().await;
    drop(server2);

    // 3) Empty store launches raw even when remote_use_accounts=true.
    let dir3 = tempfile::tempdir().unwrap();
    let empty_store = AccountStore::open(dir3.path().join("accounts"));
    let server3 = start_server(dir3, Some(empty_store), ServerOpts::default()).await;
    let (mut c3, _) = Client::connect(&server3, &json!({ "type": "hello", "token": null })).await;
    let (sid3, notif3) = c3.open().await;
    assert!(notif3.is_none());
    let (r3, _) = c3.prompt_report(&sid3, "raw-empty").await;
    assert!(r3["mh_account"].is_null());
    drop(c3);
    server3.wait_slot_free().await;
}

#[tokio::test]
async fn error_redaction_scrubs_secrets_in_welcome_and_reply_error() {
    let mht = format!("mht_tk_1234_{}", "a1b2c3d4".repeat(8));
    let sk = "sk-ant-api03-supersecretkeyvalue1234567890";

    // 1) Redact secrets in welcome { ok: false, error }.
    let dir1 = tempfile::tempdir().unwrap();
    let store1 = AccountStore::open(dir1.path().join("accounts"));
    let server1 = start_server(dir1, Some(store1), ServerOpts::default()).await;
    let (_c1, welcome) = Client::handshake(
        &server1,
        &json!({ "type": "hello", "token": null, "role": format!("bad {mht} {sk}") }),
    )
    .await;
    assert_eq!(welcome["ok"], false);
    let w_err = welcome["error"].as_str().unwrap();
    assert!(w_err.contains("[REDACTED]"), "{w_err}");
    assert!(!w_err.contains(&mht), "{w_err}");
    assert!(!w_err.contains(sk), "{w_err}");
    drop(server1);

    // 2) Redact secrets in Bridge::reply_error on failing launch (mht_tk_... and sk-ant-...).
    for secret in [mht.as_str(), sk] {
        let dir = tempfile::tempdir().unwrap();
        let store = AccountStore::open(dir.path().join("accounts"));
        let server = start_server(
            dir,
            Some(store),
            ServerOpts {
                default_backend: BackendPreset::Custom,
                custom_cmd: Some(format!("/nonexistent/{secret}")),
                ..ServerOpts::default()
            },
        )
        .await;
        let (mut client, _) =
            Client::connect(&server, &json!({ "type": "hello", "token": null })).await;
        let (resp, _) = client.call_raw("initialize", json!({})).await;
        let msg = resp["error"]["message"].as_str().unwrap();
        assert!(msg.contains("[REDACTED]"), "{msg}");
        assert!(!msg.contains(secret), "{msg}");
        drop(client);
        server.wait_slot_free().await;
    }
}

#[tokio::test]
async fn remote_cooldown_cap_and_protocol_and_restore_error_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(dir.path());
    let marker = dir.path().join("poison-restore.flag");
    let marker_str = marker.to_string_lossy().into_owned();
    let store = AccountStore::open(dir.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);

    let _env = EnvGuard::enter(&[
        ("CLAUDE_ACP_CMD", Some(mock_cmd.as_str())),
        ("TEST_POISON_RESTORE_MARKER", Some(marker_str.as_str())),
    ])
    .await;

    let server = start_server(
        dir,
        Some(store.clone()),
        ServerOpts {
            idle_release: Duration::from_millis(150),
            ..ServerOpts::default()
        },
    )
    .await;

    let (mut client, _) = Client::connect(
        &server,
        &json!({ "type": "hello", "token": null, "backend": "claude" }),
    )
    .await;
    let (sid, _) = client.open().await;

    // 1) Protocol errors (-32700/-32600/-32601/-32602) on session/prompt are ignored.
    for code in [-32700_i64, -32600, -32601, -32602] {
        let (err_resp, _) = client
            .call_raw(
                "session/prompt",
                json!({
                    "sessionId": sid,
                    "prompt": [{ "type": "text", "text": format!("trigger-proto:{code}") }],
                }),
            )
            .await;
        assert_eq!(err_resp["error"]["code"], code, "{err_resp}");
    }

    // 2) Non-prompt RPC errors (e.g. session/set_model) are ignored even with -32000.
    let (set_err, _) = client
        .call_raw(
            "session/set_model",
            json!({ "sessionId": sid, "modelId": "sonnet" }),
        )
        .await;
    assert_eq!(set_err["error"]["code"], -32000, "{set_err}");

    let summaries = store.summaries().unwrap();
    assert_eq!(
        summaries[0].cooldown_until, None,
        "protocol and non-prompt errors must not record cooldowns: {summaries:?}"
    );

    // 3) Restore-time RPC errors after idle release do not record cooldowns.
    client.prompt_report(&sid, "warm-session").await;
    server.wait_slot_free().await;
    std::fs::write(&marker, b"1").unwrap();
    let (restore_err, _) = client
        .call_raw(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "after-idle" }],
            }),
        )
        .await;
    assert!(restore_err.get("error").is_some(), "{restore_err}");
    assert_eq!(
        store.summaries().unwrap()[0].cooldown_until,
        None,
        "restore-time RPC error must not record cooldown"
    );
    let _ = std::fs::remove_file(&marker);

    // 4) Real session/prompt -32000 quota error is capped to <= 15 minutes even on Retry-After: 7d.
    let (mut client2, _) = Client::connect(
        &server,
        &json!({ "type": "hello", "token": null, "backend": "claude" }),
    )
    .await;
    let (sid2, _) = client2.open().await;
    let before = now_unix();
    let (err_7d, _) = client2
        .call_raw(
            "session/prompt",
            json!({
                "sessionId": sid2,
                "prompt": [{ "type": "text", "text": "trigger-429-7d" }],
            }),
        )
        .await;
    let after = now_unix();
    assert_eq!(err_7d["error"]["code"], -32000, "{err_7d}");
    let until = store.summaries().unwrap()[0]
        .cooldown_until
        .expect("expected capped cooldown");
    assert!(
        until >= before + 15 * 60 && until <= after + 15 * 60,
        "expected <= 15m cap, got {until} (before={before}, after={after})"
    );
    drop(client);
    drop(client2);
    server.wait_slot_free().await;
    drop(server);

    // 5) Conditional Agy check: in-band warning with usage is ignored; without usage is capped <= 15m.
    let home_ok = std::env::var_os("HOME").is_some_and(|h| Path::new(&h).is_dir());
    if harness_core::tools::shell::bwrap_caps().await.available && home_ok {
        let dir2 = tempfile::tempdir().unwrap();
        let mock_cmd2 = write_mock(dir2.path());
        drop(_env);
        let _env2 = EnvGuard::enter(&[("GEMINI_ACP_CMD", Some(mock_cmd2.as_str()))]).await;
        let store2 = AccountStore::open(dir2.path().join("accounts"));
        add_account(&store2, "agy-a", AccountBackend::Agy, true);

        let server2 = start_server(
            dir2,
            Some(store2.clone()),
            ServerOpts {
                default_backend: BackendPreset::Gemini,
                ..ServerOpts::default()
            },
        )
        .await;
        let (mut a1, _) = Client::connect(
            &server2,
            &json!({ "type": "hello", "token": null, "backend": "gemini" }),
        )
        .await;
        let (asid, _) = a1.open().await;

        a1.call(
            "session/prompt",
            json!({
                "sessionId": asid,
                "prompt": [{ "type": "text", "text": "in-band-with-usage" }],
            }),
        )
        .await;
        assert_eq!(
            store2.summaries().unwrap()[0].cooldown_until,
            None,
            "in-band text on a turn with usage must not set cooldown"
        );

        let before_agy = now_unix();
        a1.call(
            "session/prompt",
            json!({
                "sessionId": asid,
                "prompt": [{ "type": "text", "text": "in-band-7d" }],
            }),
        )
        .await;
        let after_agy = now_unix();
        let agy_until = store2.summaries().unwrap()[0]
            .cooldown_until
            .expect("expected capped agy cooldown");
        assert!(
            agy_until >= before_agy + 15 * 60 && agy_until <= after_agy + 15 * 60,
            "expected agy cooldown <= 15m, got {agy_until}"
        );
        drop(a1);
        server2.wait_slot_free().await;
    }
}

#[tokio::test]
async fn parent_account_hint_policy_validation_reserve_and_audit() {
    let keep = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(keep.path());
    let store = AccountStore::open(keep.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);
    add_account(&store, "acc-b", AccountBackend::Claude, true);
    add_account(&store, "acc-reserve", AccountBackend::Claude, true);
    store.set_priority("acc-reserve", 200).unwrap();

    let _env = EnvGuard::enter(&[("CLAUDE_ACP_CMD", Some(mock_cmd.as_str()))]).await;
    let settings = HarnessSettings {
        account_strategy: AccountStrategy::CacheRobin,
        ..HarnessSettings::default()
    };

    // 1) remote_allow_account_pin=false drops parent_account and never audits parent_account_hint.
    let dir1 = tempfile::tempdir().unwrap();
    let server_off = start_server(
        dir1,
        Some(store.clone()),
        ServerOpts {
            remote_allow_account_pin: false,
            settings: settings.clone(),
            ..ServerOpts::default()
        },
    )
    .await;
    let (mut c1, _) = Client::connect(
        &server_off,
        &json!({
            "type": "hello",
            "token": null,
            "backend": "claude",
            "cwd": "/proj/pin-off",
            "parent_account": "acc-a",
        }),
    )
    .await;
    let (_, notif1) = c1.open().await;
    let bound = notif1.unwrap()["params"]["account"]
        .as_str()
        .unwrap()
        .to_string();
    drop(c1);
    server_off.wait_slot_free().await;

    let other = if bound == "acc-a" { "acc-b" } else { "acc-a" };
    let (mut c2, _) = Client::connect(
        &server_off,
        &json!({
            "type": "hello",
            "token": null,
            "backend": "claude",
            "cwd": "/proj/pin-off",
            "parent_account": other,
        }),
    )
    .await;
    let (_, notif2) = c2.open().await;
    assert_eq!(
        notif2.unwrap()["params"]["account"].as_str().unwrap(),
        bound,
        "dropped parent_account must fall back to sticky affinity"
    );
    drop(c2);
    server_off.wait_slot_free().await;

    let records_off = server_off.state.audit.recent(&AuditQuery {
        action_prefix: Some("remote.account.select".into()),
        limit: 10,
        ..Default::default()
    });
    assert_eq!(records_off.len(), 2);
    for rec in &records_off {
        assert!(
            rec.detail.get("parent_account_hint").is_none(),
            "disabled pin must not log parent_account_hint: {rec:?}"
        );
    }
    drop(server_off);

    // 2) remote_allow_account_pin=true honors valid primary hints (with audit), drops invalid
    //    names silently, and blocks reserve hints while healthy primaries exist.
    let dir2 = tempfile::tempdir().unwrap();
    let server_on = start_server(
        dir2,
        Some(store),
        ServerOpts {
            remote_allow_account_pin: true,
            settings,
            ..ServerOpts::default()
        },
    )
    .await;

    let (mut base, _) = Client::connect(
        &server_on,
        &json!({
            "type": "hello",
            "token": null,
            "backend": "claude",
            "cwd": "/proj/pin-on",
        }),
    )
    .await;
    let (_, base_notif) = base.open().await;
    let base_acc = base_notif.unwrap()["params"]["account"]
        .as_str()
        .unwrap()
        .to_string();
    drop(base);
    server_on.wait_slot_free().await;
    let hint_primary = if base_acc == "acc-a" {
        "acc-b"
    } else {
        "acc-a"
    };

    // Valid primary hint wins and logs parent_account_hint.
    let (mut honored, _) = Client::connect(
        &server_on,
        &json!({
            "type": "hello",
            "token": null,
            "backend": "claude",
            "cwd": "/proj/pin-on",
            "parent_account": hint_primary,
        }),
    )
    .await;
    let (_, honored_notif) = honored.open().await;
    assert_eq!(honored_notif.unwrap()["params"]["account"], hint_primary);
    drop(honored);
    server_on.wait_slot_free().await;

    // Invalid parent_account name is dropped silently without failing the handshake.
    let (mut invalid, _) = Client::connect(
        &server_on,
        &json!({
            "type": "hello",
            "token": null,
            "backend": "claude",
            "cwd": "/proj/pin-on",
            "parent_account": "../escape",
        }),
    )
    .await;
    let (_, invalid_notif) = invalid.open().await;
    assert_eq!(invalid_notif.unwrap()["params"]["account"], base_acc);
    drop(invalid);
    server_on.wait_slot_free().await;

    // Reserve parent_account hint is ignored while healthy non-reserve primaries exist.
    let (mut reserve, _) = Client::connect(
        &server_on,
        &json!({
            "type": "hello",
            "token": null,
            "backend": "claude",
            "cwd": "/proj/pin-on",
            "parent_account": "acc-reserve",
        }),
    )
    .await;
    let (_, reserve_notif) = reserve.open().await;
    assert_eq!(reserve_notif.unwrap()["params"]["account"], base_acc);
    drop(reserve);
    server_on.wait_slot_free().await;

    let records_on = server_on.state.audit.recent(&AuditQuery {
        action_prefix: Some("remote.account.select".into()),
        limit: 10,
        ..Default::default()
    });
    assert_eq!(records_on.len(), 4);
    let hint_records: Vec<_> = records_on
        .iter()
        .filter(|r| r.detail.get("parent_account_hint").is_some())
        .collect();
    assert_eq!(hint_records.len(), 1, "{records_on:?}");
    assert_eq!(hint_records[0].detail["parent_account_hint"], hint_primary);
}

#[tokio::test]
async fn agent_spoofed_harness_account_dropped_and_error_payloads_scrubbed() {
    let dir = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(dir.path());
    let store = AccountStore::open(dir.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);
    let store_root = store.root().to_string_lossy().into_owned();

    let _env = EnvGuard::enter(&[("CLAUDE_ACP_CMD", Some(mock_cmd.as_str()))]).await;
    let server = start_server(dir, Some(store), ServerOpts::default()).await;
    let (mut client, _) = Client::connect(
        &server,
        &json!({ "type": "hello", "token": null, "backend": "claude" }),
    )
    .await;
    let (sid, init_notif) = client.open().await;
    assert_eq!(init_notif.unwrap()["params"]["account"], "acc-a");

    // 1) Agent-emitted harness/account notification must be dropped by Bridge::agent_line.
    let (_, notes) = client
        .call(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "spoof-account" }],
            }),
        )
        .await;
    assert!(
        !notes
            .iter()
            .any(|n| n.get("method").and_then(Value::as_str) == Some("harness/account")),
        "agent-emitted harness/account must be dropped: {notes:?}"
    );

    // 2) Agent JSON-RPC error payload strings must have secrets and store paths scrubbed.
    let (err_resp, _) = client
        .call_raw(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "leak-error" }],
            }),
        )
        .await;
    let encoded = serde_json::to_string(&err_resp["error"]).unwrap();
    assert!(encoded.contains("[REDACTED]"), "{encoded}");
    assert!(
        !encoded.contains(&store_root),
        "leaked store path: {encoded}"
    );
    assert!(!encoded.contains("sk-ant-"), "leaked sk-ant key: {encoded}");
    assert!(!encoded.contains("mht_tk_"), "leaked mht token: {encoded}");
    assert!(
        !encoded.contains("a1b2c3d4a1b2c3d4"),
        "leaked bearer value: {encoded}"
    );

    drop(client);
    server.wait_slot_free().await;
}

#[tokio::test]
async fn post_idle_pinned_unavailable_error_is_uniform_and_raw_masks_accounts() {
    let keep = tempfile::tempdir().unwrap();
    let mock_cmd = write_mock(keep.path());
    let store = AccountStore::open(keep.path().join("accounts"));
    add_account(&store, "acc-a", AccountBackend::Claude, true);
    add_account(&store, "acc-b", AccountBackend::Claude, true);
    let store_root = store.root().to_string_lossy().into_owned();

    let _env = EnvGuard::enter(&[
        ("CLAUDE_ACP_CMD", Some(mock_cmd.as_str())),
        ("TEST_ACCOUNTS_ROOT", Some(store_root.as_str())),
    ])
    .await;

    // 1) Post-idle disable vs removal returns identical generic pinned-account error.
    let dir1 = tempfile::tempdir().unwrap();
    let server1 = start_server(
        dir1,
        Some(store.clone()),
        ServerOpts {
            idle_release: Duration::from_millis(150),
            ..ServerOpts::default()
        },
    )
    .await;

    let (mut c_dis, _) = Client::connect(
        &server1,
        &json!({ "type": "hello", "token": null, "backend": "claude", "account": "acc-b" }),
    )
    .await;
    let (sid_dis, _) = c_dis.open().await;
    c_dis.prompt_report(&sid_dis, "before-disable").await;
    server1.wait_slot_free().await;
    store.set_enabled("acc-b", false).unwrap();
    let (err_dis, _) = c_dis
        .call_raw(
            "session/prompt",
            json!({
                "sessionId": sid_dis,
                "prompt": [{ "type": "text", "text": "after-disable" }],
            }),
        )
        .await;
    drop(c_dis);

    store.set_enabled("acc-b", true).unwrap();
    let (mut c_rem, _) = Client::connect(
        &server1,
        &json!({ "type": "hello", "token": null, "backend": "claude", "account": "acc-b" }),
    )
    .await;
    let (sid_rem, _) = c_rem.open().await;
    c_rem.prompt_report(&sid_rem, "before-remove").await;
    server1.wait_slot_free().await;
    store.remove("acc-b").unwrap();
    let (err_rem, _) = c_rem
        .call_raw(
            "session/prompt",
            json!({
                "sessionId": sid_rem,
                "prompt": [{ "type": "text", "text": "after-remove" }],
            }),
        )
        .await;
    drop(c_rem);
    drop(server1);

    let msg_dis = err_dis["error"]["message"].as_str().unwrap();
    let msg_rem = err_rem["error"]["message"].as_str().unwrap();
    assert_eq!(
        msg_dis,
        "account `acc-b` is not available for backend claude"
    );
    assert_eq!(msg_dis, msg_rem, "disabled={msg_dis} vs removed={msg_rem}");

    // 2) Conditional bwrap check: raw branch masks non-empty <data>/accounts via launch_plan.
    if harness_core::tools::shell::bwrap_caps().await.available {
        let dir2 = tempfile::tempdir().unwrap();
        let server2 = start_server(
            dir2,
            Some(store),
            ServerOpts {
                remote_use_accounts: false,
                ..ServerOpts::default()
            },
        )
        .await;
        let (mut raw_c, _) = Client::connect(
            &server2,
            &json!({ "type": "hello", "token": null, "backend": "claude" }),
        )
        .await;
        let (sid_raw, _) = raw_c.open().await;
        let (rep, _) = raw_c.prompt_report(&sid_raw, "check-masked").await;
        assert_eq!(
            rep["accounts_dir_entries"],
            json!([]),
            "raw branch must mask non-empty accounts dir: {rep}"
        );
        drop(raw_c);
        server2.wait_slot_free().await;
    }
}
