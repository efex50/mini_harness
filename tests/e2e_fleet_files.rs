//! E2E for `fleet ls|pull|push` (F25): in-process server, real worker and CLI binaries.

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use mini_harness::config::BackendPreset;
use mini_harness::fleet::AdminCore;
use mini_harness::fleet::audit::AuditQuery;
use mini_harness::fleet::proto::FleetServerConfig;
use mini_harness::fleet::server::FleetState;
use mini_harness::fleet::tokens::{CreateTokenOpts, Role, TokenScope};
use mini_harness::remote::{ServerConfig, serve_with_listener};

struct TestServer {
    addr: SocketAddr,
    admin: AdminCore,
    task: JoinHandle<()>,
    _dir: TempDir,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_server() -> TestServer {
    let dir = TempDir::new().unwrap();
    let fleet_cfg = FleetServerConfig {
        token_store_path: Some(dir.path().join("tokens.json")),
        heartbeat: Duration::from_secs(30),
        ping_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let state = Arc::new(FleetState::try_new(fleet_cfg.clone(), None).unwrap());
    let admin = state.admin_core();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = ServerConfig {
        listen: addr.to_string(),
        token: None,
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("cat".to_string()),
        allow_agent_tools: false,
        fleet: fleet_cfg,
        tls: None,
        idle_release: std::time::Duration::ZERO,
        remote_use_accounts: true,
        remote_allow_account_pin: true,
        ..Default::default()
    };
    let task = tokio::spawn(async move {
        if let Err(err) = serve_with_listener(listener, cfg, state).await {
            panic!("in-process test server failed: {err:#}");
        }
    });
    tokio::task::yield_now().await;
    assert!(!task.is_finished(), "in-process test server exited early");
    let _probe = TcpStream::connect(addr)
        .await
        .expect("in-process test server listener unreachable");
    TestServer {
        addr,
        admin,
        task,
        _dir: dir,
    }
}

struct Proc {
    id: String,
    child: Child,
    logs: Arc<Mutex<String>>,
}

impl Proc {
    fn spawn(id: impl Into<String>, mut cmd: Command) -> Self {
        let id = id.into();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap_or_else(|e| panic!("spawn {id}: {e}"));
        let logs = Arc::new(Mutex::new(String::new()));
        if let Some(stdout) = child.stdout.take() {
            let logs_clone = Arc::clone(&logs);
            std::thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    let mut guard = logs_clone.lock().unwrap();
                    guard.push_str("[stdout] ");
                    guard.push_str(&line);
                    guard.push('\n');
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let logs_clone = Arc::clone(&logs);
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let mut guard = logs_clone.lock().unwrap();
                    guard.push_str("[stderr] ");
                    guard.push_str(&line);
                    guard.push('\n');
                }
            });
        }
        Self { id, child, logs }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    fn logs(&self) -> String {
        self.logs.lock().unwrap().clone()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mini_harness"))
}

fn spawn_worker(addr: SocketAddr, token: &str, id: &str, cwd: &Path, upload: bool) -> Proc {
    let mut cmd = Command::new(bin());
    cmd.arg("worker")
        .arg(addr.to_string())
        .args(["--no-history", "--token", token, "--id", id, "--cwd"])
        .arg(cwd);
    if upload {
        cmd.arg("--allow-remote-upload");
    }
    Proc::spawn(id, cmd)
}

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

async fn fleet(addr: SocketAddr, token: &str, args: &[&str]) -> Out {
    let mut cmd = tokio::process::Command::new(bin());
    cmd.arg("fleet")
        .args(["-s", &addr.to_string(), "--token", token])
        .args(args)
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("fleet command timed out")
        .unwrap();
    Out {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

async fn wait_workers(srv: &TestServer, ctl: &str, ids: &[&str], procs: &mut [Proc]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_out: Option<Out>;
    loop {
        if srv.task.is_finished() {
            let worker_logs: Vec<String> = procs
                .iter()
                .map(|p| format!("--- worker {} ---\n{}", p.id, p.logs()))
                .collect();
            panic!(
                "in-process test server exited before workers {ids:?} registered\n{}",
                worker_logs.join("\n")
            );
        }
        for p in procs.iter_mut() {
            if let Ok(Some(status)) = p.try_wait() {
                panic!(
                    "worker `{}` exited early with {status}\nlogs:\n{}",
                    p.id,
                    p.logs()
                );
            }
        }
        let out = fleet(srv.addr, ctl, &["list", "--json"]).await;
        if out.ok
            && let Ok(v) = serde_json::from_str::<Value>(out.stdout.trim())
        {
            let ws = v["workers"].as_array().cloned().unwrap_or_default();
            if ids.iter().all(|id| ws.iter().any(|w| w["id"] == *id)) {
                return;
            }
        }
        last_out = Some(out);
        if Instant::now() >= deadline {
            let diag = last_out
                .map(|o| format!("ok={}\nstdout:\n{}\nstderr:\n{}", o.ok, o.stdout, o.stderr))
                .unwrap_or_default();
            let worker_logs: Vec<String> = procs
                .iter()
                .map(|p| format!("--- worker {} ---\n{}", p.id, p.logs()))
                .collect();
            panic!(
                "workers {ids:?} never appeared\nlast fleet list:\n{diag}\n{}",
                worker_logs.join("\n")
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn sample_bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 31 + i / 251) % 256) as u8).collect()
}

struct Fixture {
    srv: TestServer,
    ctl: String,
    ro_dir: TempDir,
    rw_dir: TempDir,
    _procs: Vec<Proc>,
}

async fn fixture() -> Fixture {
    let srv = spawn_server().await;
    let wtok = srv.admin.create_token("wk", Role::Worker).unwrap().secret;
    let ctl = srv.admin.create_token("ctl", Role::Ctl).unwrap().secret;
    let ro_dir = TempDir::new().unwrap();
    let rw_dir = TempDir::new().unwrap();
    let mut procs = vec![
        spawn_worker(srv.addr, &wtok, "w-ro", ro_dir.path(), false),
        spawn_worker(srv.addr, &wtok, "w-rw", rw_dir.path(), true),
    ];
    wait_workers(&srv, &ctl, &["w-ro", "w-rw"], &mut procs).await;
    Fixture {
        srv,
        ctl,
        ro_dir,
        rw_dir,
        _procs: procs,
    }
}

fn audit(f: &Fixture, prefix: &str) -> Vec<mini_harness::fleet::audit::AuditRecord> {
    f.srv.admin.audit.recent(&AuditQuery {
        limit: 200,
        action_prefix: Some(prefix.to_string()),
        ..AuditQuery::default()
    })
}

#[tokio::test]
async fn fleet_files_ls_pull_roundtrip_force_and_escape() {
    let f = fixture().await;
    let data = sample_bytes(300 * 1024 + 17); // multiple chunks
    fs::write(f.ro_dir.path().join("big.bin"), &data).unwrap();
    fs::create_dir(f.ro_dir.path().join("sub")).unwrap();

    let ls = fleet(f.srv.addr, &f.ctl, &["ls", "w-ro"]).await;
    assert!(ls.ok, "{}", ls.stderr);
    assert!(ls.stdout.contains("big.bin") && ls.stdout.contains("sub/"));

    let out_dir = TempDir::new().unwrap();
    let dest = out_dir.path().join("got.bin");
    let dest_s = dest.to_str().unwrap();
    let pull = fleet(f.srv.addr, &f.ctl, &["pull", "w-ro:big.bin", dest_s]).await;
    assert!(pull.ok, "{}", pull.stderr);
    assert_eq!(fs::read(&dest).unwrap(), data);
    assert!(pull.stderr.contains("sha256"));

    // No overwrite without --force; the existing file is untouched.
    fs::write(&dest, b"keep").unwrap();
    let again = fleet(f.srv.addr, &f.ctl, &["pull", "w-ro:big.bin", dest_s]).await;
    assert!(!again.ok);
    assert!(again.stderr.contains("--force"), "{}", again.stderr);
    assert_eq!(fs::read(&dest).unwrap(), b"keep");
    let forced = fleet(
        f.srv.addr,
        &f.ctl,
        &["pull", "w-ro:big.bin", dest_s, "--force"],
    )
    .await;
    assert!(forced.ok, "{}", forced.stderr);
    assert_eq!(fs::read(&dest).unwrap(), data);
    // No leftover temp files.
    let leftovers: Vec<_> = fs::read_dir(out_dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("mh-pull"))
        .collect();
    assert!(leftovers.is_empty());

    // Path escape rejected by the worker workspace guard.
    let esc = fleet(
        f.srv.addr,
        &f.ctl,
        &["pull", "w-ro:../x", dest_s, "--force"],
    )
    .await;
    assert!(!esc.ok);
    let esc_ls = fleet(f.srv.addr, &f.ctl, &["ls", "w-ro", "../"]).await;
    assert!(!esc_ls.ok);

    // Audit: list + one read record per file, with worker/path, never contents.
    let list = audit(&f, "fleet.files.list");
    assert!(
        list.iter()
            .any(|r| r.target.as_deref() == Some("w-ro") && r.detail["path"] == "")
    );
    let reads = audit(&f, "fleet.files.read");
    let ok_reads: Vec<_> = reads
        .iter()
        .filter(|r| r.detail["path"] == "big.bin" && r.error.is_none())
        .collect();
    assert_eq!(ok_reads.len(), 2, "one record per pull: {reads:?}");
    assert!(
        audit(&f, "fleet.files.stat")
            .iter()
            .any(|r| r.detail["path"] == "../x" && r.error.is_some())
    );
    let dump = serde_json::to_string(&audit(&f, "fleet.files")).unwrap();
    assert!(!dump.contains("b64"));
}

#[tokio::test]
async fn fleet_files_push_upload_gate_overwrite_and_escape() {
    let f = fixture().await;
    let src_dir = TempDir::new().unwrap();
    let src = src_dir.path().join("payload.bin");
    let data = sample_bytes(200 * 1024 + 3);
    fs::write(&src, &data).unwrap();
    let src_s = src.to_str().unwrap();

    // Worker started without --allow-remote-upload refuses.
    let denied = fleet(f.srv.addr, &f.ctl, &["push", src_s, "w-ro:up.bin"]).await;
    assert!(!denied.ok);
    assert!(
        denied.stderr.contains("allow-remote-upload"),
        "{}",
        denied.stderr
    );
    assert!(!f.ro_dir.path().join("up.bin").exists());

    // Worker with the flag accepts; content and checksum round-trip.
    let ok = fleet(f.srv.addr, &f.ctl, &["push", src_s, "w-rw:up.bin"]).await;
    assert!(ok.ok, "{}", ok.stderr);
    assert_eq!(fs::read(f.rw_dir.path().join("up.bin")).unwrap(), data);

    // Existing target requires --overwrite.
    fs::write(&src, b"second").unwrap();
    let exists = fleet(f.srv.addr, &f.ctl, &["push", src_s, "w-rw:up.bin"]).await;
    assert!(!exists.ok);
    assert!(exists.stderr.contains("exists"), "{}", exists.stderr);
    assert_eq!(fs::read(f.rw_dir.path().join("up.bin")).unwrap(), data);
    let over = fleet(
        f.srv.addr,
        &f.ctl,
        &["push", src_s, "w-rw:up.bin", "--overwrite"],
    )
    .await;
    assert!(over.ok, "{}", over.stderr);
    assert_eq!(fs::read(f.rw_dir.path().join("up.bin")).unwrap(), b"second");

    // Path escape rejected.
    let esc = fleet(f.srv.addr, &f.ctl, &["push", src_s, "w-rw:../escape.bin"]).await;
    assert!(!esc.ok);
    assert!(
        !f.rw_dir
            .path()
            .parent()
            .unwrap()
            .join("escape.bin")
            .exists()
    );

    // Audit: writes with worker/path/bytes; contents never logged.
    let writes = audit(&f, "fleet.files.write");
    assert!(writes.iter().any(|r| r.target.as_deref() == Some("w-rw")
        && r.detail["path"] == "up.bin"
        && r.error.is_none()
        && r.detail["bytes"] == data.len() as u64));
    assert!(
        writes
            .iter()
            .any(|r| r.target.as_deref() == Some("w-ro") && r.error.is_some())
    );
    let dump = serde_json::to_string(&writes).unwrap();
    assert!(!dump.contains("b64") && !dump.contains("second"));
}

#[tokio::test]
async fn fleet_files_scoped_tokens() {
    let f = fixture().await;
    let mk = |scope: TokenScope| {
        f.srv
            .admin
            .create_token_with(
                "scoped",
                Role::Ctl,
                CreateTokenOpts {
                    scope: Some(scope),
                    ..CreateTokenOpts::default()
                },
            )
            .unwrap()
            .secret
    };
    let read_only = mk(TokenScope {
        actions: vec!["files".into()],
        ..TokenScope::default()
    });
    let write_only = mk(TokenScope {
        actions: vec!["files.write".into()],
        ..TokenScope::default()
    });
    let rw_worker_only = mk(TokenScope {
        workers: vec!["w-rw".into()],
        actions: vec!["files".into(), "files.write".into()],
        ..TokenScope::default()
    });
    fs::write(f.ro_dir.path().join("a.txt"), "hello").unwrap();
    fs::write(f.rw_dir.path().join("a.txt"), "hello").unwrap();
    let src_dir = TempDir::new().unwrap();
    let src = src_dir.path().join("s.txt");
    fs::write(&src, "x").unwrap();
    let src_s = src.to_str().unwrap();

    assert!(fleet(f.srv.addr, &read_only, &["ls", "w-rw"]).await.ok);
    let w = fleet(f.srv.addr, &read_only, &["push", src_s, "w-rw:n.txt"]).await;
    assert!(!w.ok);
    assert!(w.stderr.contains("files.write"), "{}", w.stderr);
    assert!(!f.rw_dir.path().join("n.txt").exists());

    let l = fleet(f.srv.addr, &write_only, &["ls", "w-rw"]).await;
    assert!(!l.ok);
    assert!(l.stderr.contains("`files`"), "{}", l.stderr);
    assert!(
        fleet(f.srv.addr, &write_only, &["push", src_s, "w-rw:n.txt"])
            .await
            .ok
    );

    // Worker scope enforced for both reads and writes.
    assert!(fleet(f.srv.addr, &rw_worker_only, &["ls", "w-rw"]).await.ok);
    let other = fleet(f.srv.addr, &rw_worker_only, &["ls", "w-ro"]).await;
    assert!(!other.ok);
    assert!(other.stderr.contains("worker"), "{}", other.stderr);
    let pull_other = fleet(
        f.srv.addr,
        &rw_worker_only,
        &[
            "pull",
            "w-ro:a.txt",
            src_dir.path().join("p").to_str().unwrap(),
        ],
    )
    .await;
    assert!(!pull_other.ok);

    let denied = f.srv.admin.audit.recent(&AuditQuery {
        limit: 100,
        action_prefix: Some("fleet.files".to_string()),
        outcome: Some(mini_harness::fleet::audit::AuditOutcome::Denied),
        ..AuditQuery::default()
    });
    assert!(denied.len() >= 3, "{denied:?}");
}
