use super::*;
use crate::acp::types::PermissionOption;
use tokio::io::{DuplexStream, Lines, ReadHalf, WriteHalf};
use tokio::sync::oneshot;

struct Ui {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    handle: BridgeHandle,
    next_id: u64,
    notifications: VecDeque<Value>,
}

impl Ui {
    fn new(cfg: BridgeConfig) -> Self {
        let (ui, bridge) = tokio::io::duplex(4 * 1024 * 1024);
        let (br, bw) = tokio::io::split(bridge);
        let handle = start(br, bw, cfg).expect("start bridge");
        let (r, writer) = tokio::io::split(ui);
        Self {
            lines: BufReader::new(r).lines(),
            writer,
            handle,
            next_id: 0,
            notifications: VecDeque::new(),
        }
    }

    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
            .await
            .expect("timed out waiting for bridge")
            .expect("read")
            .expect("bridge closed");
        serde_json::from_str(&line).expect("valid json line")
    }

    async fn send_raw(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).await.expect("write");
        self.writer.write_all(b"\n").await.expect("write");
    }

    async fn response(&mut self) -> Value {
        loop {
            let msg = self.recv().await;
            if msg.get("method").is_none() {
                return msg;
            }
            self.notifications.push_back(msg);
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send_raw(&req.to_string()).await;
        let res = self.response().await;
        assert_eq!(res["id"], id);
        assert_eq!(res["jsonrpc"], "2.0");
        res
    }

    async fn action(&mut self, action: &str, args: Value) -> Value {
        self.request("ui/action", json!({"action": action, "args": args}))
            .await
    }

    async fn notification(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(pos) = self.notifications.iter().position(&pred) {
            return self.notifications.remove(pos).expect("present");
        }
        loop {
            let msg = self.recv().await;
            if pred(&msg) {
                return msg;
            }
            self.notifications.push_back(msg);
        }
    }

    async fn patch(&mut self, panel: &str) -> Value {
        self.notification(|m| m["method"] == "view/patch" && m["params"]["panel"] == panel)
            .await["params"]
            .clone()
    }

    async fn init(&mut self) -> Value {
        self.request("ui/init", json!({"protocol": 1})).await
    }

    async fn inject(&self, event: Event) {
        self.handle
            .inbound
            .send(Inbound::event(event))
            .await
            .expect("inject");
    }

    async fn approval(&mut self) -> (String, oneshot::Receiver<PermissionDecision>) {
        let (tx, rx) = oneshot::channel();
        let option = |id: &str| PermissionOption {
            option_id: id.into(),
            name: id.into(),
            kind: id.into(),
        };
        let pending = PendingPermission {
            title: "edit a.rs".into(),
            kind: Some("edit".into()),
            summary: String::new(),
            options: vec![option("allow_once"), option("allow_always")],
            input: json!({"toolCallId": "t1"}),
            reply: tx,
        };
        let diff = DiffData {
            path: "a.rs".into(),
            filetype: "rust".into(),
            old: "a".into(),
            new: "b".into(),
        };
        self.inject(Event::Permission { pending, diff }).await;
        let msg = self.notification(|m| m["method"] == "view/open_diff").await;
        assert_eq!(msg["params"]["old"], "a");
        assert_eq!(msg["params"]["new"], "b");
        let id = msg["params"]["approval_id"]
            .as_str()
            .expect("id")
            .to_string();
        (id, rx)
    }
}

#[tokio::test]
async fn init_and_action_round_trip() {
    let mut ui = Ui::new(BridgeConfig::default());
    let early = ui.action("refresh", json!({})).await;
    assert_eq!(early["error"]["code"], ERR_INVALID_REQUEST);
    let res = ui.init().await;
    assert_eq!(res["result"]["protocol"], 1);
    assert_eq!(res["result"]["session_id"], UI_SESSION_ID);
    assert_eq!(res["result"]["session_token"].as_str().unwrap().len(), 32);
    assert_eq!(ui.patch("chat").await["start"], 0);
    let res = ui.action("toggle_panel", json!({"panel": "logs"})).await;
    assert_eq!(res["result"]["panel"], "logs");
    let res = ui.request("ui/action", json!({"action": "refresh"})).await;
    assert_eq!(res["result"]["ok"], true);
    let res = ui
        .action("switch_mode", json!({"session_id": "s1", "mode": "plan"}))
        .await;
    assert_eq!(res["result"]["mode"], "plan");
}

#[tokio::test]
async fn protocol_errors_use_the_right_codes() {
    let cfg = BridgeConfig {
        allow_auto_all: false,
        ..BridgeConfig::default()
    };
    let mut ui = Ui::new(cfg);
    ui.send_raw("{nope").await;
    assert_eq!(ui.response().await["error"]["code"], ERR_PARSE);
    ui.send_raw("[1]").await;
    assert_eq!(ui.response().await["error"]["code"], ERR_INVALID_REQUEST);
    ui.init().await;
    for (action, args, code) in [
        ("bogus", json!({}), ERR_INVALID_PARAMS),
        (
            "cancel",
            json!({"session_id": "s1", "x": 1}),
            ERR_INVALID_PARAMS,
        ),
        ("cancel", json!({"session_id": "zz"}), ERR_INVALID_PARAMS),
        (
            "switch_model",
            json!({"session_id": "s1", "model": "m"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "switch_mode",
            json!({"session_id": "s1", "mode": "auto-all"}),
            ERR_DENIED,
        ),
        (
            "open_shell",
            json!({"worker_id": "all"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "open_shell",
            json!({"worker_id": "w-1"}),
            ERR_INVALID_PARAMS,
        ),
    ] {
        let res = ui.action(action, args).await;
        assert_eq!(res["error"]["code"], code, "{action}: {res}");
    }
    let res = ui.request("ui/nope", json!({})).await;
    assert_eq!(res["error"]["code"], ERR_METHOD_NOT_FOUND);
}

#[tokio::test]
async fn oversized_line_is_rejected_and_stream_recovers() {
    let mut ui = Ui::new(BridgeConfig::default());
    ui.send_raw(&"x".repeat(MAX_LINE_BYTES + 1)).await;
    assert_eq!(ui.response().await["error"]["code"], ERR_INVALID_REQUEST);
    assert_eq!(ui.init().await["result"]["protocol"], 1);
}

#[tokio::test]
async fn patch_revs_increase_and_send_only_changes() {
    let mut ui = Ui::new(BridgeConfig::default());
    ui.init().await;
    let first = ui.patch("chat").await;
    ui.inject(Event::Harness(HarnessEvent::AgentChunk("hel".into())))
        .await;
    let second = ui.patch("chat").await;
    ui.inject(Event::Harness(HarnessEvent::AgentChunk("lo\nworld".into())))
        .await;
    let third = ui.patch("chat").await;
    let rev = |p: &Value| p["rev"].as_u64().unwrap();
    assert_eq!(rev(&second), rev(&first) + 1);
    assert_eq!(rev(&third), rev(&second) + 1);
    assert_eq!(third["start"], 1, "unchanged header is not resent");
    assert_eq!(third["lines"], json!(["hello", "world", ""]));

    ui.action("refresh", json!({"panel": "chat"})).await;
    let full = ui.patch("chat").await;
    assert_eq!(full["start"], 0);
    assert!(rev(&full) > rev(&third));
    assert_eq!(full["extmarks"]["marks"][0]["hl"], "MhAssistant");
}

#[tokio::test]
async fn approval_is_one_shot() {
    let mut ui = Ui::new(BridgeConfig::default());
    ui.init().await;
    let (id, rx) = ui.approval().await;
    let res = ui
        .action("approve", json!({"approval_id": id, "scope": "once"}))
        .await;
    assert_eq!(res["result"]["ok"], true);
    assert_eq!(
        rx.await.unwrap(),
        PermissionDecision::SelectOption("allow_once".into())
    );
    let res = ui
        .action("approve", json!({"approval_id": id, "scope": "once"}))
        .await;
    assert_eq!(res["error"]["code"], ERR_STALE_APPROVAL);
    let res = ui
        .action("reject", json!({"approval_id": "ap_unknown"}))
        .await;
    assert_eq!(res["error"]["code"], ERR_STALE_APPROVAL);

    let (id2, rx) = ui.approval().await;
    assert_ne!(id, id2);
    ui.action("approve", json!({"approval_id": id2, "scope": "session"}))
        .await;
    assert_eq!(
        rx.await.unwrap(),
        PermissionDecision::AllowAlways("allow_always".into())
    );

    let (id3, rx) = ui.approval().await;
    ui.action("reject", json!({"approval_id": id3, "reason": "no"}))
        .await;
    assert_eq!(rx.await.unwrap(), PermissionDecision::Reject);
}

#[tokio::test]
async fn approval_expires_and_eof_rejects_pending() {
    let cfg = BridgeConfig {
        approval_ttl: Duration::from_millis(150),
        ..BridgeConfig::default()
    };
    let mut ui = Ui::new(cfg);
    ui.init().await;
    let (id, rx) = ui.approval().await;
    assert_eq!(rx.await.unwrap(), PermissionDecision::Reject);
    let res = ui
        .action("approve", json!({"approval_id": id, "scope": "once"}))
        .await;
    assert_eq!(res["error"]["code"], ERR_STALE_APPROVAL);

    let mut ui = Ui::new(BridgeConfig::default());
    ui.init().await;
    let (_, rx) = ui.approval().await;
    ui.writer.shutdown().await.unwrap();
    assert_eq!(rx.await.unwrap(), PermissionDecision::Reject);
    assert_eq!(ui.handle.task.await.unwrap(), ExitReason::Eof);
}

#[tokio::test]
async fn worker_actions_require_inventory_and_open_term_uses_argv() {
    let cfg = BridgeConfig {
        harness_bin: "/abs/mini-harness".into(),
        fleet: Some(resolve_fleet_client_target(Some("127.0.0.1:1"), None, None)),
        ..BridgeConfig::default()
    };
    let mut ui = Ui::new(cfg);
    ui.init().await;
    // Wait for the initial (failing) fetch so it cannot overwrite the injected list.
    loop {
        let patch = ui.patch("workers").await;
        if patch["lines"].to_string().contains("fleet unavailable") {
            break;
        }
    }
    let worker = serde_json::from_value(json!({
        "id": "w-12", "hostname": "h", "os": "linux", "arch": "x86_64", "version": "1",
        "cwd": "/", "tags": [], "permission": "plan", "allow_outside_workspace": false,
        "prompt": false, "peer": "p", "connected_secs": 1, "rtt_ms": null,
        "status": "online", "active_tasks": 0, "inflight": 0
    }))
    .unwrap();
    ui.inject(Event::Workers(Ok(FleetListSnapshot {
        workers: vec![worker],
        acp_active: 0,
        acp_max: 1,
    })))
    .await;
    let res = ui.action("open_shell", json!({"worker_id": "w-12"})).await;
    assert_eq!(res["result"]["ok"], true);
    let term = ui.notification(|m| m["method"] == "view/open_term").await;
    assert_eq!(
        term["params"]["cmd"],
        json!([
            "/abs/mini-harness",
            "nvim-bridge",
            "--shell",
            "w-12",
            "--fleet-server",
            "127.0.0.1:1"
        ])
    );
    let res = ui
        .action(
            "worker_control",
            json!({"worker_id": "w-12", "op": "drain"}),
        )
        .await;
    assert_eq!(res["error"]["code"], ERR_DENIED);
}

impl Ui {
    async fn init_native(&mut self) -> Value {
        self.request("ui/init", json!({"protocol": 1, "panels": []}))
            .await
    }

    async fn next(&mut self, method: &str, tab: &str) -> Value {
        self.notification(|m| m["method"] == method && m["params"]["tab"] == tab)
            .await["params"]
            .clone()
    }
}

#[tokio::test]
async fn tabs_open_submit_and_close() {
    let mut ui = Ui::new(BridgeConfig::default());
    let early = ui.request("tab/open", json!({})).await;
    assert_eq!(early["error"]["code"], ERR_INVALID_REQUEST);
    assert_eq!(ui.init_native().await["result"]["tab"], DEFAULT_TAB);

    let res = ui.request("tab/open", json!({})).await;
    assert_eq!(res["result"]["tab"], "t2");
    assert!(
        !ui.notifications.iter().any(|m| m["params"]["tab"] == "t2"),
        "the response comes first"
    );
    let catalog = ui.next("catalog/update", "t2").await;
    assert!(!catalog["commands"].as_array().unwrap().is_empty());
    assert_eq!(catalog["modes"][1]["value"], "plan");

    let res = ui
        .request("repl/submit", json!({"tab": "t2", "text": "hello"}))
        .await;
    assert_eq!(res["result"]["accepted"], true);
    assert_eq!(ui.next("history/append", "t2").await["entry"], "hello");
    let patch = ui.next("view/patch", "t2").await;
    assert_eq!(patch["ops"][0]["op"], "begin");
    assert_eq!(patch["ops"][0]["block_kind"], "user");

    // A mode change goes through the core and back out as status.
    ui.request("repl/submit", json!({"tab": "t2", "text": "/mode plan"}))
        .await;
    ui.notification(|m| {
        m["method"] == "status/update"
            && m["params"]["tab"] == "t2"
            && m["params"]["status"]["mode"] == "plan"
    })
    .await;

    // Each tab has its own transcript.
    ui.request("view/resync", json!({"tab": "t1"})).await;
    assert_eq!(ui.next("view/snapshot", "t1").await["blocks"], json!([]));

    let res = ui
        .request(
            "repl/complete",
            json!({"tab": "t2", "line": "/mo", "cursor": 3}),
        )
        .await;
    assert_eq!(res["result"]["items"][0]["word"], "/model");

    let res = ui.request("tab/focus", json!({"tab": "t1"})).await;
    assert_eq!(res["result"]["ok"], true);
    let res = ui.request("tab/close", json!({"tab": "t2"})).await;
    assert_eq!(res["result"]["active"], "t1");
    let res = ui
        .request("repl/submit", json!({"tab": "t2", "text": "x"}))
        .await;
    assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
    let res = ui.request("tab/open", json!({"worker": "w-1"})).await;
    assert_eq!(res["error"]["code"], ERR_DENIED);
    let res = ui.request("panel/action", json!({"panel": "nope"})).await;
    assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
}

#[tokio::test]
async fn tab_approval_rejects_stale_hash_and_unapplied_edits() {
    let (inbound, _rx) = mpsc::channel(8);
    let mut actor = UiActor::new(BridgeConfig::default(), inbound).unwrap();
    actor.state.initialized = true;
    // Start a turn without a driver so it stays open.
    let tab = actor.state.tabs.get_mut(DEFAULT_TAB).unwrap();
    tab.core
        .handle(CoreInput::Cmd(ReplCommand::Submit("go".into())));
    tab.turn = 1;

    let (reply, mut rx) = oneshot::channel();
    let pending = PendingPermission {
        title: "edit a.rs".into(),
        kind: Some("edit".into()),
        summary: String::new(),
        options: vec![PermissionOption {
            option_id: "yes".into(),
            name: "yes".into(),
            kind: "allow_once".into(),
        }],
        input: json!({}),
        reply,
    };
    let diff = DiffData {
        path: "a.rs".into(),
        new: "b".into(),
        ..DiffData::default()
    };
    actor.handle(Inbound::event(Event::Tab {
        tab: DEFAULT_TAB.into(),
        event: TabEvent::Permission { pending, diff },
    }));
    let requested = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "approval/requested")
        .unwrap()["params"]
        .clone();
    let id = requested["approval_id"].clone();
    let hash = requested["hash"].clone();

    let mut decide = |extra: Value| {
        let mut params = json!({"tab": DEFAULT_TAB, "id": id});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        actor.tab_method("approval/decide", &params)
    };
    for shown in [json!("deadbeef"), Value::Null] {
        let err = decide(json!({"decision": "AllowOnce", "shown": shown})).unwrap_err();
        assert_eq!(err.0, ERR_STALE_HASH);
    }
    let err =
        decide(json!({"decision": "AllowEdited", "content": "c", "shown": hash})).unwrap_err();
    assert_eq!(err.0, ERR_DENIED);
    assert!(rx.try_recv().is_err(), "still pending");

    decide(json!({"decision": "AllowOnce", "shown": hash})).unwrap();
    assert_eq!(
        rx.try_recv().unwrap(),
        PermissionDecision::SelectOption("yes".into())
    );
    let err = decide(json!({"decision": "Deny", "shown": hash})).unwrap_err();
    assert_eq!(err.0, ERR_STALE_APPROVAL);
}

#[tokio::test]
async fn log_subscribe_snapshot_get_and_clear() {
    use tracing_subscriber::layer::SubscriberExt;
    let (layer, diag) = harness_diag::build_layer(harness_diag::DiagConfig::default()).unwrap();
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || tracing::warn!("bridge test record"));
    let mut ui = Ui::new(BridgeConfig {
        logs: Some(diag.store),
        ..BridgeConfig::default()
    });
    ui.init().await;
    let res = ui
        .request("log/subscribe", json!({"tab": "t1", "min_level": "warn"}))
        .await;
    assert_eq!(res["result"]["ok"], true);
    let snap = ui.next("log/snapshot", "t1").await;
    assert_eq!(snap["records"][0]["message"], "bridge test record");
    let seq = snap["seq"].clone();
    let res = ui.request("log/get", json!({"seq": seq})).await;
    assert_eq!(res["result"]["record"]["level"], "warn");
    ui.request("log/clear", json!({"tab": "t1"})).await;
    assert_eq!(ui.next("log/snapshot", "t1").await["records"], json!([]));
    let res = ui.request("log/get", json!({"seq": seq})).await;
    assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
}

#[test]
fn diff_is_built_from_edit_arguments() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), "let a = 1;\n").unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let d = build_diff(
        &guard,
        "edit",
        "",
        &json!({"path": "a.rs", "old_text": "1", "new_text": "2"}),
    );
    assert_eq!(
        (d.old.as_str(), d.new.as_str()),
        ("let a = 1;\n", "let a = 2;\n")
    );
    assert_eq!(d.filetype, "rust");
    let d = build_diff(&guard, "shell", "", &json!({"rawInput": {"command": "ls"}}));
    assert!(d.old.is_empty() && d.new.contains("\"command\": \"ls\""));
    let d = build_diff(
        &guard,
        "edit",
        "",
        &json!({"path": "../outside", "content": "x"}),
    );
    assert!(d.old.is_empty(), "never reads outside the workspace");
}

fn media_ui(data_dir: &Path) -> Ui {
    Ui::new(BridgeConfig {
        data_dir: Some(data_dir.to_path_buf()),
        ..BridgeConfig::default()
    })
}

impl Ui {
    async fn method(&mut self, method: &str) -> Value {
        self.notification(|m| m["method"] == method).await["params"].clone()
    }

    /// Collects shell output until the shell exits.
    async fn shell_transcript(&mut self, id: &str) -> (String, i64) {
        let mut out = Vec::new();
        loop {
            let msg = self
                .notification(|m| m["method"] == "shell/output" || m["method"] == "shell/exit")
                .await;
            assert_eq!(msg["params"]["id"], id);
            if msg["method"] == "shell/exit" {
                let code = msg["params"]["code"].as_i64().expect("code");
                return (String::from_utf8_lossy(&out).into_owned(), code);
            }
            let b64 = msg["params"]["b64"].as_str().expect("b64");
            out.extend(b64_decode(b64).expect("base64"));
        }
    }
}

#[tokio::test]
async fn cast_open_ctl_close() {
    let dir = tempfile::tempdir().expect("tempdir");
    let recordings = dir.path().join("recordings");
    std::fs::create_dir_all(&recordings).expect("mkdir");
    std::fs::write(
        recordings.join("demo.cast"),
        "{\"version\":2,\"width\":80,\"height\":24}\n[0.0,\"o\",\"first\"]\n\
             [50.0,\"m\",\"mid\"]\n[100.0,\"o\",\"last\"]\n",
    )
    .expect("write cast");
    let mut ui = media_ui(dir.path());
    ui.init_native().await;

    let res = ui.request("cast/open", json!({"path": "demo.cast"})).await;
    let id = res["result"]["id"].as_str().expect("id").to_string();
    let hud = ui.method("cast/hud").await;
    assert_eq!(hud["id"], id.as_str());
    assert_eq!(hud["duration"], 100.0);
    assert_eq!(hud["paused"], false);
    assert_eq!(hud["markers"][0]["time"], 50.0);
    let frame = ui.method("cast/frame").await;
    assert_eq!(frame["b64"], encode_base64(b"first").as_str());

    let ctl = |op: &str, value: Value| json!({"id": id, "op": op, "value": value});
    let res = ui
        .request("cast/ctl", ctl("toggle_pause", Value::Null))
        .await;
    assert_eq!(res["result"]["paused"], true);
    let res = ui.request("cast/ctl", ctl("seek_percent", json!(50))).await;
    assert_eq!(res["result"]["position"], 50.0);
    assert_eq!(res["result"]["marker_index"], 1);
    ui.notification(|m| m["method"] == "cast/frame" && m["params"]["position"] == 50.0)
        .await;
    let res = ui.request("cast/ctl", ctl("speed", json!(4))).await;
    assert_eq!(res["result"]["speed"], 4.0);
    ui.notification(|m| m["method"] == "cast/hud" && m["params"]["speed"] == 4.0)
        .await;

    // The shape cast.lua sends: `action` and no id.
    let res = ui
        .request("cast/ctl", json!({"action": "pause", "value": false}))
        .await;
    assert_eq!(res["result"]["paused"], false);
    // The tick advances playback on its own.
    ui.notification(|m| m["method"] == "cast/hud" && m["params"]["position"].as_f64() > Some(50.0))
        .await;

    let res = ui.request("cast/close", json!({"id": id})).await;
    assert_eq!(res["result"]["closed"], true);
    let res = ui.request("cast/ctl", ctl("play", Value::Null)).await;
    assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
}

#[tokio::test]
async fn cast_open_is_confined() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("recordings")).expect("mkdir");
    let outside = dir.path().join("outside.cast");
    std::fs::write(&outside, "{\"version\":2,\"width\":80,\"height\":24}\n").expect("write");
    let mut ui = media_ui(dir.path());
    ui.init_native().await;
    for path in [outside.to_str().expect("utf8"), "../outside.cast"] {
        let res = ui.request("cast/open", json!({"path": path})).await;
        assert_eq!(res["error"]["code"], ERR_DENIED, "{path}: {res}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn shell_open_streams_output_and_exit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut ui = media_ui(dir.path());
    ui.init_native().await;
    let res = ui
        .request(
            "shell/open",
            json!({"cmd": "echo bridge_pty_ok", "record_cast": "run.cast"}),
        )
        .await;
    let id = res["result"]["id"].as_str().expect("id").to_string();
    let (text, code) = ui.shell_transcript(&id).await;
    assert!(text.contains("bridge_pty_ok"), "{text}");
    assert_eq!(code, 0);
    assert!(dir.path().join("recordings/run.cast").is_file());
    let res = ui
        .request("shell/open", json!({"record_cast": "../x.cast"}))
        .await;
    assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
}

#[cfg(unix)]
#[tokio::test]
async fn shell_input_resize_and_close() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut ui = media_ui(dir.path());
    ui.init_native().await;
    let res = ui
        .request(
            "shell/open",
            json!({"id": "a", "cmd": "read x; stty size; echo got_$x"}),
        )
        .await;
    assert_eq!(res["result"]["id"], "a");
    let res = ui
        .request("shell/resize", json!({"id": "a", "cols": 100, "rows": 30}))
        .await;
    assert_eq!(res["result"]["ok"], true);
    ui.request("shell/input", json!({"id": "a", "data": "he"}))
        .await;
    ui.request(
        "shell/input",
        json!({"id": "a", "b64": encode_base64(b"y\n")}),
    )
    .await;
    let (text, code) = ui.shell_transcript("a").await;
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("30 100"), "{text}");
    assert!(text.contains("got_hey"), "{text}");

    ui.request(
        "shell/open",
        json!({"id": "b", "cmd": "echo $$; exec sleep 60"}),
    )
    .await;
    let out = ui.method("shell/output").await;
    let pid = String::from_utf8(b64_decode(out["b64"].as_str().expect("b64")).expect("base64"))
        .expect("utf8")
        .trim()
        .parse::<i32>()
        .expect("pid");
    let res = ui.request("shell/close", json!({"id": "b"})).await;
    assert_eq!(res["result"]["closed"], true);
    // SAFETY: signal 0 only checks that the process still exists.
    let alive = || unsafe { libc::kill(pid, 0) } == 0;
    for _ in 0..200 {
        if !alive() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!alive(), "shell/close left the child running");
    let res = ui
        .request("shell/input", json!({"id": "b", "data": "x"}))
        .await;
    assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);
}

#[cfg(unix)]
#[tokio::test]
async fn slash_shell_opens_a_terminal_in_native_mode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut ui = media_ui(dir.path());
    ui.init_native().await;
    ui.request(
        "repl/submit",
        json!({"tab": "t1", "text": "/shell echo slash_ok"}),
    )
    .await;
    let opened = ui.method("shell/opened").await;
    assert_eq!(opened["tab"], "t1");
    let (text, code) = ui
        .shell_transcript(opened["id"].as_str().expect("id"))
        .await;
    assert!(text.contains("slash_ok"), "{text}");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn slash_replay_opens_a_cast_in_native_mode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let recordings = dir.path().join("recordings");
    std::fs::create_dir_all(&recordings).expect("mkdir");
    std::fs::write(
        recordings.join("demo.cast"),
        "{\"version\":2,\"width\":80,\"height\":24}\n[0.0,\"o\",\"first\"]\n",
    )
    .expect("write cast");
    let mut ui = media_ui(dir.path());
    ui.init_native().await;
    let res = ui
        .request(
            "repl/submit",
            json!({"tab": "t1", "text": "/replay demo.cast"}),
        )
        .await;
    assert_eq!(res["result"]["accepted"], true);
    let opened = ui.method("cast/opened").await;
    assert_eq!(opened["id"], "c1");
    assert_eq!(opened["title"], "demo");
    assert_eq!(opened["width"], 80);
    assert_eq!(opened["height"], 24);
    assert_eq!(opened["duration"], 0.0);
}

#[tokio::test]
async fn catalog_backends_populated_and_backend_picker_switches_backend() {
    let mut ui = Ui::new(BridgeConfig::default());
    ui.init_native().await;

    let res = ui.request("tab/open", json!({})).await;
    assert_eq!(res["result"]["tab"], "t2");
    let catalog = ui.next("catalog/update", "t2").await;
    let backends = catalog["backends"].as_array().expect("backends array");
    let ids: Vec<&str> = backends.iter().filter_map(|b| b["id"].as_str()).collect();
    assert_eq!(ids, vec!["agy", "claude", "opencode", "codex"]);
    assert!(
        backends
            .iter()
            .all(|b| b["description"].as_str().is_some_and(|d| !d.is_empty())),
        "every backend catalog item should carry a description: {backends:?}"
    );

    let submit = ui
        .request("repl/submit", json!({"tab": "t2", "text": "/backend"}))
        .await;
    assert_eq!(submit["result"]["accepted"], true);

    let intent = ui.next("ui/intent", "t2").await;
    assert_eq!(intent["intent"], "open_picker");
    assert_eq!(intent["kind"], "backend");
    assert_eq!(intent["command"], "backend");
    let items = intent["items"].as_array().expect("picker items");
    let item_ids: Vec<&str> = items.iter().filter_map(|i| i["id"].as_str()).collect();
    assert_eq!(item_ids, vec!["agy", "claude", "opencode", "codex"]);

    // Picking a backend routes through ReplCore and reaches run_slash("backend", "claude").
    let pick_id = intent["pick_id"].as_u64().expect("pick_id");
    let pick = ui
        .request(
            "ui/pick_result",
            json!({"tab": "t2", "picker_id": pick_id, "selected": "claude"}),
        )
        .await;
    assert_eq!(pick["result"]["ok"], true);
    let notice = ui.next("notify", "t2").await;
    assert!(
        notice["message"]
            .as_str()
            .is_some_and(|m| m.contains("no agent session")),
        "expected --no-connect notice after picking backend: {notice}"
    );

    // Verify /backend switching updates spec.config.backend and clears session/lock.
    let dir = tempfile::tempdir().expect("tempdir");
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let spec = SessionSpec {
        config: HarnessConfig {
            cwd: dir.path().to_path_buf(),
            ..HarnessConfig::default()
        },
        guard,
        remote_addr: None,
        remote_token: None,
        remote_tls: None,
        remote_backend_override: None,
    };
    let (inbound, _rx) = mpsc::channel(8);
    let mut actor = UiActor::new(
        BridgeConfig {
            session: Some(spec),
            ..BridgeConfig::default()
        },
        inbound,
    )
    .unwrap();
    actor.state.initialized = true;
    actor.run_slash(DEFAULT_TAB, "backend", "claude");
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert_eq!(
        tab.spec.as_ref().unwrap().config.backend,
        BackendPreset::Claude
    );
    assert_eq!(tab.info.backend, "claude");
    assert!(tab.session.is_none());
    assert!(tab.lock.is_none());
    assert!(tab.connecting, "connect_tab should start reconnecting");
}

#[tokio::test]
async fn slash_exit_and_quit_emit_ui_quit() {
    let mut ui = Ui::new(BridgeConfig::default());
    ui.init_native().await;

    for cmd in ["/exit", "/quit"] {
        let res = ui
            .request("repl/submit", json!({"tab": DEFAULT_TAB, "text": cmd}))
            .await;
        assert_eq!(res["result"]["accepted"], true);
        let quit = ui.next("ui/quit", DEFAULT_TAB).await;
        assert_eq!(quit["tab"], DEFAULT_TAB);
    }
}

#[tokio::test]
async fn connect_tab_emits_connecting_status_and_failed_clears_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let spec = SessionSpec {
        config: HarnessConfig {
            cwd: dir.path().to_path_buf(),
            ..HarnessConfig::default()
        },
        guard,
        remote_addr: None,
        remote_token: None,
        remote_tls: None,
        remote_backend_override: None,
    };
    let (inbound, _rx) = mpsc::channel(8);
    let mut actor = UiActor::new(
        BridgeConfig {
            session: Some(spec),
            ..BridgeConfig::default()
        },
        inbound,
    )
    .unwrap();
    actor.state.initialized = true;

    actor.connect_tab(DEFAULT_TAB);
    let connecting_status = actor
        .outbox
        .iter()
        .rev()
        .find(|m| m["method"] == "status/update" && m["params"]["tab"] == DEFAULT_TAB)
        .expect("connect_tab must emit status/update");
    assert_eq!(connecting_status["params"]["status"]["connecting"], true);

    actor.outbox.clear();
    actor.handle(Inbound::event(Event::Tab {
        tab: DEFAULT_TAB.into(),
        event: TabEvent::Failed("boom".into()),
    }));
    let failed_status = actor
        .outbox
        .iter()
        .rev()
        .find(|m| m["method"] == "status/update" && m["params"]["tab"] == DEFAULT_TAB)
        .expect("TabEvent::Failed must emit status/update");
    assert_eq!(failed_status["params"]["status"]["connecting"], false);
    assert_eq!(failed_status["params"]["status"]["busy"], false);
}

#[test]
fn parse_model_slash_args_splits_model_and_reasoning() {
    assert_eq!(
        parse_model_slash_args("gemini-4-hydrogen high"),
        Ok(("gemini-4-hydrogen".to_string(), Some("high".to_string())))
    );
    assert_eq!(
        parse_model_slash_args("deepseek/deepseek-flash medium"),
        Ok((
            "deepseek/deepseek-flash".to_string(),
            Some("medium".to_string())
        ))
    );
    assert_eq!(
        parse_model_slash_args("opus"),
        Ok(("opus".to_string(), None))
    );
    assert!(parse_model_slash_args("a b c").is_err());
}

#[tokio::test]
async fn model_picker_intent_includes_backend_and_reasoning_and_pick_result_parses() {
    let (inbound, _rx) = mpsc::channel(8);
    let mut actor = UiActor::new(BridgeConfig::default(), inbound).unwrap();
    actor.state.initialized = true;

    {
        let tab = actor.state.tabs.get_mut(DEFAULT_TAB).expect("default tab");
        tab.info = SessionInfo {
            backend: "agy".into(),
            model: Some("gemini-4-neon".into()),
            reasoning: Some("high".into()),
            models: vec!["gemini-4-neon".into(), "gemini-4-hydrogen".into()],
            reasoning_levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            ..SessionInfo::default()
        };
    }
    actor.sync_tab(DEFAULT_TAB);
    actor.outbox.clear();

    actor.feed(
        DEFAULT_TAB,
        CoreInput::Cmd(ReplCommand::Submit("/model".into())),
    );
    let intent = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "ui/intent")
        .expect("ui/intent for /model")
        .clone();
    let params = &intent["params"];
    assert_eq!(params["command"], "model");
    assert_eq!(params["backend"], "agy");
    assert_eq!(params["current"], "gemini-4-neon");
    assert_eq!(params["current_reasoning"], "high");
    assert_eq!(
        params["reasoning_levels"],
        json!(["low", "medium", "high", "xhigh"])
    );

    let pick_id = params["pick_id"].as_u64().expect("pick_id");
    actor.outbox.clear();
    let res = actor
        .tab_method(
            "ui/pick_result",
            &json!({
                "tab": DEFAULT_TAB,
                "picker_id": pick_id,
                "value": "gemini-4-hydrogen high"
            }),
        )
        .expect("ui/pick_result ok");
    assert_eq!(res["ok"], true);
    assert!(actor.state.tabs[DEFAULT_TAB].pick.is_none());

    // Verify the combined "<model> <reasoning>" value was dispatched through ReplCore
    // to run_slash("model", "gemini-4-hydrogen high") (and not rejected as bad usage).
    let notice = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "notify")
        .expect("expected --no-connect notice from run_slash(model)");
    assert!(
        notice["params"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("session is not connected yet")),
        "unexpected notice: {notice}"
    );

    // When reasoning_levels is empty, /model ui/intent falls back to default/low/medium/high.
    {
        let tab = actor.state.tabs.get_mut(DEFAULT_TAB).expect("default tab");
        tab.info.backend = "claude".into();
        tab.info.reasoning = None;
        tab.info.reasoning_levels.clear();
    }
    actor.sync_tab(DEFAULT_TAB);
    actor.outbox.clear();
    actor.feed(
        DEFAULT_TAB,
        CoreInput::Cmd(ReplCommand::Submit("/model".into())),
    );
    let fallback_intent = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "ui/intent")
        .expect("fallback ui/intent");
    assert_eq!(fallback_intent["params"]["backend"], "claude");
    assert!(fallback_intent["params"]["current_reasoning"].is_null());
    assert_eq!(
        fallback_intent["params"]["reasoning_levels"],
        json!(["default", "low", "medium", "high"])
    );
}

#[tokio::test]
async fn grouped_model_picker_includes_all_backends_and_switches_backend_on_pick() {
    let dir = tempfile::tempdir().expect("tempdir");
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let spec = SessionSpec {
        config: HarnessConfig {
            cwd: dir.path().to_path_buf(),
            ..HarnessConfig::default()
        },
        guard,
        remote_addr: None,
        remote_token: None,
        remote_tls: None,
        remote_backend_override: None,
    };
    let (inbound, _rx) = mpsc::channel(8);
    let mut actor = UiActor::new(
        BridgeConfig {
            session: Some(spec),
            ..BridgeConfig::default()
        },
        inbound,
    )
    .unwrap();
    actor.state.initialized = true;
    {
        let tab = actor.state.tabs.get_mut(DEFAULT_TAB).expect("default tab");
        tab.info = SessionInfo {
            backend: "agy".into(),
            model: Some("gemini-4-neon".into()),
            reasoning: Some("high".into()),
            models: vec!["gemini-4-neon".into(), "gemini-4-hydrogen".into()],
            reasoning_levels: vec!["low".into(), "medium".into(), "high".into()],
            ..SessionInfo::default()
        };
    }
    actor.sync_tab(DEFAULT_TAB);
    actor.outbox.clear();

    actor.feed(
        DEFAULT_TAB,
        CoreInput::Cmd(ReplCommand::Submit("/model".into())),
    );
    let intent = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "ui/intent")
        .expect("ui/intent for /model");
    let items = intent["params"]["items"]
        .as_array()
        .expect("grouped items array");
    let headers: Vec<&str> = items
        .iter()
        .filter(|i| i["header"].as_bool() == Some(true))
        .filter_map(|i| i["backend"].as_str())
        .collect();
    assert_eq!(headers, vec!["agy", "claude", "opencode", "codex"]);
    assert!(
        items.iter().any(|i| {
            i["id"].as_str() == Some("deepseek/deepseek-flash")
                && i["backend"].as_str() == Some("opencode")
        }),
        "opencode section should include deepseek/deepseek-flash: {items:?}"
    );

    actor.outbox.clear();
    actor.run_slash(
        DEFAULT_TAB,
        "model",
        "backend:opencode deepseek/deepseek-flash medium",
    );
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert_eq!(
        tab.spec.as_ref().unwrap().config.backend,
        BackendPreset::OpenCode
    );
    assert_eq!(
        tab.spec.as_ref().unwrap().config.model.as_deref(),
        Some("deepseek/deepseek-flash")
    );
    assert_eq!(
        tab.spec.as_ref().unwrap().config.reasoning.as_deref(),
        Some("medium")
    );
    assert_eq!(tab.info.backend, "opencode");
    assert_eq!(tab.info.model.as_deref(), Some("deepseek/deepseek-flash"));
    assert_eq!(tab.info.reasoning.as_deref(), Some("medium"));
    assert!(tab.session.is_none());
    assert!(tab.lock.is_none());
    assert!(tab.connecting, "cross-backend /model pick must reconnect");

    // Same-backend prefix strips backend:<id> and takes the same-backend path.
    actor.outbox.clear();
    actor.run_slash(
        DEFAULT_TAB,
        "model",
        "backend:opencode opencode/big-pickle high",
    );
    let notice = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "notify")
        .expect("same-backend path notice when session is not ready yet");
    assert!(
        notice["params"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("session is not connected yet")),
        "unexpected notice: {notice}"
    );
}

fn slash_spec(dir: &Path, custom_cmd: &str) -> SessionSpec {
    SessionSpec {
        config: HarnessConfig {
            backend: BackendPreset::Custom,
            custom_cmd: Some(custom_cmd.to_string()),
            cwd: dir.to_path_buf(),
            disable_mcp: true,
            persist_history: false,
            ..HarnessConfig::default()
        },
        guard: WorkspaceGuard::new(dir.to_path_buf(), false).unwrap(),
        remote_addr: None,
        remote_token: None,
        remote_tls: None,
        remote_backend_override: None,
    }
}

fn slash_config(dir: &Path, custom_cmd: &str) -> BridgeConfig {
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    BridgeConfig {
        session: Some(slash_spec(&workspace, custom_cmd)),
        data_dir: Some(dir.join("data")),
        history_dir: Some(dir.join("history")),
        settings_path: Some(dir.join("settings.json")),
        ..BridgeConfig::default()
    }
}

/// A saved session with an id unique to this process, as lock files are shared.
fn saved_session(dir: &Path, name: &str) -> String {
    let id = format!("{name}-{}", random_hex_secure(8).unwrap());
    let store = HistoryStore::new(dir.join("history"));
    store.init_session(&id, "agy", "fake", dir, None).unwrap();
    store
        .append_turn(&id, "user", "first prompt here", None)
        .unwrap();
    store
        .append_turn(&id, "assistant", "an answer", None)
        .unwrap();
    id
}

impl Ui {
    async fn submit(&mut self, text: &str) {
        let res = self
            .request("repl/submit", json!({"tab": "t1", "text": text}))
            .await;
        assert_eq!(res["result"]["accepted"], true, "{text}");
    }

    /// Reads until a message containing `needle`, rejecting any unwired command.
    async fn expect_text(&mut self, needle: &str) -> Value {
        let msg = self.notification(|m| m.to_string().contains(needle)).await;
        assert!(!msg.to_string().contains("not available"), "{msg}");
        msg
    }
}

#[tokio::test]
async fn slash_commands_are_all_wired_in_native_mode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_layer, diag) = harness_diag::build_layer(Default::default()).unwrap();
    let mut cfg = slash_config(dir.path(), "false");
    cfg.logs = Some(diag.store);
    cfg.capture = Some(diag.capture);
    std::fs::write(dir.path().join("ws/hello.txt"), "```\nmarker_line\n```\n").unwrap();
    std::fs::write(dir.path().join("secret.txt"), "outside").unwrap();
    let mut ui = Ui::new(cfg);
    ui.init_native().await;

    for (command, expected) in [
        ("/ls", "hello.txt"),
        ("/read hello.txt", "marker_line"),
        ("/open hello.txt", "marker_line"),
        ("/read ../secret.txt", "/read ../secret.txt:"),
        ("/read missing.txt", "/read missing.txt:"),
        ("/primer status", "primer o"),
        ("/skills", "repo mode:"),
        ("/role", "coder/claude ="),
        ("/role fast agy test-model", "fast/agy = test-model"),
        ("/role wizard agy x", "unknown or non-configurable role"),
        ("/debug tail 5", "/debug tail 5"),
        ("/debug clear", "/debug clear"),
        ("/debug nonsense", "Usage: /debug"),
        ("/debug", "debug panel"),
        ("/session", "session:  not connected"),
        ("/history", "no saved sessions"),
        ("/compact", "nothing to compact"),
        ("/subagent", "Usage: /subagent"),
        ("/net", "net policy: off"),
        ("/net ask", "net policy: ask"),
    ] {
        ui.submit(command).await;
        ui.expect_text(expected).await;
    }
    let settings = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
    assert!(settings.contains("test-model"));
    assert!(
        !ui.notifications
            .iter()
            .any(|m| m.to_string().contains("not available"))
    );

    // Output added by the bridge survives a resync, and /clear drops it.
    ui.request("view/resync", json!({"tab": "t1"})).await;
    let snapshot = ui.next("view/snapshot", "t1").await;
    assert!(snapshot["blocks"].to_string().contains("marker_line"));
    ui.submit("/clear").await;
    ui.notifications.clear();
    ui.request("view/resync", json!({"tab": "t1"})).await;
    assert_eq!(ui.next("view/snapshot", "t1").await["blocks"], json!([]));
}

#[tokio::test]
async fn slash_record_writes_a_recording_and_a_cast() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut ui = Ui::new(slash_config(dir.path(), "false"));
    ui.init_native().await;
    ui.submit("/record start").await;
    ui.expect_text("recording to ").await;
    ui.submit("/ls").await;
    ui.submit("/record stop").await;
    ui.expect_text("recording saved: ").await;

    let files: Vec<PathBuf> = std::fs::read_dir(dir.path().join("data/recordings"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let find = |suffix: &str| {
        let path = files
            .iter()
            .find(|p| p.to_string_lossy().ends_with(suffix))
            .expect(suffix);
        std::fs::read_to_string(path).unwrap()
    };
    assert!(find(".mhrec.jsonl").contains("/ls ."));
    assert!(find(".cast").starts_with('{'));
    ui.submit("/record stop").await;
    ui.expect_text("not recording").await;
}

#[tokio::test]
async fn sessions_list_preview_picker_and_lock_refusal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let free = saved_session(dir.path(), "free");
    let held = saved_session(dir.path(), "held");
    let _lock = SessionLock::try_acquire_as("local", &held, "terminal").unwrap();
    let mut ui = Ui::new(slash_config(dir.path(), "false"));
    ui.init_native().await;
    // `ui/init` connects the first tab, and a session cannot be replaced meanwhile.
    ui.expect_text("agent connection failed").await;

    let res = ui.request("sessions/list", json!({"tab": "t1"})).await;
    let sessions = res["result"]["sessions"].as_array().unwrap().clone();
    assert_eq!(sessions.len(), 2);
    let find = |id: &str| sessions.iter().find(|s| s["id"] == id).unwrap();
    assert_eq!(find(&free)["locked"], false);
    assert_eq!(find(&free)["message_count"], 2);
    assert_eq!(find(&free)["first_prompt"], "first prompt here");
    assert_eq!(find(&held)["locked"], true);
    assert!(find(&held)["label"].as_str().unwrap().starts_with("🔒"));
    let res = ui.request("sessions/list", json!({"limit": 1})).await;
    assert_eq!(res["result"]["sessions"].as_array().unwrap().len(), 1);

    let res = ui.request("sessions/preview", json!({"id": free})).await;
    let lines = res["result"]["lines"].to_string();
    assert!(lines.contains("user: first prompt here"), "{lines}");
    assert!(lines.contains("backend  agy/default"), "{lines}");
    let res = ui.request("sessions/preview", json!({"id": "nope"})).await;
    assert_eq!(res["error"]["code"], ERR_INVALID_PARAMS);

    let res = ui
        .request("sessions/resume", json!({"tab": "t1", "id": held}))
        .await;
    assert_eq!(res["error"]["code"], ERR_DENIED);
    assert!(
        res["error"]["message"]
            .as_str()
            .unwrap()
            .contains("already open")
    );
    ui.submit(&format!("/resume {held}")).await;
    ui.expect_text("cannot resume").await;

    ui.submit("/sessions").await;
    let picker = ui.method("ui/intent").await;
    assert_eq!(picker["kind"], "session");
    assert_eq!(picker["items"].as_array().unwrap().len(), 2);
    ui.request(
        "ui/pick_result",
        json!({"tab": "t1", "pick_id": picker["pick_id"], "value": held}),
    )
    .await;
    ui.expect_text("cannot resume").await;
}

#[cfg(unix)]
#[tokio::test]
async fn resume_new_and_latest_reconnect_the_tab() {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent = dir.path().join("agent.sh");
    std::fs::write(
        &agent,
        r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) r='{"protocolVersion":1,"agentCapabilities":{}}' ;;
    *'"session/new"'*) r="{\"sessionId\":\"new-$$-$id\"}" ;;
    *) r='{}' ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
"#,
    )
    .unwrap();
    let saved = saved_session(dir.path(), "seed");
    let cmd = format!("sh {}", agent.display());
    let mut ui = Ui::new(slash_config(dir.path(), &cmd));
    ui.init_native().await;
    ui.expect_text("connected to ").await;
    ui.notifications.clear();

    ui.submit(&format!("/resume {saved}")).await;
    ui.expect_text("via context seed").await;
    // The seeded session has a new id; the requested one is free again.
    assert!(!session_locked("local", &saved));

    ui.notifications.clear();
    ui.submit("/session new").await;
    ui.expect_text("connected to ").await;

    ui.notifications.clear();
    ui.submit("/resume").await;
    ui.expect_text(&format!("resuming {saved}")).await;
    ui.expect_text("via context seed").await;

    let res = ui
        .request("sessions/resume", json!({"id": saved, "new_tab": true}))
        .await;
    assert_eq!(res["result"]["tab"], "t2");
}

#[test]
fn session_times_and_subagent_arguments() {
    assert_eq!(utc_time(0), "1970-01-01 00:00 UTC");
    assert_eq!(utc_time(1_709_208_000), "2024-02-29 12:00 UTC");
    assert_eq!(relative_time(100, 130), "just now");
    assert_eq!(relative_time(0, 7200), "2h ago");

    let args = parse_subagent_slash("claude fix it").unwrap();
    assert_eq!(args.backend.as_deref(), Some("claude"));
    assert_eq!(args.prompt, "fix it");
    let args = parse_subagent_slash("explain the build").unwrap();
    assert_eq!(args.backend, None);
    assert_eq!(args.prompt, "explain the build");
    assert!(parse_subagent_slash("").is_err());
}

#[test]
fn bridge_args_into_config_wires_toolsets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();

    // Default is Toolset::Interactive.
    let cfg = BridgeArgs::parse_args(&["--cwd".into(), cwd.clone()])
        .unwrap()
        .into_config()
        .unwrap();
    assert_eq!(
        cfg.session.unwrap().config.allowed_tools,
        Some(Toolset::Interactive.harness_tools())
    );

    // Explicit --toolset read-only.
    let cfg = BridgeArgs::parse_args(&[
        "--cwd".into(),
        cwd.clone(),
        "--toolset".into(),
        "read-only".into(),
    ])
    .unwrap()
    .into_config()
    .unwrap();
    assert_eq!(
        cfg.session.unwrap().config.allowed_tools,
        Some(vec!["ls".into(), "read".into(), "search".into()])
    );

    // Explicit --tools group spec.
    let cfg = BridgeArgs::parse_args(&[
        "--cwd".into(),
        cwd.clone(),
        "--tools".into(),
        "workspace-read,exec".into(),
    ])
    .unwrap()
    .into_config()
    .unwrap();
    assert_eq!(
        cfg.session.unwrap().config.allowed_tools,
        Some(vec![
            "ls".into(),
            "read".into(),
            "shell".into(),
            "search".into(),
        ])
    );

    // Combining --toolset and --tools fails.
    let err = BridgeArgs::parse_args(&[
        "--cwd".into(),
        cwd,
        "--toolset".into(),
        "read-only".into(),
        "--tools".into(),
        "read".into(),
    ])
    .unwrap()
    .into_config()
    .err()
    .expect("combining --toolset and --tools must fail");
    assert!(
        err.to_string()
            .contains("--toolset and --tools cannot be combined")
    );
}

#[tokio::test]
async fn wire_op_emits_active_model_for_assistant_blocks_only() {
    let assistant_block = TranscriptBlock {
        id: BlockId(1),
        kind: BlockKind::Assistant,
        title: None,
        text: "hi".into(),
        status: None,
    };
    let with_model = wire_op(
        TranscriptOp::Append {
            block: assistant_block.clone(),
        },
        Some("claude-sonnet-4"),
    );
    assert_eq!(with_model["op"], "begin");
    assert_eq!(with_model["block_kind"], "assistant");
    assert_eq!(with_model["model"], "claude-sonnet-4");

    // Empty/whitespace or None omits `model`.
    let empty_model = wire_op(
        TranscriptOp::Append {
            block: assistant_block.clone(),
        },
        Some("   "),
    );
    assert!(empty_model.get("model").is_none());
    let no_model = wire_op(
        TranscriptOp::Append {
            block: assistant_block,
        },
        None,
    );
    assert!(no_model.get("model").is_none());

    // User blocks never emit `model`.
    let user_op = wire_op(
        TranscriptOp::Append {
            block: TranscriptBlock {
                id: BlockId(2),
                kind: BlockKind::User,
                title: None,
                text: "hello".into(),
                status: None,
            },
        },
        Some("claude-sonnet-4"),
    );
    assert!(user_op.get("model").is_none());

    // End-to-end through UiActor::run_effects and push_block using status.model / info.model fallback.
    let (inbound, _rx) = mpsc::channel(8);
    let mut actor = UiActor::new(BridgeConfig::default(), inbound).unwrap();
    actor.state.initialized = true;
    actor.state.native = true;
    {
        let tab = actor.state.tabs.get_mut(DEFAULT_TAB).unwrap();
        tab.info.model = Some("gemini-4-neon".into());
        tab.status.model = None;
    }
    actor.push_block(DEFAULT_TAB, BlockKind::Assistant, "answer via info.model");
    let patch = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "view/patch")
        .expect("view/patch");
    assert_eq!(patch["params"]["ops"][0]["op"], "begin");
    assert_eq!(patch["params"]["ops"][0]["model"], "gemini-4-neon");

    // status.model takes precedence over info.model during streaming deltas.
    {
        let tab = actor.state.tabs.get_mut(DEFAULT_TAB).unwrap();
        tab.core
            .handle(CoreInput::Cmd(ReplCommand::Submit("go".into())));
        tab.status.model = Some("opus-4".into());
        tab.turn = 1;
    }
    actor.outbox.clear();
    actor.feed(
        DEFAULT_TAB,
        CoreInput::Session(SessionEvent::TextDelta {
            turn: 1,
            text: "streamed".into(),
        }),
    );
    let patch2 = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "view/patch")
        .expect("streaming patch");
    assert_eq!(patch2["params"]["ops"][0]["op"], "begin");
    assert_eq!(patch2["params"]["ops"][0]["block_kind"], "assistant");
    assert_eq!(patch2["params"]["ops"][0]["model"], "opus-4");
}

#[tokio::test]
async fn slash_settings_persists_all_keys_and_updates_status_and_panel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let settings_path = dir.path().join("custom_settings.json");
    let mut ui = Ui::new(BridgeConfig {
        settings_path: Some(settings_path.clone()),
        ..BridgeConfig::default()
    });
    ui.init_native().await;
    ui.notifications.clear();

    // /settings rtk on
    ui.submit("/settings rtk on").await;
    let status = ui
        .notification(|m| {
            m["method"] == "status/update" && m["params"]["status"]["rtk"] == json!(true)
        })
        .await;
    assert_eq!(status["params"]["status"]["settings"]["rtk"], true);
    let panel = ui
        .notification(|m| {
            m["method"] == "panel/update"
                && m["params"]["panel"] == "settings"
                && m["params"]["lines"]
                    .to_string()
                    .contains("rtk_condense:   true")
        })
        .await;
    assert!(
        panel["params"]["lines"]
            .to_string()
            .contains("rtk_condense:   true")
    );
    ui.expect_text("rtk_condense = true").await;

    // /settings compact native on
    ui.notifications.clear();
    ui.submit("/settings compact native on").await;
    ui.notification(|m| {
        m["method"] == "status/update" && m["params"]["status"]["compact_native"] == json!(true)
    })
    .await;
    ui.expect_text("native_compact = true").await;

    // /settings thoughts on
    ui.notifications.clear();
    ui.submit("/settings thoughts on").await;
    ui.notification(|m| {
        m["method"] == "status/update" && m["params"]["status"]["show_thoughts"] == json!(true)
    })
    .await;
    ui.expect_text("show_thoughts = true").await;

    // /settings compact-model, compact-reasoning, advisor-model, role, subagent, replay
    for (cmd, expected) in [
        ("/settings compact-model claude/haiku", "claude/haiku"),
        ("/settings compact-reasoning low", "compact_reasoning = low"),
        (
            "/settings advisor-model agy/gemini-4-neon",
            "agy/gemini-4-neon",
        ),
        ("/settings role fast claude haiku", "fast/claude = haiku"),
        ("/settings subagent stagger off", "subagent stagger = off"),
        (
            "/settings replay resume-chars 8000",
            "replay resume-chars = 8000",
        ),
    ] {
        ui.notifications.clear();
        ui.submit(cmd).await;
        ui.expect_text(expected).await;
    }

    // /settings account-strategy failover & default
    ui.notifications.clear();
    ui.submit("/settings account-strategy failover").await;
    ui.expect_text("account_strategy = failover").await;
    assert_eq!(
        load_settings_from(&settings_path).account_strategy,
        harness_agent::accounts::AccountStrategy::Failover
    );
    ui.notifications.clear();
    ui.submit("/settings account-strategy default").await;
    ui.expect_text("account_strategy = cache_robin").await;
    assert_eq!(
        load_settings_from(&settings_path).account_strategy,
        harness_agent::accounts::AccountStrategy::CacheRobin
    );

    // Verify disk persistence at custom settings_path.
    let persisted = load_settings_from(&settings_path);
    assert!(persisted.rtk_condense);
    assert!(persisted.native_compact);
    assert_eq!(persisted.compact_backend.as_deref(), Some("claude"));
    assert_eq!(persisted.compact_model.as_deref(), Some("haiku"));
    assert_eq!(persisted.compact_reasoning.as_deref(), Some("low"));
    assert_eq!(persisted.advisor_backend.as_deref(), Some("agy"));
    assert_eq!(persisted.advisor_model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(persisted.subagent_stagger, Some(false));
    assert_eq!(persisted.replay_resume_chars, Some(8000));
    let raw_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(raw_json["show_thoughts"], true);

    // /settings show loads from settings_path and pushes settings panel.
    ui.notifications.clear();
    ui.submit("/settings show").await;
    let shown = ui
        .notification(|m| m["method"] == "panel/update" && m["params"]["panel"] == "settings")
        .await;
    assert!(shown["params"]["lines"].to_string().contains("haiku"));

    // /settings reset clears everything back to defaults.
    ui.notifications.clear();
    ui.submit("/settings reset").await;
    ui.expect_text("settings reset to defaults").await;
    let reset = load_settings_from(&settings_path);
    assert!(!reset.rtk_condense);
    assert!(!reset.native_compact);
    assert!(reset.compact_model.is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn native_session_load_and_compact_and_subagent_flows() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Mock ACP agent supporting `loadSession: true` and `session/load` + `session/prompt`.
    let agent = dir.path().join("native_load_agent.sh");
    std::fs::write(
            &agent,
            r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*)
      r='{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}'
      ;;
    *'"session/new"'*)
      r="{\"sessionId\":\"sess-new-$id\"}"
      ;;
    *'"session/load"'*)
      sid=$(printf '%s' "$line" | sed -n 's/.*"sessionId":"\([^"]*\)".*/\1/p')
      r="{\"sessionId\":\"$sid\"}"
      ;;
    *'"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"summary from mock"}}}}\n'
      r='{"stopReason":"end_turn"}'
      ;;
    *)
      r='{}'
      ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
"#,
        )
        .unwrap();

    let saved = saved_session(dir.path(), "native");
    let cmd = format!("sh {}", agent.display());
    let cfg = slash_config(dir.path(), &cmd);
    let settings_path = cfg.settings_path.clone().unwrap();
    // Configure compact summarizer to use the same mock custom command via active session.
    let mut ui = Ui::new(cfg);
    ui.init_native().await;
    ui.expect_text("connected to ").await;

    // 1. Native `session/load` resume flow.
    ui.notifications.clear();
    let res = ui
        .request("sessions/resume", json!({"tab": "t1", "id": saved}))
        .await;
    assert_eq!(res["result"]["tab"], "t1");
    ui.expect_text("natively (session/load)").await;

    // 2. `/compact` summarizing flow against connected mock ACP session.
    ui.notifications.clear();
    // Put one user turn in transcript first so turns is non-empty.
    ui.submit("hello before compact").await;
    ui.expect_text("summary from mock").await;
    ui.notifications.clear();
    ui.submit("/compact focus on tests").await;
    ui.expect_text("compacted").await;

    // 3. `/subagent` flow rejects invalid empty args cleanly and spawns valid background task.
    ui.notifications.clear();
    ui.submit("/subagent").await;
    ui.expect_text("Usage: /subagent").await;
    let _ = settings_path;
}

#[tokio::test]
async fn admin_http_rpc_methods_and_panels_roundtrip() {
    use crate::admin_http::{AdminHttpClient, AdminSecret};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let token = "mh_adm_BRIDGE_TEST_SECRET";
    let created_secret = "mh_ctl_ONE_TIME_SECRET_999";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let mut lines = head.lines();
                let req_line = lines.next().unwrap_or_default();
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let target = parts.next().unwrap_or_default();
                let mut auth_ok = false;
                for l in lines {
                    if let Some((k, v)) = l.split_once(':')
                        && k.eq_ignore_ascii_case("authorization")
                        && v.trim() == format!("Bearer {token}")
                    {
                        auth_ok = true;
                    }
                }
                let (status, ctype, body): (u16, &str, Vec<u8>) = if !auth_ok {
                    (
                        401,
                        "application/json",
                        br#"{"error":"unauthorized"}"#.to_vec(),
                    )
                } else {
                    match (method, target) {
                            ("GET", "/api/workers") => (
                                200,
                                "application/json",
                                br#"{"workers":[{"id":"w-prod","status":"online","online":true,"hostname":"node1","os":"linux","arch":"x86_64","tags":["prod"],"approved":false,"active_tasks":1}]}"#.to_vec(),
                            ),
                            ("POST", "/api/workers/w-prod/approve") => {
                                (200, "application/json", br#"{"worker":{"id":"w-prod","approved":true}}"#.to_vec())
                            }
                            ("GET", "/api/approvals") => (
                                200,
                                "application/json",
                                br#"{"approvals":[{"approval_id":"apr_42","worker_id":"w-prod","title":"deploy","kind":"exec"}]}"#.to_vec(),
                            ),
                            ("POST", "/api/agent/approve") => {
                                (200, "application/json", br#"{"resolved":true}"#.to_vec())
                            }
                            ("GET", "/api/recordings") => (
                                200,
                                "application/json",
                                br#"{"recordings":[{"id":"srv-rec-1","worker":"w-prod","duration_ms":3000,"bytes":99,"width":80,"height":24}]}"#.to_vec(),
                            ),
                            ("GET", "/api/recordings/srv-rec-1") => (
                                200,
                                "application/x-asciicast",
                                b"{\"version\":2,\"width\":80,\"height\":24}\n[0.0,\"o\",\"server cast\"]\n".to_vec(),
                            ),
                            ("GET", "/api/tokens") => (
                                200,
                                "application/json",
                                br#"{"tokens":[{"id":"tk_a","name":"ci","role":"ctl","status":"active","effective_status":"active","source":"managed","created_at":1,"last_used_at":null,"last_used_peer":null,"active_connections":2,"connected_ids":[],"expires_at":null,"expired":false,"expiring_soon":false,"scope":null,"enroll":false,"uses_count":0,"exhausted":false,"debug_unlimited":false,"activation":false}]}"#.to_vec(),
                            ),
                            ("POST", "/api/tokens") => (
                                201,
                                "application/json",
                                format!(r#"{{"token":{{"id":"tk_new","name":"ops","role":"ctl","status":"active","effective_status":"active","source":"managed","created_at":1,"last_used_at":null,"last_used_peer":null,"active_connections":0,"connected_ids":[],"expires_at":null,"expired":false,"expiring_soon":false,"scope":null,"enroll":false,"uses_count":0,"exhausted":false,"debug_unlimited":false,"activation":false}},"secret":"{created_secret}"}}"#).into_bytes(),
                            ),
                            ("POST", "/api/tokens/tk_a/freeze") => {
                                (200, "application/json", br#"{"token":{"id":"tk_a","status":"frozen"},"kicked":1}"#.to_vec())
                            }
                            ("GET", "/api/connections") => (
                                200,
                                "application/json",
                                br#"{"connections":[{"conn_id":7,"kind":"worker","label":"w-prod","peer":"10.0.0.1:1234","token_name":"ci","status":"online","connected_secs":15}]}"#.to_vec(),
                            ),
                            ("POST", "/api/connections/7/disconnect") => {
                                (200, "application/json", br#"{"disconnected":true}"#.to_vec())
                            }
                            ("GET", t) if t.starts_with("/api/audit?") => (
                                200,
                                "application/json",
                                br#"{"records":[{"seq":12,"ts_ms":1700000000000,"action":"worker.approve","outcome":"ok","target":"w-prod"}]}"#.to_vec(),
                            ),
                            _ => (404, "application/json", br#"{"error":"not found"}"#.to_vec()),
                        }
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.flush().await;
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let admin = Arc::new(
        AdminHttpClient::new(
            &format!("http://127.0.0.1:{}", addr.port()),
            AdminSecret::new(token).unwrap(),
            TlsClientOptions::default(),
        )
        .unwrap(),
    );
    let mut ui = Ui::new(BridgeConfig {
        admin: Some(admin),
        data_dir: Some(dir.path().to_path_buf()),
        ..BridgeConfig::default()
    });
    let init = ui.init_native().await;
    assert_eq!(init["result"]["admin_enabled"], true);

    // Workers panel receives [pending] worker + status/update carries workers array for Volt Dashboard.
    let wp = ui
        .notification(|m| {
            m["method"] == "panel/update"
                && m["params"]["panel"] == "workers"
                && m["params"]["lines"].to_string().contains("w-prod")
        })
        .await;
    assert!(wp["params"]["lines"].to_string().contains("[pending]"));
    let wstatus = ui
        .notification(|m| m["method"] == "status/update" && m["params"]["workers"].is_array())
        .await;
    assert_eq!(wstatus["params"]["workers"][0]["id"], "w-prod");

    // Worker approve action.
    let res = ui
        .request(
            "admin/worker_control",
            json!({"worker_id": "w-prod", "action": "approve"}),
        )
        .await;
    assert_eq!(res["result"]["accepted"], true);
    ui.expect_text("worker w-prod approve: ok").await;

    // Approvals panel shows [server] apr_42 and admin/approval_decide resolves it.
    ui.request("panel/action", json!({"panel": "approvals"}))
        .await;
    let ap = ui
        .notification(|m| {
            m["method"] == "panel/update"
                && m["params"]["panel"] == "approvals"
                && m["params"]["lines"].to_string().contains("[server] apr_42")
        })
        .await;
    assert!(ap["params"]["lines"].to_string().contains("deploy"));
    ui.request(
        "admin/approval_decide",
        json!({"approval_id": "apr_42", "allow": true}),
    )
    .await;
    ui.expect_text("approval apr_42: approved").await;

    // Server recording fetches .cast, caches to disk, and emits cast/opened!
    ui.request("panel/action", json!({"panel": "recordings"}))
        .await;
    ui.notification(|m| {
        m["method"] == "panel/update"
            && m["params"]["panel"] == "recordings"
            && m["params"]["lines"]
                .to_string()
                .contains("[server] srv-rec-1")
    })
    .await;
    ui.request("admin/recording_open", json!({"id": "srv-rec-1"}))
        .await;
    let opened = ui.method("cast/opened").await;
    assert_eq!(opened["title"], "srv-rec-1");
    assert!(dir.path().join("cache/casts/srv-rec-1.cast").is_file());

    // Tokens list, create (emits admin/token_created once), and freeze.
    ui.request("admin/tokens_list", json!({})).await;
    ui.notification(|m| {
        m["method"] == "panel/update"
            && m["params"]["panel"] == "tokens"
            && m["params"]["lines"].to_string().contains("tk_a")
    })
    .await;
    ui.request("admin/token_create", json!({"name": "ops", "role": "ctl"}))
        .await;
    let created = ui.method("admin/token_created").await;
    assert_eq!(created["id"], "tk_new");
    assert_eq!(created["secret"], created_secret);
    ui.request(
        "admin/token_action",
        json!({"id": "tk_a", "action": "freeze"}),
    )
    .await;
    ui.expect_text("token tk_a freeze: ok").await;

    // Connections list & disconnect.
    ui.request("admin/connections_list", json!({})).await;
    ui.notification(|m| {
        m["method"] == "panel/update"
            && m["params"]["panel"] == "connections"
            && m["params"]["lines"].to_string().contains("10.0.0.1:1234")
    })
    .await;
    ui.request("admin/connection_disconnect", json!({"conn_id": 7}))
        .await;
    ui.expect_text("disconnect connection 7: disconnected")
        .await;

    // Audit query.
    ui.request(
        "admin/audit_query",
        json!({"limit": 20, "action_prefix": "worker.", "outcome": "ok"}),
    )
    .await;
    let audit_panel = ui
        .notification(|m| {
            m["method"] == "panel/update"
                && m["params"]["panel"] == "audit"
                && m["params"]["lines"].to_string().contains("worker.approve")
        })
        .await;
    assert!(audit_panel["params"]["lines"].to_string().contains("#12"));
}

// ---------------------------------------------------------------------------
// Accounts / pairings / main config / schedules (Wave C1)
// ---------------------------------------------------------------------------

fn quota_account(
    name: &str,
    backend: &str,
    quotas: Vec<crate::admin_http::AdminQuotaBucket>,
) -> crate::admin_http::AdminAccountUsage {
    crate::admin_http::AdminAccountUsage {
        name: name.into(),
        backend: backend.into(),
        enabled: true,
        quotas,
        ..Default::default()
    }
}

fn bucket(
    label: &str,
    pct: Option<f64>,
    detail: Option<&str>,
) -> crate::admin_http::AdminQuotaBucket {
    crate::admin_http::AdminQuotaBucket {
        label: label.into(),
        remaining_pct: pct,
        detail: detail.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn quota_summary_and_level_are_computed_in_the_bridge() {
    let rows = vec![
        quota_account(
            "work",
            "claude",
            vec![
                bucket("Claude 5h", Some(72.0), None),
                bucket("Claude 7d", Some(90.0), None),
            ],
        ),
        quota_account("gem", "agy", vec![bucket("Gemini 7d", Some(40.0), None)]),
        quota_account(
            "opencode/deepseek",
            "opencode",
            vec![bucket("Balance", None, Some("¥12.30 CNY"))],
        ),
    ];
    let (summary, level) = admin::compute_quota_summary(&rows);
    assert_eq!(summary, "C72%·5h A40%·7d DS¥12.30");
    assert_eq!(level, "warn");

    let mut crit = rows.clone();
    crit[1].quotas[0].remaining_pct = Some(7.0);
    assert_eq!(admin::compute_quota_summary(&crit).1, "crit");

    // Disabled accounts do not count; no data means "ok" and an empty digest.
    let mut off = rows.clone();
    off.iter_mut().for_each(|a| a.enabled = false);
    assert_eq!(admin::compute_quota_summary(&off), (String::new(), "ok"));
    assert_eq!(admin::compute_quota_summary(&[]), (String::new(), "ok"));

    let mut healthy = rows;
    healthy[1].quotas[0].remaining_pct = Some(95.0);
    healthy[0]
        .quotas
        .iter_mut()
        .for_each(|q| q.remaining_pct = Some(80.0));
    assert_eq!(admin::compute_quota_summary(&healthy).1, "ok");
}

#[test]
fn account_display_types_drop_native_and_pair_code() {
    let accounts: Vec<crate::admin_http::AdminAccountUsage> = serde_json::from_value(json!([{
        "name": "work", "backend": "claude", "enabled": true, "priority": 3,
        "native": "owner@example.com 42%",
        "quotas": [{"label": "5h", "remaining_pct": 50.0}],
    }]))
    .unwrap();
    let dumped = serde_json::to_string(&accounts).unwrap();
    assert!(
        !dumped.contains("owner@example.com") && !dumped.contains("native"),
        "{dumped}"
    );
    let pairings: Vec<crate::admin_http::AdminPairing> = serde_json::from_value(json!([{
        "id": "pr_1", "pair_code": "PLAINCODE9", "pair_code_hint": "****E9",
    }]))
    .unwrap();
    let dumped = serde_json::to_string(&pairings).unwrap();
    assert!(
        !dumped.contains("PLAINCODE9") && dumped.contains("****E9"),
        "{dumped}"
    );
}

#[tokio::test]
async fn new_admin_rpcs_roundtrip_without_leaking_secrets() {
    use crate::admin_http::{AdminHttpClient, AdminSecret};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let token = "mh_adm_C1_BRIDGE_SECRET";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let seen = Arc::clone(&seen_srv);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let mut lines = head.lines();
                let mut parts = lines.next().unwrap_or_default().split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let target = parts.next().unwrap_or_default().to_string();
                let content_len = lines
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = raw[header_end + 4..].to_vec();
                while body.len() < content_len {
                    let Ok(n) = stream.read(&mut buf).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&buf[..n]);
                }
                seen.lock().unwrap().push((
                    method.clone(),
                    target.clone(),
                    String::from_utf8_lossy(&body).into_owned(),
                ));
                let (status, resp): (u16, &str) = match (method.as_str(), target.as_str()) {
                    ("GET", t) if t.starts_with("/api/accounts") => (
                        200,
                        r#"{"accounts":[
                          {"name":"work","backend":"claude","enabled":true,"priority":1,
                           "native":"owner@example.com secret-native-dump",
                           "quotas":[{"label":"Claude 5h","remaining_pct":72.0,"disabled":false},
                                     {"label":"Claude 7d","remaining_pct":90.0,"disabled":false}]},
                          {"name":"gem","backend":"agy","enabled":true,"priority":2,
                           "quotas":[{"label":"Gemini 7d","remaining_pct":40.0,"disabled":false}]},
                          {"name":"opencode/deepseek","backend":"opencode","provider_label":"opencode",
                           "enabled":true,"priority":3,
                           "quotas":[{"label":"Balance","remaining_pct":null,"disabled":false,"detail":"¥12.30 CNY"}]}
                        ]}"#,
                    ),
                    ("GET", "/api/pairings") => (
                        200,
                        r#"{"pairings":[{"id":"pr_1","pair_code":"LEAKEDCODE77","pair_code_hint":"****77",
                            "fingerprint":"SHA256:abc","hostname":"box","os":"linux","arch":"x86_64",
                            "peer":"10.0.0.2:9","tags":["lab"],"created_at":1,"expires_at":2}]}"#,
                    ),
                    ("POST", "/api/pairings/pr_1/approve") => (200, r#"{"ok":true}"#),
                    ("POST", "/api/pairings/pr_1/deny") => (200, "{}"),
                    ("GET", "/api/main/config") => (
                        200,
                        r#"{"approval_mode":"ask","backend":"claude","model":"sonnet",
                            "compact_stale_ttl_secs":{"stored":null,"effective":3600},
                            "subagent_default_backend":"auto"}"#,
                    ),
                    ("PUT", "/api/main/mode") => (200, r#"{"mode":"auto-all"}"#),
                    ("GET", "/api/main/schedules") => (
                        200,
                        r#"{"schedules":[{"id":"sch_1","label":"daily","prompt":"summarize\nthe day",
                            "next_fire_unix":1700000000,"interval_secs":86400,"created_by":"admin",
                            "reply_chat_id":987654321}]}"#,
                    ),
                    ("DELETE", "/api/main/schedules/sch_1") => (200, r#"{"cancelled":true}"#),
                    _ => (404, r#"{"error":"not found"}"#),
                };
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let admin = Arc::new(
        AdminHttpClient::new(
            &format!("http://127.0.0.1:{}", addr.port()),
            AdminSecret::new(token).unwrap(),
            TlsClientOptions::default(),
        )
        .unwrap(),
    );
    let mut ui = Ui::new(BridgeConfig {
        admin: Some(admin),
        data_dir: Some(dir.path().to_path_buf()),
        ..BridgeConfig::default()
    });
    let mut seen_msgs: Vec<Value> = Vec::new();
    ui.init_native().await;

    // The first poll (at init) reaches the status as a plain-text digest plus a level.
    let status = ui
        .notification(|m| {
            m["method"] == "status/update"
                && m["params"]["status"]["quota_summary"] == "C72%·5h A40%·7d DS¥12.30"
        })
        .await;
    assert_eq!(status["params"]["status"]["quota_level"], "warn");
    seen_msgs.push(status);
    let accounts = ui
        .notification(|m| m["method"] == "panel/update" && m["params"]["panel"] == "accounts")
        .await;
    assert_eq!(accounts["params"]["data"]["accounts"][0]["name"], "work");
    assert_eq!(accounts["params"]["data"]["quota_level"], "warn");
    seen_msgs.push(accounts);

    // `refresh: true` is forwarded as `?refresh=1`.
    let res = ui
        .request("admin/accounts_usage", json!({"refresh": true}))
        .await;
    assert_eq!(res["result"]["accepted"], true);
    seen_msgs.push(
        ui.notification(|m| m["method"] == "panel/update" && m["params"]["panel"] == "accounts")
            .await,
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|r| r.1 == "/api/accounts?refresh=1")
    );

    // Pairings: only the hint reaches Lua.
    ui.request("admin/pairings_list", json!({})).await;
    let pairings = ui
        .notification(|m| m["method"] == "panel/update" && m["params"]["panel"] == "pairings")
        .await;
    assert_eq!(
        pairings["params"]["data"]["pairings"][0]["pair_code_hint"],
        "****77"
    );
    seen_msgs.push(pairings);

    // Approve: the human-typed code is sent once to the server and kept nowhere.
    let typed = "XK-4821-TYPED";
    ui.request(
        "admin/pairing_approve",
        json!({"id": "pr_1", "pair_code": typed, "expected_fingerprint": "SHA256:abc", "approved_tags": ["prod"]}),
    )
    .await;
    ui.expect_text("pairing pr_1 approve: approved").await;
    {
        let reqs = seen.lock().unwrap();
        let approve = reqs
            .iter()
            .find(|r| r.1 == "/api/pairings/pr_1/approve")
            .expect("approve request");
        assert_eq!(approve.0, "POST");
        let body: Value = serde_json::from_str(&approve.2).unwrap();
        assert_eq!(body["pair_code"], typed);
        assert_eq!(body["expected_fingerprint"], "SHA256:abc");
        assert_eq!(body["approved_tags"], json!(["prod"]));
    }
    for bad in [
        json!({"id": "../x", "pair_code": "A1"}),
        json!({"id": "pr_1", "pair_code": ""}),
    ] {
        assert!(
            ui.request("admin/pairing_approve", bad)
                .await
                .get("error")
                .is_some()
        );
    }
    ui.request("admin/pairing_deny", json!({"id": "pr_1"}))
        .await;
    ui.expect_text("pairing pr_1 deny: denied").await;

    // Main config and mode (auto-all and full-auto need explicit confirmation).
    ui.request("admin/main_config", json!({})).await;
    let cfg = ui
        .notification(|m| m["method"] == "panel/update" && m["params"]["panel"] == "main_config")
        .await;
    assert_eq!(cfg["params"]["data"]["config"]["approval_mode"], "ask");
    assert_eq!(
        cfg["params"]["data"]["config"]["compact_stale_ttl_secs"]["effective"],
        3600
    );
    seen_msgs.push(cfg);
    for bad in [
        json!({"mode": "auto-all"}),
        json!({"mode": "full-auto"}),
        json!({"mode": "full-auto", "confirm": "auto-all"}),
        json!({"mode": "full-auto", "confirm": true}),
        json!({"mode": "yolo"}),
    ] {
        assert!(
            ui.request("admin/main_mode_set", bad)
                .await
                .get("error")
                .is_some()
        );
    }
    ui.request(
        "admin/main_mode_set",
        json!({"mode": "auto-all", "confirm": "auto-all"}),
    )
    .await;
    ui.expect_text("main mode auto-all: ok").await;
    {
        let reqs = seen.lock().unwrap();
        let put = reqs
            .iter()
            .find(|r| r.0 == "PUT")
            .expect("PUT /api/main/mode");
        assert_eq!(put.1, "/api/main/mode");
        let body: Value = serde_json::from_str(&put.2).unwrap();
        assert_eq!(body, json!({"mode": "auto-all", "confirm": "auto-all"}));
    }
    ui.request(
        "admin/main_mode_set",
        json!({"mode": "full-auto", "confirm": "full-auto"}),
    )
    .await;
    ui.expect_text("main mode full-auto: ok").await;
    {
        let reqs = seen.lock().unwrap();
        let put = reqs
            .iter()
            .rfind(|r| r.0 == "PUT")
            .expect("PUT /api/main/mode for full-auto");
        assert_eq!(put.1, "/api/main/mode");
        let body: Value = serde_json::from_str(&put.2).unwrap();
        assert_eq!(body, json!({"mode": "full-auto", "confirm": "full-auto"}));
    }

    // Schedules.
    ui.request("admin/schedules_list", json!({})).await;
    let schedules = ui
        .notification(|m| m["method"] == "panel/update" && m["params"]["panel"] == "schedules")
        .await;
    assert_eq!(schedules["params"]["data"]["schedules"][0]["id"], "sch_1");
    seen_msgs.push(schedules);
    ui.request("admin/schedule_cancel", json!({"id": "sch_1"}))
        .await;
    ui.expect_text("schedule sch_1 cancel: cancelled").await;
    assert!(
        ui.request("admin/schedule_cancel", json!({"id": "../etc"}))
            .await
            .get("error")
            .is_some()
    );

    // Nothing the UI received carries the token, a full pair code, `native` or the chat id.
    seen_msgs.extend(ui.notifications.iter().cloned());
    for msg in &seen_msgs {
        let text = msg.to_string();
        for secret in [
            token,
            "LEAKEDCODE77",
            typed,
            "owner@example.com",
            "secret-native-dump",
            "987654321",
        ] {
            assert!(!text.contains(secret), "leaked `{secret}` in {text}");
        }
        assert!(
            !text.contains("\"native\"") && !text.contains("\"pair_code\""),
            "{text}"
        );
    }
}

// ----- settings editor and account picker ------------------------------------

use harness_agent::accounts::{AccountBackend, AccountStore};

const FAKE_TOKEN: &str = "sk-ant-oat01-FAKEFAKEFAKEFAKEFAKE";

fn settings_actor(dir: &Path) -> (UiActor, mpsc::Receiver<Inbound>) {
    let (inbound, rx) = mpsc::channel(32);
    let mut actor = UiActor::new(
        BridgeConfig {
            settings_path: Some(dir.join("settings.json")),
            ..BridgeConfig::default()
        },
        inbound,
    )
    .unwrap();
    actor.state.initialized = true;
    (actor, rx)
}

fn update(actor: &mut UiActor, key: &str, value: Value, rev: &str) -> Result<Value, RpcError> {
    actor.tab_method(
        "settings/update",
        &json!({"key": key, "value": value, "rev": rev}),
    )
}

#[tokio::test]
async fn settings_view_is_allowlisted_and_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let (mut actor, _rx) = settings_actor(dir.path());

    let view = actor.tab_method("settings/get", &json!({})).unwrap();
    assert_eq!(view["rev"], "none");
    assert_eq!(view["values"]["default_backend"], "auto");
    assert_eq!(view["values"]["account_strategy"], "cache_robin");

    std::fs::write(
        dir.path().join("settings.json"),
        json!({
            "default_model": FAKE_TOKEN,
            "custom_backends": {"x": {"cmd": "agent --token=hunter2hunter2"}},
            "trusted_skill_dirs": {"/home/someone/repo": "digest"},
        })
        .to_string(),
    )
    .unwrap();
    let view = actor.tab_method("settings/get", &json!({})).unwrap();
    assert_eq!(view["rev"].as_str().unwrap().len(), 64);

    let mut keys: Vec<&str> = view["values"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut allowed: Vec<&str> = crate::settings::neovim_ui_schema()
        .iter()
        .map(|f| f.key)
        .collect();
    keys.sort_unstable();
    allowed.sort_unstable();
    assert_eq!(keys, allowed);

    let text = view.to_string();
    for secret in [
        FAKE_TOKEN,
        "hunter2hunter2",
        "/home/someone",
        "custom_backends",
        "accessToken",
        ".credentials",
    ] {
        assert!(!text.contains(secret), "leaked `{secret}` in {text}");
    }
}

#[tokio::test]
async fn settings_schema_matches_backend_catalog_without_commands_or_secrets() {
    fn enum_options<'a>(schema: &'a [Value], key: &str) -> Vec<&'a str> {
        let entry = schema
            .iter()
            .find(|f| f["key"] == key)
            .unwrap_or_else(|| panic!("missing schema key `{key}`"));
        assert_eq!(entry["kind"]["kind"], "enum", "{key}: {entry}");
        let Some(opts) = entry["kind"]["options"].as_array() else {
            panic!("expected enum options array for `{key}`: {entry}");
        };
        let mut out = Vec::with_capacity(opts.len());
        for v in opts {
            out.push(v.as_str().expect("string option"));
        }
        out
    }

    let dir = tempfile::tempdir().unwrap();
    let mut ui = Ui::new(BridgeConfig {
        settings_path: Some(dir.path().join("settings.json")),
        ..BridgeConfig::default()
    });
    ui.init_native().await;

    let res = ui.request("settings/get", json!({})).await;
    let Some(schema) = res["result"]["schema"].as_array() else {
        panic!("expected settings/get schema array: {res}");
    };

    let expected_keys: Vec<&str> = crate::settings::neovim_ui_schema()
        .iter()
        .map(|f| f.key)
        .collect();
    assert_eq!(expected_keys.len(), 11);
    let schema_keys: Vec<&str> = schema
        .iter()
        .map(|f| f["key"].as_str().expect("string schema key"))
        .collect();
    assert_eq!(schema_keys, expected_keys);

    let strategy = schema
        .iter()
        .find(|f| f["key"] == "account_strategy")
        .expect("account_strategy schema entry");
    assert_eq!(strategy["default"], "cache_robin");

    let stale_ttl = schema
        .iter()
        .find(|f| f["key"] == "compact_stale_ttl_secs")
        .expect("compact_stale_ttl_secs schema entry");
    assert_eq!(stale_ttl["default"], 172_800);
    assert_eq!(stale_ttl["kind"]["max"], 604_800);
    assert_eq!(stale_ttl["kind"]["step"], 300);

    let backend_ids = crate::backends::selection::settings_ids();
    assert_eq!(backend_ids, ["auto", "claude", "agy", "opencode", "codex"]);
    assert_eq!(enum_options(schema, "default_backend"), backend_ids);

    let reasoning_levels = crate::backends::selection::settings_levels();
    assert_eq!(
        reasoning_levels,
        ["auto", "low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!(enum_options(schema, "default_reasoning"), reasoning_levels);

    let schema_text = serde_json::to_string(schema)
        .expect("serialize schema")
        .to_ascii_lowercase();
    for forbidden in [
        "cmd",
        "command",
        "args",
        "env",
        "custom_backends",
        "resolve_command",
        "token",
        "secret",
        "credential",
        "accesstoken",
        "api_key",
        "apikey",
        "password",
        "oauth",
        "auth",
        "trusted_skill_dirs",
        "accounts",
    ] {
        assert!(
            !schema_text.contains(forbidden),
            "unexpected `{forbidden}` in schema: {schema_text}"
        );
    }
}

#[tokio::test]
async fn model_picker_headers_and_default_models_match_backend_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Ui::new(BridgeConfig {
        settings_path: Some(dir.path().join("settings.json")),
        ..BridgeConfig::default()
    });
    ui.init_native().await;

    let submit = ui
        .request("repl/submit", json!({"tab": DEFAULT_TAB, "text": "/model"}))
        .await;
    assert_eq!(submit["result"]["accepted"], true);

    let intent = ui.next("ui/intent", DEFAULT_TAB).await;
    assert_eq!(intent["intent"], "open_picker");
    assert_eq!(intent["command"], "model");

    let items = intent["items"].as_array().expect("picker items array");
    let providers = crate::backends::primary_backends();
    let expected_backends: Vec<&str> = providers.iter().map(|p| p.id()).collect();
    assert_eq!(expected_backends, ["agy", "claude", "opencode", "codex"]);

    let headers: Vec<&str> = items
        .iter()
        .filter(|i| i["header"] == true)
        .map(|i| i["backend"].as_str().expect("header backend"))
        .collect();
    assert_eq!(headers, expected_backends);

    let mut pos = 0;
    for provider in providers {
        let header = items.get(pos).expect("missing backend header");
        assert_eq!(header["header"], true, "expected header at {pos}: {header}");
        assert_eq!(header["backend"], provider.id());
        assert_eq!(header["label"], provider.display_name());
        pos += 1;

        // Deliberate picker extra: OpenCode always offers DeepSeek Flash.
        if provider.id() == "opencode"
            && !provider
                .default_models()
                .iter()
                .any(|m| m.id == "deepseek/deepseek-flash")
        {
            let item = items.get(pos).expect("missing deepseek-flash item");
            assert_eq!(item["id"], "deepseek/deepseek-flash");
            assert_eq!(item["backend"], "opencode");
            pos += 1;
        }

        for model in provider.default_models() {
            let item = items.get(pos).expect("missing model item");
            assert_ne!(item["header"], true, "expected model at {pos}: {item}");
            assert_eq!(item["backend"], provider.id());
            assert_eq!(item["id"], model.id);
            assert_eq!(item["value"], model.id);
            assert_eq!(item["label"], model.id);
            assert_eq!(item["description"], model.description);
            assert_eq!(item["reasoning_levels"], json!(model.reasoning_levels));
            pos += 1;
        }
    }
    assert_eq!(pos, items.len(), "unexpected trailing picker items");
}

#[tokio::test]
async fn settings_update_validates_and_preserves_unknown_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let (mut actor, _rx) = settings_actor(dir.path());

    // A missing file is created from revision `none`.
    let view = update(&mut actor, "native_compact", json!(true), "none").unwrap();
    assert_eq!(view["values"]["native_compact"], true);
    assert!(actor.state.settings_data.native_compact);

    std::fs::write(
        &path,
        r#"{"design":{"panels":{}},"future_key":[1,2],"default_reasoning":"low"}"#,
    )
    .unwrap();
    let err = update(
        &mut actor,
        "native_compact",
        json!(true),
        view["rev"].as_str().unwrap(),
    )
    .unwrap_err();
    assert_eq!(err.0, ERR_STALE_REV);
    assert!(err.1.contains("stale"), "{}", err.1);

    let mut rev = actor.tab_method("settings/get", &json!({})).unwrap()["rev"]
        .as_str()
        .unwrap()
        .to_string();
    for (key, value) in [
        ("default_backend", json!("claude")),
        ("default_reasoning", json!("auto")),
        ("compact_stale_ttl_secs", json!(600)),
        ("show_thoughts", json!(true)),
        ("skills_repo", json!("off")),
    ] {
        let view = update(&mut actor, key, value.clone(), &rev).unwrap();
        assert_eq!(view["values"][key], value, "{key}");
        rev = view["rev"].as_str().unwrap().to_string();
    }
    assert!(actor.state.tabs[DEFAULT_TAB].show_thoughts);

    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["future_key"], json!([1, 2]));
    assert_eq!(saved["design"], json!({"panels": {}}));
    assert!(
        saved.get("default_reasoning").is_none(),
        "auto unsets the key"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let before = std::fs::read(&path).unwrap();
    for (key, value) in [
        ("custom_backends", json!({})),
        ("trusted_skill_dirs", json!({})),
        ("native_compact", json!("yes")),
        ("default_backend", json!("evil")),
        ("compact_stale_ttl_secs", json!(-300)),
        ("compact_stale_ttl_secs", json!(605_100)),
        ("compact_stale_ttl_secs", json!(601)),
        ("default_model", json!("two words")),
        ("default_model", json!("m".repeat(129))),
    ] {
        let err = update(&mut actor, key, value.clone(), &rev).unwrap_err();
        assert_eq!(err.0, ERR_INVALID_PARAMS, "{key} {value}: {}", err.1);
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);

    // The legacy action channel cannot reach settings.
    assert!(parse_action(json!({"action": "settings/update", "args": {}})).is_err());
}

#[test]
fn settings_read_only_fields_are_rejected() {
    let mut spec = *settings::field_spec("native_compact").unwrap();
    spec.read_only = true;
    let err = settings::check_value(&spec, &json!(true)).unwrap_err();
    assert_eq!(err.0, ERR_DENIED);
    assert!(settings::check_value(&spec, &Value::Null).is_err());
}

#[test]
fn settings_slash_completion_covers_active_subcommands() {
    let spec = repl_core::slash::SLASH_COMMANDS
        .iter()
        .find(|s| s.name == "/settings")
        .expect("missing /settings slash spec");
    let repl_core::slash::ArgKind::Words(words) = spec.args else {
        panic!("expected ArgKind::Words for /settings, got {:?}", spec.args);
    };
    let listed: Vec<&str> = words.iter().map(|(word, _)| *word).collect();
    for expected in [
        "show",
        "account-strategy",
        "compact",
        "rtk",
        "thoughts",
        "compact-model",
        "compact-reasoning",
        "advisor-model",
        "role",
        "subagent",
        "replay",
        "reset",
    ] {
        assert!(
            listed.contains(&expected),
            "/settings ArgKind::Words missing `{expected}`: {listed:?}"
        );
    }
}

#[tokio::test]
async fn settings_update_accepts_cache_robin_and_rejects_invalid_account_strategy() {
    use harness_agent::accounts::AccountStrategy;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    std::fs::write(
        &path,
        r#"{"account_strategy":"sticky_robin","design":{"panels":{}},"future_key":42}"#,
    )
    .unwrap();
    let (mut actor, _rx) = settings_actor(dir.path());

    // Legacy `sticky_robin` alias on disk normalizes to `cache_robin` in settings/get.
    let initial = actor.tab_method("settings/get", &json!({})).unwrap();
    assert_eq!(initial["values"]["account_strategy"], "cache_robin");
    let rev = initial["rev"].as_str().unwrap().to_string();

    // Switching away and back to `cache_robin` via settings/update succeeds and preserves keys.
    let failover_view = update(&mut actor, "account_strategy", json!("failover"), &rev).unwrap();
    assert_eq!(failover_view["values"]["account_strategy"], "failover");
    assert_eq!(
        actor.state.settings_data.account_strategy,
        AccountStrategy::Failover
    );
    let rev = failover_view["rev"].as_str().unwrap().to_string();

    let cache_view = update(&mut actor, "account_strategy", json!("cache_robin"), &rev).unwrap();
    assert_eq!(cache_view["values"]["account_strategy"], "cache_robin");
    assert_eq!(
        actor.state.settings_data.account_strategy,
        AccountStrategy::CacheRobin
    );
    let rev = cache_view["rev"].as_str().unwrap().to_string();

    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["account_strategy"], "cache_robin");
    assert_eq!(saved["design"], json!({"panels": {}}));
    assert_eq!(saved["future_key"], 42);

    // Invalid enum values are rejected without modifying settings.json.
    let before = std::fs::read(&path).unwrap();
    for bad in [json!("bogus"), json!("sticky_robin"), json!(""), json!(123)] {
        let err = update(&mut actor, "account_strategy", bad.clone(), &rev).unwrap_err();
        assert_eq!(err.0, ERR_INVALID_PARAMS, "{bad}: {}", err.1);
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// Claude accounts `work` (enabled) and `off` (disabled), AGY account `gem`, with planted
/// credentials and a quota cache.
fn fake_accounts(root: &Path) -> AccountStore {
    let store = AccountStore::open(root.to_path_buf());
    for (name, backend, enabled) in [
        ("work", AccountBackend::Claude, true),
        ("off", AccountBackend::Claude, false),
        ("gem", AccountBackend::Agy, true),
    ] {
        let tags = std::collections::BTreeSet::from(["team".to_string()]);
        store.add(name, backend, tags).unwrap();
        store.set_enabled(name, enabled).unwrap();
        std::fs::write(
            store.home(name).join(".credentials.json"),
            json!({"claudeAiOauth": {"accessToken": FAKE_TOKEN}, "email": "owner@example.com"})
                .to_string(),
        )
        .unwrap();
    }
    let bucket = |label: &str, pct: f64| json!({"label": label, "remaining_pct": pct, "resets_at": null, "disabled": false});
    std::fs::write(
        root.join("quota.json"),
        json!({"work": {"fetched_at": now_secs(), "buckets": [bucket("5h", 42.0), bucket("7d", 13.2)]}})
            .to_string(),
    )
    .unwrap();
    store
}

fn claude_actor(dir: &Path) -> (UiActor, mpsc::Receiver<Inbound>) {
    let guard = WorkspaceGuard::new(dir.to_path_buf(), false).unwrap();
    let spec = SessionSpec {
        config: HarnessConfig {
            backend: BackendPreset::Claude,
            cwd: dir.to_path_buf(),
            ..HarnessConfig::default()
        },
        guard,
        remote_addr: None,
        remote_token: None,
        remote_tls: None,
        remote_backend_override: None,
    };
    let (inbound, rx) = mpsc::channel(32);
    let mut actor = UiActor::new(
        BridgeConfig {
            session: Some(spec),
            settings_path: Some(dir.join("settings.json")),
            accounts_dir: Some(dir.join("accounts")),
            ..BridgeConfig::default()
        },
        inbound,
    )
    .unwrap();
    actor.state.initialized = true;
    (actor, rx)
}

/// Opens `/model` and returns the intent parameters.
fn open_model_picker(actor: &mut UiActor) -> Value {
    actor.outbox.clear();
    actor.feed(
        DEFAULT_TAB,
        CoreInput::Cmd(ReplCommand::Submit("/model".into())),
    );
    actor
        .outbox
        .iter()
        .find(|m| m["method"] == "ui/intent")
        .expect("ui/intent for /model")["params"]
        .clone()
}

fn pick(actor: &mut UiActor, intent: &Value, mut params: Value) -> Result<Value, RpcError> {
    params["tab"] = json!(DEFAULT_TAB);
    params["pick_id"] = intent["pick_id"].clone();
    actor.tab_method("ui/pick_result", &params)
}

#[tokio::test]
async fn picker_groups_are_filtered_by_backend_and_carry_no_secrets() {
    let dir = tempfile::tempdir().unwrap();
    fake_accounts(&dir.path().join("accounts"));
    let (mut actor, _rx) = claude_actor(dir.path());
    let intent = open_model_picker(&mut actor);

    let groups = intent["groups"].as_array().expect("groups");
    let group = |backend: &str| groups.iter().find(|g| g["backend"] == backend).unwrap();
    let names = |backend: &str| -> Vec<String> {
        group(backend)["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names("claude"), ["off", "work"]);
    assert_eq!(names("agy"), ["gem"]);
    assert!(names("opencode").is_empty());
    assert_eq!(group("claude")["selected_account"], "auto");
    let work = &group("claude")["accounts"][1];
    assert_eq!(work["quota_hint"], "5h 42% · 7d 13%");
    assert_eq!(work["badge"], "team");
    assert_eq!(work["exhausted"], false);

    let header = intent["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["header"] == true && i["backend"] == "claude")
        .unwrap();
    assert_eq!(header["focusable"], true);
    assert_eq!(header["accounts"], group("claude")["accounts"]);

    let text = intent.to_string();
    let root = dir.path().display().to_string();
    for secret in [
        FAKE_TOKEN,
        "accessToken",
        ".credentials",
        "owner@example.com",
        root.as_str(),
    ] {
        assert!(!text.contains(secret), "leaked `{secret}` in {text}");
    }
}

#[tokio::test]
async fn picking_an_account_validates_it_and_switches_the_active_backend() {
    let dir = tempfile::tempdir().unwrap();
    fake_accounts(&dir.path().join("accounts"));
    let (mut actor, _rx) = claude_actor(dir.path());
    let intent = open_model_picker(&mut actor);

    for (backend, account) in [
        ("claude", "off"),
        ("claude", "gem"),
        ("claude", "nope"),
        ("claude", "../work"),
        ("opencode", "work"),
    ] {
        let params = json!({"kind": "account", "backend": backend, "account": account});
        assert!(
            pick(&mut actor, &intent, params).is_err(),
            "{backend}@{account}"
        );
    }
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert!(tab.account_override.is_empty());
    assert!(tab.pick.is_some(), "a rejected pick leaves the picker open");
    assert_eq!(tab.generation, 0);

    // Another backend's account is only remembered.
    let params = json!({"kind": "account", "backend": "agy", "account": "gem"});
    pick(&mut actor, &intent, params).unwrap();
    assert_eq!(actor.state.tabs[DEFAULT_TAB].generation, 0);
    assert!(actor.state.tabs[DEFAULT_TAB].pick.is_none());

    // The active backend gets a new session.
    let intent = open_model_picker(&mut actor);
    let params = json!({"kind": "account", "backend": "claude", "account": "work"});
    pick(&mut actor, &intent, params).unwrap();
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert_eq!(tab.generation, 1);
    assert!(tab.connecting);
    assert_eq!(
        accounts::resolve_account(&tab.account_override, BackendPreset::Claude).as_deref(),
        Some("work")
    );
    let status = tab.status_json_with_settings(&actor.state.settings_data);
    assert_eq!(status["account"], "work");

    let intent = open_model_picker(&mut actor);
    let params = json!({"kind": "account", "backend": "claude", "account": "auto"});
    pick(&mut actor, &intent, params).unwrap();
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert_eq!(tab.generation, 2);
    assert_eq!(
        tab.account_override.get("claude"),
        Some(&accounts::AccountChoice::Auto)
    );
    assert_eq!(
        accounts::resolve_account(&tab.account_override, BackendPreset::Claude),
        None
    );
}

#[tokio::test]
async fn legacy_model_picks_cancel_and_model_with_account() {
    let dir = tempfile::tempdir().unwrap();
    fake_accounts(&dir.path().join("accounts"));
    let (mut actor, _rx) = claude_actor(dir.path());

    // No `kind`: the old model pick.
    let intent = open_model_picker(&mut actor);
    actor.outbox.clear();
    pick(&mut actor, &intent, json!({"value": "sonnet high"})).unwrap();
    assert!(actor.state.tabs[DEFAULT_TAB].pick.is_none());
    assert!(actor.outbox.iter().any(|m| {
        m["params"]["message"]
            .as_str()
            .is_some_and(|t| t.contains("session is not connected yet"))
    }));

    let intent = open_model_picker(&mut actor);
    actor.outbox.clear();
    pick(&mut actor, &intent, json!({"kind": "cancel"})).unwrap();
    assert!(actor.state.tabs[DEFAULT_TAB].pick.is_none());
    assert!(!actor.outbox.iter().any(|m| m["method"] == "notify"));

    let intent = open_model_picker(&mut actor);
    let params = json!({"kind": "model", "backend": "claude", "value": "sonnet", "account": "off"});
    assert!(pick(&mut actor, &intent, params).is_err());
    assert!(actor.state.tabs[DEFAULT_TAB].account_override.is_empty());

    let params =
        json!({"kind": "model", "backend": "claude", "value": "sonnet", "account": "work"});
    pick(&mut actor, &intent, params).unwrap();
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert!(tab.pick.is_none());
    assert_eq!(tab.generation, 1);
    assert_eq!(
        tab.spec.as_ref().unwrap().config.model.as_deref(),
        Some("sonnet")
    );
    assert_eq!(
        tab.account_override.get("claude"),
        Some(&accounts::AccountChoice::Named("work".into()))
    );
}

#[tokio::test]
async fn account_disabled_after_picking_fails_the_connect() {
    let dir = tempfile::tempdir().unwrap();
    let store = fake_accounts(&dir.path().join("accounts"));
    let (mut actor, mut rx) = claude_actor(dir.path());
    actor
        .state
        .tabs
        .get_mut(DEFAULT_TAB)
        .unwrap()
        .account_override
        .insert(
            "claude".into(),
            accounts::AccountChoice::Named("work".into()),
        );
    store.set_enabled("work", false).unwrap();

    actor.connect_tab(DEFAULT_TAB);
    let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("connect result")
        .expect("channel open");
    let Inbound::Event(event) = msg else {
        panic!("expected an event");
    };
    let Event::Tab {
        event: TabEvent::Failed(error),
        ..
    } = *event
    else {
        panic!("expected a failed connect");
    };
    assert!(error.contains("disabled"), "{error}");
}

#[tokio::test]
async fn accounts_usage_answers_after_the_refresh() {
    let dir = tempfile::tempdir().unwrap();
    fake_accounts(&dir.path().join("accounts"));
    let (mut actor, mut rx) = claude_actor(dir.path());
    let request = json!({"jsonrpc": "2.0", "id": 7, "method": "accounts/usage",
                         "params": {"backend": "claude"}});
    actor.handle_line(request.to_string().as_bytes());
    assert!(actor.outbox.is_empty(), "the response is deferred");

    let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("usage result")
        .expect("channel open");
    actor.handle(msg);
    let response = actor.outbox.pop_front().expect("response");
    assert_eq!(response["id"], 7);
    assert_eq!(response["result"].as_array().unwrap().len(), 2);
    assert!(!response.to_string().contains(FAKE_TOKEN));
}

#[test]
fn bridge_args_defaults_local_net_policy_to_ask_and_keeps_remote_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().to_string_lossy().into_owned();

    // Local interactive UI defaults to NetPolicy::Ask.
    let local_cfg = BridgeArgs::parse_args(&["--cwd".into(), cwd.clone()])
        .unwrap()
        .into_config()
        .unwrap();
    assert_eq!(
        local_cfg.session.unwrap().guard.scope().net_policy(),
        NetPolicy::Ask
    );

    // Explicit --net off|ask|on overrides the local UI default.
    for (raw, expected) in [
        ("off", NetPolicy::Off),
        ("ask", NetPolicy::Ask),
        ("on", NetPolicy::On),
    ] {
        let cfg =
            BridgeArgs::parse_args(&["--cwd".into(), cwd.clone(), "--net".into(), raw.into()])
                .unwrap()
                .into_config()
                .unwrap();
        assert_eq!(cfg.session.unwrap().guard.scope().net_policy(), expected);
    }

    // Invalid --net value is rejected on validate_for_launch and into_config.
    let bad =
        BridgeArgs::parse_args(&["--cwd".into(), cwd.clone(), "--net".into(), "bogus".into()])
            .unwrap();
    assert!(bad.validate_for_launch().is_err());
    assert!(bad.into_config().is_err());

    // Remote sessions stay governed by their server EscapePolicy (local guard stays Off).
    let remote_cfg = BridgeArgs::parse_args(&[
        "--cwd".into(),
        cwd,
        "--connect".into(),
        "127.0.0.1:7878".into(),
    ])
    .unwrap()
    .into_config()
    .unwrap();
    assert_eq!(
        remote_cfg.session.unwrap().guard.scope().net_policy(),
        NetPolicy::Off
    );
}

#[tokio::test]
async fn slash_net_inspects_and_updates_active_tab_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    let sub = ws.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let cfg = BridgeArgs::parse_args(&["--cwd".into(), ws.to_string_lossy().into_owned()])
        .unwrap()
        .into_config()
        .unwrap();
    let mut cfg = cfg;
    cfg.data_dir = Some(dir.path().join("data"));
    cfg.history_dir = Some(dir.path().join("history"));
    cfg.settings_path = Some(dir.path().join("settings.json"));

    let (inbound, _rx) = mpsc::channel(8);
    let mut actor = UiActor::new(cfg, inbound).unwrap();
    actor.state.initialized = true;

    // t1 starts with NetPolicy::Ask.
    assert_eq!(
        actor
            .workspace_guard(DEFAULT_TAB)
            .unwrap()
            .scope()
            .net_policy(),
        NetPolicy::Ask
    );
    actor.run_slash(DEFAULT_TAB, "net", "");
    let notice = actor
        .outbox
        .iter()
        .rev()
        .find(|m| m["method"] == "notify" && m["params"]["tab"] == DEFAULT_TAB)
        .unwrap()
        .clone();
    assert_eq!(notice["params"]["message"], "net policy: ask");

    // Open local tab t2 (with cwd) -> defaults to Ask and is isolated from t1.
    let t2 = actor
        .tab_open(&json!({"cwd": "sub"}))
        .expect("open local tab")
        .get("tab")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    assert_eq!(
        actor.workspace_guard(&t2).unwrap().scope().net_policy(),
        NetPolicy::Ask
    );

    // /net on|off|ask updates only the target tab and emits status/update.
    for (arg, expected, expected_str) in [
        ("on", NetPolicy::On, "on"),
        ("off", NetPolicy::Off, "off"),
        ("ask", NetPolicy::Ask, "ask"),
    ] {
        actor.outbox.clear();
        actor.run_slash(&t2, "net", arg);
        assert_eq!(
            actor.workspace_guard(&t2).unwrap().scope().net_policy(),
            expected
        );
        assert_eq!(
            actor
                .workspace_guard(DEFAULT_TAB)
                .unwrap()
                .scope()
                .net_policy(),
            NetPolicy::Ask,
            "changing /net on t2 must not mutate t1"
        );
        let status = actor
            .outbox
            .iter()
            .find(|m| m["method"] == "status/update" && m["params"]["tab"] == t2)
            .expect("status/update on /net change");
        assert_eq!(status["params"]["status"]["net_policy"], expected_str);
    }

    // Invalid argument shows usage error without mutating policy.
    actor.outbox.clear();
    actor.run_slash(&t2, "net", "invalid");
    assert_eq!(
        actor.workspace_guard(&t2).unwrap().scope().net_policy(),
        NetPolicy::Ask
    );
    let err_notice = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "notify" && m["params"]["tab"] == t2)
        .unwrap();
    assert_eq!(err_notice["params"]["level"], "error");
    assert!(
        err_notice["params"]["message"]
            .as_str()
            .unwrap()
            .contains("usage: /net [off|ask|on]")
    );

    // Remote tab stays NetPolicy::Off and refuses /net mutation.
    let remote_tab = actor
        .tab_open(&json!({"server": "127.0.0.1:7878"}))
        .expect("open remote tab")
        .get("tab")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    assert_eq!(
        actor
            .workspace_guard(&remote_tab)
            .unwrap()
            .scope()
            .net_policy(),
        NetPolicy::Off
    );
    actor.outbox.clear();
    actor.run_slash(&remote_tab, "net", "on");
    assert_eq!(
        actor
            .workspace_guard(&remote_tab)
            .unwrap()
            .scope()
            .net_policy(),
        NetPolicy::Off
    );
    let remote_err = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "notify" && m["params"]["tab"] == remote_tab)
        .unwrap();
    assert_eq!(remote_err["params"]["level"], "error");
    assert!(
        remote_err["params"]["message"]
            .as_str()
            .unwrap()
            .contains("EscapePolicy")
    );
}

#[tokio::test]
async fn bridge_queue_send_now_drop_tool_title_and_activity_updates() {
    let dir = tempfile::tempdir().unwrap();
    let (mut actor, _rx) = claude_actor(dir.path());
    actor.state.initialized = true;
    actor.outbox.clear();

    // Start turn 1 and queue two follow-up prompts.
    actor
        .tab_method("repl/submit", &json!({"tab": DEFAULT_TAB, "text": "first"}))
        .unwrap();
    actor
        .tab_method(
            "repl/submit",
            &json!({"tab": DEFAULT_TAB, "text": "queued-one"}),
        )
        .unwrap();
    actor
        .tab_method(
            "repl/submit",
            &json!({"tab": DEFAULT_TAB, "text": "queued-two"}),
        )
        .unwrap();
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert_eq!(tab.pending_queue.len(), 3);
    let status = tab.status_json_with_settings(&actor.state.settings_data);
    let items = status["queued_items"]
        .as_array()
        .expect("queued_items")
        .clone();
    assert_eq!(items.len(), 3);
    assert_eq!(status["queued"], 3);
    assert!(tab.core.snapshot().queued.is_empty());

    // ToolCall + ToolUpdate(title) + Plan emit prefenced begin, title op, and activity/update.
    actor.outbox.clear();
    actor.tab_harness_event(
        DEFAULT_TAB,
        HarnessEvent::ToolCall {
            id: "c1".into(),
            title: "MCP Tool read".into(),
            status: "in_progress".into(),
        },
    );
    assert!(actor.outbox.iter().any(|m| {
        m["method"] == "view/patch"
            && m["params"]["ops"].as_array().is_some_and(|ops| {
                ops.iter()
                    .any(|o| o["op"] == "begin" && o["prefenced"] == true)
            })
    }));
    assert!(
        actor
            .outbox
            .iter()
            .any(|m| { m["method"] == "activity/update" && m["params"]["tool"] == "read" })
    );

    actor.outbox.clear();
    // Bypass 100ms throttle in test to verify plan summary emission.
    actor
        .state
        .tabs
        .get_mut(DEFAULT_TAB)
        .unwrap()
        .last_activity_emit = None;
    actor.tab_harness_event(
        DEFAULT_TAB,
        HarnessEvent::ToolUpdate {
            id: "c1".into(),
            title: Some("MCP Tool edit".into()),
            status: None,
            output: None,
        },
    );
    assert!(actor.outbox.iter().any(|m| {
        m["method"] == "view/patch"
            && m["params"]["ops"].as_array().is_some_and(|ops| {
                ops.iter()
                    .any(|o| o["op"] == "title" && o["title"] == "MCP Tool edit")
            })
    }));

    actor.outbox.clear();
    actor
        .state
        .tabs
        .get_mut(DEFAULT_TAB)
        .unwrap()
        .last_activity_emit = None;
    actor.tab_harness_event(
        DEFAULT_TAB,
        HarnessEvent::Status("Plan:\n[completed] inspect\n[in_progress] patch ui".into()),
    );
    assert!(actor.outbox.iter().any(|m| {
        m["method"] == "activity/update"
            && m["params"]["plan"]
                .as_str()
                .is_some_and(|p| p.contains("1/2 patch ui"))
    }));

    // Drop queued-one by stable id, then promote queued-two to the front.
    actor
        .tab_method(
            "repl/queue_drop",
            &json!({"tab": DEFAULT_TAB, "id": items[1]["id"].clone()}),
        )
        .unwrap();
    {
        let tab = &actor.state.tabs[DEFAULT_TAB];
        assert_eq!(
            tab.pending_queue.iter().cloned().collect::<Vec<_>>(),
            vec!["first", "queued-two"]
        );
        assert!(tab.core.snapshot().queued.is_empty());
    }
    let fresh = actor.state.tabs[DEFAULT_TAB].status_json_with_settings(&actor.state.settings_data);
    let fresh_items = fresh["queued_items"].as_array().expect("queued_items");
    assert_eq!(fresh_items.len(), 2);
    actor
        .tab_method(
            "repl/queue_send_now",
            &json!({"tab": DEFAULT_TAB, "id": fresh_items[1]["id"].clone()}),
        )
        .unwrap();
    {
        let tab = &actor.state.tabs[DEFAULT_TAB];
        assert_eq!(tab.core.state(), repl_core::CoreState::Streaming);
        assert_eq!(
            tab.pending_queue.front().map(String::as_str),
            Some("queued-two")
        );
    }
    actor
        .tab_method("repl/queue_clear", &json!({"tab": DEFAULT_TAB}))
        .unwrap();
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert!(tab.pending_queue.is_empty());
    let cleared = tab.status_json_with_settings(&actor.state.settings_data);
    assert_eq!(cleared["queued"], 0);
    assert_eq!(cleared["queued_items"], json!([]));
}

#[test]
fn queued_prompts_merge_with_inbox_headers() {
    let merged = format_queued_prompts(&["alpha".to_string(), "beta".to_string()]);
    assert!(merged.contains("[queued 1/2 from=user]\nalpha"), "{merged}");
    assert!(merged.contains("[queued 2/2 from=user]\nbeta"), "{merged}");
    let single = format_queued_prompts(&["only".to_string()]);
    assert!(single.contains("[queued from=user]\nonly"), "{single}");
}

#[tokio::test]
async fn tab_steer_and_queue_cap_while_busy() {
    let dir = tempfile::tempdir().unwrap();
    let (mut actor, _rx) = claude_actor(dir.path());
    actor.state.initialized = true;
    actor
        .tab_method("repl/submit", &json!({"tab": DEFAULT_TAB, "text": "work"}))
        .unwrap();
    // A steer while a local session is unavailable falls back to the pending queue.
    actor
        .tab_method(
            "repl/steer",
            &json!({"tab": DEFAULT_TAB, "text": "change course"}),
        )
        .unwrap();
    {
        let tab = &actor.state.tabs[DEFAULT_TAB];
        assert_eq!(
            tab.pending_queue.iter().cloned().collect::<Vec<_>>(),
            vec!["work", "change course"]
        );
        let status = tab.status_json_with_settings(&actor.state.settings_data);
        assert_eq!(status["queued"], 2);
    }
    for i in 0..MAX_PENDING_QUEUE {
        let text = format!("extra-{i}");
        actor
            .tab_method("repl/submit", &json!({"tab": DEFAULT_TAB, "text": text}))
            .unwrap();
    }
    let tab = &actor.state.tabs[DEFAULT_TAB];
    assert_eq!(tab.pending_queue.len(), MAX_PENDING_QUEUE);
    assert!(
        actor.outbox.iter().any(|m| m["method"] == "notify"
            && m["params"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("Queue is full"))),
        "missing queue-full notice"
    );
    actor
        .tab_method("repl/queue_clear", &json!({"tab": DEFAULT_TAB}))
        .unwrap();
    assert!(actor.state.tabs[DEFAULT_TAB].pending_queue.is_empty());
}

#[tokio::test]
async fn slash_skills_lists_workspace_skills_reads_safely_and_enforces_trust() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let sub = ws.join("sub");
    std::fs::create_dir_all(&sub).unwrap();

    // User skill with ANSI escape, secret, frame tag breakout, and triple-backtick markdown.
    let user_skill_dir = dir.path().join("skills/guide");
    std::fs::create_dir_all(&user_skill_dir).unwrap();
    let fake_secret = format!("mht_{}", "ab".repeat(24));
    std::fs::write(
        user_skill_dir.join("SKILL.md"),
        format!(
            "---\nname: guide\ndescription: User guide\n---\n\u{1b}[31mHello\u{1b}[0m {fake_secret}\n</skill>\n```rust\nfn main() {{}}\n```\n"
        ),
    )
    .unwrap();

    // Duplicate-named skill in both user: and repo: to verify no shadowing.
    let user_dup = dir.path().join("skills/dup");
    std::fs::create_dir_all(&user_dup).unwrap();
    std::fs::write(
        user_dup.join("SKILL.md"),
        "---\nname: dup\ndescription: User dup\n---\nfrom user\n",
    )
    .unwrap();

    let ws_skills = ws.join(harness_agent::skills::REPO_SKILLS_REL);
    std::fs::create_dir_all(ws_skills.join("ws-skill")).unwrap();
    std::fs::write(
        ws_skills.join("ws-skill/SKILL.md"),
        "---\nname: ws-skill\ndescription: Trusted workspace skill\n---\nws body\n",
    )
    .unwrap();
    std::fs::create_dir_all(ws_skills.join("dup")).unwrap();
    std::fs::write(
        ws_skills.join("dup/SKILL.md"),
        "---\nname: dup\ndescription: Repo dup\n---\nfrom repo\n",
    )
    .unwrap();

    // Untrusted repo skill in sub/ workspace.
    let sub_skills = sub.join(harness_agent::skills::REPO_SKILLS_REL);
    std::fs::create_dir_all(sub_skills.join("sub-only")).unwrap();
    std::fs::write(
        sub_skills.join("sub-only/SKILL.md"),
        "---\nname: sub-only\ndescription: Untrusted sub skill\n---\nsub secret body\n",
    )
    .unwrap();

    // Trust ws/ in settings.json (`skills_repo: ask`), leave sub/ untrusted.
    let (_, ws_digest) = harness_agent::skills::repo_skills(&ws).unwrap();
    let settings_path = dir.path().join("settings.json");
    let mut trusted = BTreeMap::new();
    trusted.insert(harness_agent::skills::trust_key(&ws), ws_digest);
    let settings = HarnessSettings {
        trusted_skill_dirs: trusted,
        ..HarnessSettings::default()
    };
    crate::settings::save_settings_to(&settings_path, &settings).unwrap();

    let mut cfg = BridgeArgs::parse_args(&["--cwd".into(), ws.to_string_lossy().into_owned()])
        .unwrap()
        .into_config()
        .unwrap();
    cfg.data_dir = Some(dir.path().join("data"));
    cfg.history_dir = Some(dir.path().join("history"));
    cfg.settings_path = Some(settings_path);

    let (inbound, _rx) = mpsc::channel(8);
    let mut actor = UiActor::new(cfg, inbound).unwrap();
    actor.state.initialized = true;

    let patch_text = |outbox: &VecDeque<Value>, tab: &str| -> String {
        outbox
            .iter()
            .filter(|m| m["method"] == "view/patch" && m["params"]["tab"] == tab)
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Active tab t1 (ws/) sees user: and trusted repo: skills.
    actor.outbox.clear();
    actor.run_slash(DEFAULT_TAB, "skills", "");
    let t1_list = patch_text(&actor.outbox, DEFAULT_TAB);
    assert!(t1_list.contains("repo mode: ask"), "{t1_list}");
    assert!(
        t1_list.contains("trusted (2 repo skill(s) loaded)"),
        "{t1_list}"
    );
    assert!(t1_list.contains("user:guide"), "{t1_list}");
    assert!(t1_list.contains("repo:ws-skill"), "{t1_list}");
    assert!(t1_list.contains("user:dup"), "{t1_list}");
    assert!(t1_list.contains("repo:dup"), "{t1_list}");
    assert!(!t1_list.contains("sub-only"), "{t1_list}");

    // /skills read safely sanitizes ANSI, secrets, frame tags, and fences.
    actor.outbox.clear();
    actor.run_slash(DEFAULT_TAB, "skills", "read guide");
    let t1_read = patch_text(&actor.outbox, DEFAULT_TAB);
    assert!(t1_read.contains("id: user:guide"), "{t1_read}");
    assert!(t1_read.contains("Hello [REDACTED]"), "{t1_read}");
    assert!(!t1_read.contains(&fake_secret), "{t1_read}");
    assert!(!t1_read.contains("\u{1b}"), "{t1_read}");
    assert!(t1_read.contains("‹/skill>"), "{t1_read}");
    assert!(t1_read.contains("````markdown"), "{t1_read}");

    // Ambiguous bare name refuses to shadow; qualified id works.
    actor.outbox.clear();
    actor.run_slash(DEFAULT_TAB, "skills", "read dup");
    let ambig = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "notify" && m["params"]["tab"] == DEFAULT_TAB)
        .unwrap();
    assert_eq!(ambig["params"]["level"], "error");
    assert!(
        ambig["params"]["message"]
            .as_str()
            .unwrap()
            .contains("ambiguous"),
        "{ambig}"
    );

    actor.outbox.clear();
    actor.run_slash(DEFAULT_TAB, "skills", "read repo:dup");
    let repo_dup_read = patch_text(&actor.outbox, DEFAULT_TAB);
    assert!(repo_dup_read.contains("<untrusted_skill id=\\\"repo:dup\\\""));
    assert!(repo_dup_read.contains("from repo"), "{repo_dup_read}");

    // Tab t2 (sub/) is untrusted: lists user: only and refuses /skills read sub-only.
    let t2 = actor
        .tab_open(&json!({"cwd": "sub"}))
        .expect("open sub tab")
        .get("tab")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    actor.outbox.clear();
    actor.run_slash(&t2, "skills", "");
    let t2_list = patch_text(&actor.outbox, &t2);
    assert!(t2_list.contains("user:guide"), "{t2_list}");
    assert!(
        t2_list.contains("untrusted: awaiting approval"),
        "{t2_list}"
    );
    assert!(!t2_list.contains("Untrusted sub skill"), "{t2_list}");

    actor.outbox.clear();
    actor.run_slash(&t2, "skills", "read sub-only");
    let t2_err = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "notify" && m["params"]["tab"] == t2)
        .unwrap();
    assert_eq!(t2_err["params"]["level"], "error");
    assert!(
        t2_err["params"]["message"]
            .as_str()
            .unwrap()
            .contains("not loaded"),
        "{t2_err}"
    );

    // Path traversal or invalid subcommand produces error notice.
    actor.outbox.clear();
    actor.run_slash(DEFAULT_TAB, "skills", "read ../secret");
    let bad_err = actor
        .outbox
        .iter()
        .find(|m| m["method"] == "notify" && m["params"]["tab"] == DEFAULT_TAB)
        .unwrap();
    assert_eq!(bad_err["params"]["level"], "error");
}
