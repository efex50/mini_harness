//! R1/R2/R3 end to end: ctl forward, admin tunnel API, VNC WebSocket bridge and guacd adapter.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use mini_harness::admin::agent::{AdminAgent, AdminAgentConfig};
use mini_harness::admin::{AdminServerConfig, ShellRecording, serve_admin_with_listener};
use mini_harness::config::BackendPreset;
use mini_harness::fleet::ctl::{connect_ctl, forward_connections};
use mini_harness::fleet::proto::{
    FLEET_PROTO_VERSION, FleetServerConfig, Welcome, WorkerCaps, WorkerHello,
};
use mini_harness::fleet::server::FleetState;
use mini_harness::fleet::worker::run_worker;
use mini_harness::remote::{ServerConfig, serve_with_listener};
use mini_harness::rpc::RpcClient;
use mini_harness::worker_cli::WorkerArgs;

const ADMIN: &str = "tunnel-admin-secret";
const WORKER_TOKEN: &str = "tunnel-worker-secret";
const CTL_TOKEN: &str = "tunnel-ctl-secret";
const WAIT: Duration = Duration::from_secs(10);

struct Harness {
    state: Arc<FleetState>,
    admin: SocketAddr,
    fleet: SocketAddr,
    dir: tempfile::TempDir,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

async fn harness(guacd: Option<SocketAddr>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let fleet_cfg = FleetServerConfig {
        worker_token: Some(WORKER_TOKEN.into()),
        ctl_token: Some(CTL_TOKEN.into()),
        token_store_path: Some(dir.path().join("tokens.json")),
        heartbeat: Duration::from_secs(30),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg.clone(), None).unwrap());
    let fleet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fleet = fleet_listener.local_addr().unwrap();
    let server = ServerConfig {
        listen: fleet.to_string(),
        token: None,
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("cat".into()),
        allow_agent_tools: false,
        fleet: fleet_cfg,
        tls: None,
        idle_release: Duration::ZERO,
        remote_use_accounts: true,
        remote_allow_account_pin: true,
        ..Default::default()
    };
    let fleet_state = Arc::clone(&state);
    let fleet_task = tokio::spawn(async move {
        let _ = serve_with_listener(fleet_listener, server, fleet_state).await;
    });

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin = admin_listener.local_addr().unwrap();
    let cfg = AdminServerConfig {
        guacd_addr: guacd,
        listen: admin.to_string(),
        admin_token: Some(ADMIN.into()),
        extra_hosts: Vec::new(),
        tls: None,
        insecure_non_loopback: false,
        step_up_window: None,
        agent_cfg: AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("cat".into()),
            fleet_addr: fleet.to_string(),
            fleet_tls: None,
            autoapprove: false,
            ..AdminAgentConfig::default()
        },
        shell_recording: ShellRecording::Off,
        shell_record_input: false,
        rate_limit_rpm: None,
    };
    let core = state.admin_core();
    let agent = AdminAgent::new(core.clone(), cfg.agent_cfg.clone());
    let admin_task = tokio::spawn(async move {
        let _ = serve_admin_with_listener(admin_listener, cfg, core, agent).await;
    });
    Harness {
        state,
        admin,
        fleet,
        dir,
        tasks: vec![fleet_task, admin_task],
    }
}

#[derive(Parser)]
struct WorkerCli {
    #[command(flatten)]
    args: WorkerArgs,
}

async fn start_worker(h: &Harness, id: &str, extra: &[&str]) -> PathBuf {
    let log = h.dir.path().join(format!("{id}-access.jsonl"));
    let fleet = h.fleet.to_string();
    let cwd = h.dir.path().to_string_lossy().into_owned();
    let log_arg = log.to_string_lossy().into_owned();
    let mut argv = vec![
        "worker",
        fleet.as_str(),
        "--token",
        WORKER_TOKEN,
        "--id",
        id,
        "--cwd",
        cwd.as_str(),
        "--access-log-file",
        log_arg.as_str(),
    ];
    argv.extend_from_slice(extra);
    let cfg = WorkerCli::try_parse_from(argv)
        .unwrap()
        .args
        .into_config()
        .unwrap();
    // `run_worker` is not `Send`, so it gets its own thread and runtime.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _ = runtime.block_on(run_worker(cfg));
    });
    wait_for(|| h.state.worker(id).is_some()).await;
    log
}

async fn wait_for(mut cond: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition not reached");
}

async fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = stream.into_split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    addr
}

async fn http(h: &Harness, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut stream = TcpStream::connect(h.admin).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {ADMIN}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        h.admin,
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = String::new();
    tokio::time::timeout(WAIT, stream.read_to_string(&mut raw))
        .await
        .unwrap()
        .unwrap();
    let status = raw.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = raw.split_once("\r\n\r\n").unwrap().1;
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

type Ws = tokio_tungstenite::WebSocketStream<TcpStream>;

async fn ws_connect(h: &Harness, path: &str, origin: &str) -> Result<Ws, String> {
    let mut request = format!("ws://{}{path}", h.admin)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Origin", origin.parse().unwrap());
    let stream = TcpStream::connect(h.admin).await.unwrap();
    tokio::time::timeout(WAIT, tokio_tungstenite::client_async(request, stream))
        .await
        .unwrap()
        .map(|(ws, _)| ws)
        .map_err(|e| e.to_string())
}

async fn next_message(ws: &mut Ws) -> Message {
    tokio::time::timeout(WAIT, ws.next())
        .await
        .expect("ws timeout")
        .expect("ws closed")
        .expect("ws error")
}

async fn roundtrip(addr: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let (mut r, mut w) = TcpStream::connect(addr).await.unwrap().into_split();
    let data = payload.to_vec();
    let writer = tokio::spawn(async move {
        w.write_all(&data).await.unwrap();
        w
    });
    let mut got = vec![0; payload.len()];
    tokio::time::timeout(WAIT, r.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    drop(writer.await.unwrap());
    got
}

#[tokio::test]
async fn fleet_forward_relays_enforces_allowlist_and_admin_can_close() {
    let h = harness(None).await;
    let echo = echo_server().await;
    let allowed = echo.port().to_string();
    let log = start_worker(&h, "w-fwd", &["--allow-port-forward", &allowed]).await;

    let forward = |port: u16| {
        let fleet = h.fleet.to_string();
        async move {
            let (rpc, notifications, _) = connect_ctl(&fleet, Some(CTL_TOKEN.into()), None)
                .await
                .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let task = tokio::spawn(forward_connections(
                rpc,
                notifications,
                listener,
                "w-fwd".into(),
                port,
            ));
            (local, task)
        }
    };

    // Several credit windows worth of data, in both directions.
    let (local, task) = forward(echo.port()).await;
    let payload: Vec<u8> = (0..1_500_000u32).map(|i| (i % 251) as u8).collect();
    assert!(roundtrip(local, &payload).await == payload);
    wait_for(|| h.state.list_tunnels().is_empty()).await;

    // Admin list + close.
    let mut client = TcpStream::connect(local).await.unwrap();
    client.write_all(b"hello").await.unwrap();
    let mut got = [0u8; 5];
    client.read_exact(&mut got).await.unwrap();
    let (status, body) = http(&h, "GET", "/api/tunnels", None).await;
    assert_eq!(status, 200, "{body}");
    let tunnel = &body["tunnels"][0];
    assert_eq!(tunnel["worker"], "w-fwd");
    assert_eq!(tunnel["port"], echo.port());
    assert_eq!(tunnel["bytes_in"], 5);
    assert_eq!(tunnel["bytes_out"], 5);
    let path = format!("/api/tunnels/{}", tunnel["id"].as_str().unwrap());
    assert_eq!(http(&h, "DELETE", &path, None).await.0, 200);
    assert_eq!(http(&h, "DELETE", &path, None).await.0, 404);
    let n = tokio::time::timeout(WAIT, client.read(&mut got))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0, "client sees the close");
    task.abort();

    // A port outside the allowlist is refused by the worker and logged there.
    let (local, task) = forward(1).await;
    let mut client = TcpStream::connect(local).await.unwrap();
    let n = tokio::time::timeout(WAIT, client.read(&mut got))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0);
    task.abort();
    let entries = read_access_log(&log);
    for event in ["session_start", "session_end", "rejected"] {
        assert!(
            entries.iter().any(|e| e["event"] == event),
            "{event}: {entries:?}"
        );
    }

    let (status, body) = http(&h, "GET", "/api/audit?limit=50", None).await;
    assert_eq!(status, 200);
    let audit = body.to_string();
    for action in ["tunnel.open", "tunnel.close", "tunnel.kill"] {
        assert!(audit.contains(action), "{action}");
    }
}

fn read_access_log(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn vnc_ticket_is_single_use_origin_bound_and_relays_binary_frames() {
    let h = harness(None).await;
    let echo = echo_server().await;
    let allowed = echo.port().to_string();
    start_worker(&h, "w-vnc", &["--allow-port-forward", &allowed]).await;
    let origin = format!("http://{}", h.admin);
    let request = json!({ "worker": "w-vnc", "port": echo.port() });

    let (status, body) = http(&h, "POST", "/api/tunnels/vnc", Some(request.clone())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["expires_in"], 30);
    let path = body["ws_path"].as_str().unwrap().to_string();
    assert!(path.starts_with("/ws/tunnel?t="));
    let mut ws = ws_connect(&h, &path, &origin).await.unwrap();
    let payload: Vec<u8> = (0..60_000u32).map(|i| (i % 253) as u8).collect();
    for _ in 0..8 {
        ws.send(Message::Binary(payload.clone().into()))
            .await
            .unwrap();
        let mut got = Vec::new();
        while got.len() < payload.len() {
            match next_message(&mut ws).await {
                Message::Binary(data) => got.extend_from_slice(&data),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(got == payload);
    }
    assert!(ws_connect(&h, &path, &origin).await.is_err(), "replay");
    drop(ws);
    wait_for(|| h.state.list_tunnels().is_empty()).await;

    // A foreign Origin is refused.
    let (_, body) = http(&h, "POST", "/api/tunnels/vnc", Some(request.clone())).await;
    let path = body["ws_path"].as_str().unwrap().to_string();
    assert!(ws_connect(&h, &path, "http://evil.example").await.is_err());
    // A VNC ticket cannot be used on the RDP endpoint.
    let (_, body) = http(&h, "POST", "/api/tunnels/vnc", Some(request.clone())).await;
    let rdp_path = body["ws_path"]
        .as_str()
        .unwrap()
        .replace("/ws/tunnel", "/ws/rdp");
    assert!(ws_connect(&h, &rdp_path, &origin).await.is_err());

    // Recording is refused by the worker's default KVKK policy.
    let record = json!({ "worker": "w-vnc", "port": echo.port(), "record": true });
    let (_, body) = http(&h, "POST", "/api/tunnels/vnc", Some(record)).await;
    let path = body["ws_path"].as_str().unwrap().to_string();
    assert!(ws_connect(&h, &path, &origin).await.is_err());

    // POST /api/tunnels opens immediately and hands out an attach ticket.
    let (status, body) = http(&h, "POST", "/api/tunnels", Some(request)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.state.list_tunnels().len(), 1);
    let path = body["ws_path"].as_str().unwrap().to_string();
    let mut ws = ws_connect(&h, &path, &origin).await.unwrap();
    ws.send(Message::Binary(b"abc".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut ws).await,
        Message::Binary(b"abc".to_vec().into())
    );

    // RDP is off without --guacd-addr.
    let (status, _) = http(
        &h,
        "POST",
        "/api/tunnels/rdp",
        Some(json!({ "worker": "w-vnc" })),
    )
    .await;
    assert_eq!(status, 409);
}

/// A worker that accepts any tunnel and echoes its data, standing in for an RDP server.
async fn echo_worker(h: &Harness, id: &str) {
    let stream = TcpStream::connect(h.fleet).await.unwrap();
    let (read, mut write) = stream.into_split();
    let hello = WorkerHello {
        msg_type: "worker_hello".into(),
        proto: FLEET_PROTO_VERSION,
        token: Some(WORKER_TOKEN.into()),
        id: id.into(),
        nonce: "n".into(),
        version: "0".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        hostname: "h".into(),
        cwd: "/tmp".into(),
        tags: Vec::new(),
        permission: "auto-read".into(),
        allow_outside_workspace: false,
        caps: WorkerCaps::default(),
        auth_mode: None,
        pubkey: None,
        new_pubkey: None,
        worker_name: None,
    };
    let line = format!("{}\n", serde_json::to_string(&hello).unwrap());
    write.write_all(line.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(read);
    let mut welcome = String::new();
    tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut welcome)
        .await
        .unwrap();
    assert!(serde_json::from_str::<Welcome>(&welcome).unwrap().ok);
    let (rpc, mut requests, mut notifications) = RpcClient::spawn(reader, write);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(req) = requests.recv() => {
                    if req.method == "tunnel/open" {
                        assert_eq!(req.params["port"], 3389);
                    }
                    let _ = req.responder.ok(json!({})).await;
                }
                Some(n) = notifications.recv() => {
                    if n.method == "tunnel/data" {
                        let _ = rpc.notify("tunnel/data", n.params).await;
                    }
                }
                else => break,
            }
        }
    });
    wait_for(|| h.state.worker(id).is_some()).await;
}

#[tokio::test]
async fn rdp_adapter_splices_guacd_through_a_one_shot_loopback_listener() {
    let guacd = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let guacd_addr = guacd.local_addr().unwrap();
    let fake = tokio::spawn(async move {
        let (mut client, _) = guacd.accept().await.unwrap();
        let mut seen = String::new();
        let mut buf = [0u8; 4096];
        let mut read_until = async |client: &mut TcpStream, seen: &mut String, what: &str| {
            while !(seen.contains(what) && seen.ends_with(';')) {
                let n = client.read(&mut buf).await.unwrap();
                assert!(n > 0, "guacd peer closed");
                seen.push_str(std::str::from_utf8(&buf[..n]).unwrap());
            }
        };
        read_until(&mut client, &mut seen, "6.select,3.rdp;").await;
        client
            .write_all(b"4.args,8.hostname,4.port,8.username,8.password;")
            .await
            .unwrap();
        read_until(&mut client, &mut seen, "7.connect,").await;
        client.write_all(b"5.ready,2.id;").await.unwrap();
        let connect = &seen[seen.find("7.connect,").unwrap()..];
        let args: Vec<&str> = connect
            .trim_end_matches(';')
            .split(',')
            .map(|e| e.split_once('.').unwrap().1)
            .collect();
        assert_eq!(
            (args[1], args[3], args[4]),
            ("127.0.0.1", "alice", "pw-secret")
        );
        let splice: SocketAddr = format!("{}:{}", args[1], args[2]).parse().unwrap();
        let mut rdp = TcpStream::connect(splice).await.unwrap();
        rdp.write_all(b"x224").await.unwrap();
        let mut echoed = [0u8; 4];
        rdp.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"x224");
        assert!(
            TcpStream::connect(splice).await.is_err(),
            "one connection only"
        );
        client.write_all(b"4.sync,1.1;").await.unwrap();
        let _ = client.read(&mut [0u8; 64]).await;
    });

    let h = harness(Some(guacd_addr)).await;
    echo_worker(&h, "w-rdp").await;
    let origin = format!("http://{}", h.admin);
    let (status, body) = http(
        &h,
        "POST",
        "/api/tunnels/rdp",
        Some(json!({ "worker": "w-rdp" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let mut ws = ws_connect(&h, body["ws_path"].as_str().unwrap(), &origin)
        .await
        .unwrap();
    let connect = json!({ "username": "alice", "password": "pw-secret" }).to_string();
    ws.send(Message::Text(connect.into())).await.unwrap();
    let mut received = String::new();
    while !received.contains("4.sync,1.1;") {
        match next_message(&mut ws).await {
            Message::Text(text) => received.push_str(&text),
            other => panic!("unexpected {other:?}"),
        }
    }
    drop(ws);
    tokio::time::timeout(WAIT, fake).await.unwrap().unwrap();
    wait_for(|| h.state.list_tunnels().is_empty()).await;
    let (_, audit) = http(&h, "GET", "/api/audit?limit=50", None).await;
    assert!(!audit.to_string().contains("pw-secret"));
}

#[tokio::test]
async fn ctl_token_scope_without_tunnel_action_is_denied() {
    use mini_harness::fleet::tokens::{CreateTokenOpts, Role, TokenScope};
    let h = harness(None).await;
    echo_worker(&h, "w-scope").await;
    let created = h
        .state
        .admin_core()
        .create_token_with(
            "scoped",
            Role::Ctl,
            CreateTokenOpts {
                scope: Some(TokenScope {
                    actions: vec!["list".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let (rpc, _notifications, _) =
        connect_ctl(&h.fleet.to_string(), Some(created.secret.clone()), None)
            .await
            .unwrap();
    let err = rpc
        .request("tunnel/open", json!({ "worker": "w-scope", "port": 3389 }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("action `tunnel`"), "{err}");
    assert!(h.state.list_tunnels().is_empty());
}
