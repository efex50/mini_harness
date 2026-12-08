//! Skill isolation, Telegram command menu, schedule store and token `effective_status`
//! tests through the crate's public API.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use harness_agent::skills::{PushedSkill, SESSION_READ_BUDGET, SkillIndex};
use server::fleet::store_util::now_unix;
use server::fleet::tokens::{
    ActivationError, ActivationTokenOpts, AdminLevel, TokenStatus, TokenStore, TokenView,
};
use server::main_agent::MainAgentStore;
use server::main_agent::schedule::{
    MAX_SCHEDULES, MIN_DELAY_SECS, MIN_INTERVAL_SECS, NewSchedule, ScheduleStore,
};
use server::main_agent::skills::{SkillDir, pushed_for_project};
use server::telegram::client::{BotToken, TelegramClient, TelegramError};
use server::telegram::types::{BotCommand, MAX_BOT_COMMANDS};

const CANARY: &str = "MAIN-ONLY-CANARY-7f3a9c";

fn skill_doc(name: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: about {name}\n---\n{body}\n")
}

/// Writes a skill by hand, bypassing the admin API.
fn plant(skills_dir: &Path, name: &str, body: &str) {
    let dir = skills_dir.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), skill_doc(name, body)).unwrap();
}

// Skill canary and isolation

#[test]
fn main_agent_canary_never_reaches_a_project_push() {
    let data = tempfile::tempdir().unwrap();
    let tokens = data.path().join("tokens.json");
    let main_root = data.path().join("main_agent");
    plant(&main_root.join("skills"), "canary", CANARY);
    assert_eq!(
        SkillDir::main(&main_root).index().entries()[0].id,
        "main:canary",
        "the canary must be live, otherwise this test proves nothing"
    );

    assert!(pushed_for_project(Some(&tokens), "proj-a").is_empty());
    SkillDir::project(Some(&tokens), "proj-a")
        .unwrap()
        .put("alpha", &skill_doc("alpha", "alpha body"))
        .unwrap();
    let pushed = pushed_for_project(Some(&tokens), "proj-a");
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0].id, "project:alpha");
    let wire = serde_json::to_string(&pushed).unwrap();
    assert!(!wire.contains(CANARY), "{wire}");
    assert!(!wire.contains("canary"), "{wire}");

    for bad_id in [
        "../main_agent",
        "..",
        "proj-a/../../main_agent",
        "PROJ-A",
        "",
    ] {
        assert!(
            SkillDir::project(Some(&tokens), bad_id).is_none(),
            "{bad_id}"
        );
        assert!(
            pushed_for_project(Some(&tokens), bad_id).is_empty(),
            "{bad_id}"
        );
    }
    assert!(pushed_for_project(None, "proj-a").is_empty());
}

#[cfg(unix)]
#[test]
fn links_from_a_project_into_main_skills_push_nothing() {
    let data = tempfile::tempdir().unwrap();
    let tokens = data.path().join("tokens.json");
    let main_skills = data.path().join("main_agent").join("skills");
    plant(&main_skills, "canary", CANARY);

    // Whole skills directory symlinked.
    let proj_a = data.path().join("projects").join("proj-a");
    std::fs::create_dir_all(&proj_a).unwrap();
    std::os::unix::fs::symlink(&main_skills, proj_a.join("skills")).unwrap();
    assert!(pushed_for_project(Some(&tokens), "proj-a").is_empty());

    // Single file hardlinked.
    let proj_b = data.path().join("projects").join("proj-b").join("skills");
    std::fs::create_dir_all(proj_b.join("canary")).unwrap();
    std::fs::hard_link(
        main_skills.join("canary").join("SKILL.md"),
        proj_b.join("canary").join("SKILL.md"),
    )
    .unwrap();
    assert!(pushed_for_project(Some(&tokens), "proj-b").is_empty());
}

#[test]
fn project_skills_stay_in_their_project_and_load_on_a_worker() {
    let data = tempfile::tempdir().unwrap();
    let tokens = data.path().join("tokens.json");
    for (project, name) in [("proj-a", "alpha"), ("proj-b", "beta")] {
        SkillDir::project(Some(&tokens), project)
            .unwrap()
            .put(name, &skill_doc(name, &format!("secret of {project}")))
            .unwrap();
    }

    let a = pushed_for_project(Some(&tokens), "proj-a");
    let b = pushed_for_project(Some(&tokens), "proj-b");
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    assert_eq!(a[0].name, "alpha");
    assert_eq!(b[0].name, "beta");
    assert!(
        !serde_json::to_string(&b)
            .unwrap()
            .contains("secret of proj-a")
    );
    assert!(
        !serde_json::to_string(&a)
            .unwrap()
            .contains("secret of proj-b")
    );

    // The wire form feeds straight into the worker-side index.
    let received: Vec<PushedSkill> = a
        .into_iter()
        .map(|s| PushedSkill {
            name: s.name,
            content: s.body,
            sha256: s.sha256,
        })
        .collect();
    let mut index = SkillIndex::default();
    index.add_pushed(&received).unwrap();
    let mut budget = SESSION_READ_BUDGET;
    let read = index.read_skill("project:alpha", &mut budget).unwrap();
    assert!(read.body.starts_with("<skill tier=\"project\""));
    assert!(read.body.contains("secret of proj-a"));
}

#[test]
fn stored_skills_are_redacted() {
    let data = tempfile::tempdir().unwrap();
    let tokens = data.path().join("tokens.json");
    let secret = format!("mht_{}", "b2".repeat(24));
    SkillDir::project(Some(&tokens), "proj-a")
        .unwrap()
        .put("alpha", &skill_doc("alpha", &format!("use {secret}")))
        .unwrap();
    let pushed = pushed_for_project(Some(&tokens), "proj-a");
    assert_eq!(pushed.len(), 1);
    assert!(!pushed[0].body.contains(&secret));
}

#[test]
fn memory_write_cannot_escape_into_skills() {
    let data = tempfile::tempdir().unwrap();
    let root = data.path().join("main_agent");
    let store = MainAgentStore::new(root.clone());
    store.memory_write("ok", "fine").unwrap();

    for name in [
        "../skills/evil",
        "..",
        "skills/evil",
        "../skills/evil/SKILL",
        "/etc/passwd",
        "evil.md",
        "",
    ] {
        assert!(
            store.memory_write(name, &skill_doc("evil", "x")).is_err(),
            "{name}"
        );
        assert!(store.memory_read(name).is_err(), "{name}");
        assert!(store.memory_delete(name).is_err(), "{name}");
    }
    assert!(!root.join("skills").exists());
    assert!(SkillDir::main(&root).index().is_empty());
}

#[cfg(unix)]
#[test]
fn memory_directory_swapped_for_a_skills_link_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let root = data.path().join("main_agent");
    plant(&root.join("skills"), "canary", CANARY);
    std::os::unix::fs::symlink(root.join("skills"), root.join("memory")).unwrap();

    let store = MainAgentStore::new(root.clone());
    assert!(store.memory_write("evil", "x").is_err());
    assert!(store.memory_read("evil").is_err());
    assert!(store.memory_delete("evil").is_err());
    assert!(!root.join("skills").join("evil.md").exists());
}

// Telegram command menu against a localhost mock

const BOT_TOKEN: &str = "123456789:AAMockSkillsE2eToken000111222333";

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// Reads one request and returns `(Bot API method, JSON body)`.
async fn read_request(stream: &mut TcpStream) -> Option<(String, Value)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let length = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if buf.len() < end + 4 + length {
            continue;
        }
        let target = head.split_whitespace().nth(1)?;
        let method = target.split('?').next()?.rsplit('/').next()?.to_string();
        let body = serde_json::from_slice(&buf[end + 4..end + 4 + length]).unwrap_or(Value::Null);
        return Some((method, body));
    }
}

/// Stateful `getMyCommands` / `setMyCommands` / `deleteMyCommands` mock.
async fn start_mock() -> (TelegramClient, Calls) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls: Calls = Arc::default();
    let recorded = Arc::clone(&calls);
    tokio::spawn(async move {
        let mut menu = json!([]);
        while let Ok((mut stream, _)) = listener.accept().await {
            let Some((method, body)) = read_request(&mut stream).await else {
                continue;
            };
            recorded
                .lock()
                .unwrap()
                .push((method.clone(), body.clone()));
            let result = match method.as_str() {
                "getMyCommands" => menu.clone(),
                "setMyCommands" => {
                    menu = body["commands"].clone();
                    json!(true)
                }
                "deleteMyCommands" => {
                    menu = json!([]);
                    json!(true)
                }
                _ => Value::Null,
            };
            let payload = json!({ "ok": true, "result": result }).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    let client = TelegramClient::new(BotToken::new(BOT_TOKEN).unwrap(), Some(base)).unwrap();
    (client, calls)
}

#[tokio::test]
async fn bot_command_menu_set_get_delete() {
    let (client, calls) = start_mock().await;
    assert!(client.get_my_commands().await.unwrap().is_empty());

    let commands = vec![
        BotCommand::new("status", "Fleet status"),
        BotCommand::new("a".repeat(32), "Longest allowed name"),
        BotCommand::new("run_2", "Digits and underscore"),
    ];
    client.set_my_commands(&commands).await.unwrap();
    assert_eq!(client.get_my_commands().await.unwrap(), commands);
    client.delete_my_commands().await.unwrap();
    assert!(client.get_my_commands().await.unwrap().is_empty());

    let calls = calls.lock().unwrap();
    let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        methods,
        [
            "getMyCommands",
            "setMyCommands",
            "getMyCommands",
            "deleteMyCommands",
            "getMyCommands"
        ]
    );
    assert_eq!(calls[1].1["commands"][0]["command"], "status");
}

#[tokio::test]
async fn invalid_commands_are_rejected_before_any_http_request() {
    let (client, calls) = start_mock().await;
    let valid = BotCommand::new("status", "ok");
    let mut cases: Vec<Vec<BotCommand>> = [
        "Status",
        "has space",
        "/status",
        "dash-name",
        "émoji",
        "line\nbreak",
        "",
    ]
    .iter()
    .map(|name| vec![BotCommand::new(*name, "d")])
    .collect();
    cases.push(vec![BotCommand::new("a".repeat(33), "d")]);
    cases.push(vec![BotCommand::new("empty", "  ")]);
    cases.push(vec![BotCommand::new("long", "d".repeat(257))]);
    cases.push(vec![valid.clone(), valid.clone()]);
    cases.push(vec![valid.clone(), BotCommand::new("BAD", "d")]);
    cases.push(
        (0..=MAX_BOT_COMMANDS)
            .map(|i| BotCommand::new(format!("c{i}"), "d"))
            .collect(),
    );

    for commands in cases {
        let result = client.set_my_commands(&commands).await;
        assert!(
            matches!(result, Err(TelegramError::InvalidInput(_))),
            "{commands:?} -> {result:?}"
        );
    }
    assert!(calls.lock().unwrap().is_empty());
}

// Schedule store

fn schedule(delay_secs: u64, interval_secs: Option<u64>, prompt: &str) -> NewSchedule {
    NewSchedule {
        label: "nightly".into(),
        prompt: prompt.into(),
        delay_secs,
        interval_secs,
        reply_chat_id: Some(42),
        created_by: "tk_test".into(),
        level: AdminLevel::Operator,
    }
}

#[test]
fn schedules_persist_privately_and_reload_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main_agent").join("schedules.json");
    let store = ScheduleStore::open(path.clone()).unwrap();
    let secret = format!("mht_{}", "c3".repeat(24));
    let once = store
        .create(
            schedule(MIN_DELAY_SECS, None, &format!("use {secret}")),
            1_000,
        )
        .unwrap();
    let recurring = store
        .create(
            schedule(MIN_DELAY_SECS + 5, Some(MIN_INTERVAL_SECS), "check"),
            1_000,
        )
        .unwrap();
    assert_ne!(once.id, recurring.id);
    assert_eq!(once.next_fire_unix, 1_000 + MIN_DELAY_SECS);

    assert!(!std::fs::read_to_string(&path).unwrap().contains(&secret));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let reloaded = ScheduleStore::open(path).unwrap().list();
    assert_eq!(reloaded, vec![once, recurring]);
}

#[test]
fn schedule_limits_are_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("schedules.json");
    let store = ScheduleStore::open(path.clone()).unwrap();
    assert!(
        store
            .create(schedule(MIN_DELAY_SECS - 1, None, "p"), 0)
            .is_err()
    );
    assert!(store.create(schedule(0, None, "p"), 0).is_err());
    assert!(
        store
            .create(
                schedule(MIN_DELAY_SECS, Some(MIN_INTERVAL_SECS - 1), "p"),
                0
            )
            .is_err()
    );
    assert!(
        store
            .create(schedule(MIN_DELAY_SECS, None, "   "), 0)
            .is_err()
    );
    assert!(store.list().is_empty());

    assert_eq!(MAX_SCHEDULES, 32);
    for _ in 0..MAX_SCHEDULES {
        store
            .create(schedule(MIN_DELAY_SECS, None, "p"), 0)
            .unwrap();
    }
    assert!(
        store
            .create(schedule(MIN_DELAY_SECS, None, "p"), 0)
            .is_err()
    );
    assert_eq!(
        ScheduleStore::open(path).unwrap().list().len(),
        MAX_SCHEDULES
    );

    // Cancelling frees exactly one slot.
    let id = store.list()[0].id.clone();
    assert!(store.cancel(&id).unwrap());
    store
        .create(schedule(MIN_DELAY_SECS, None, "p"), 0)
        .unwrap();
    assert!(
        store
            .create(schedule(MIN_DELAY_SECS, None, "p"), 0)
            .is_err()
    );
}

#[test]
fn due_schedules_advance_or_disappear_and_cancel_persists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("schedules.json");
    let store = ScheduleStore::open(path.clone()).unwrap();
    let once = store.create(schedule(10, None, "once"), 100).unwrap();
    let recurring = store.create(schedule(20, Some(60), "again"), 100).unwrap();

    assert!(store.next_due(109).is_none());
    assert_eq!(store.next_due(110).unwrap().id, once.id);
    store.advance(&once.id, 110);
    assert!(store.next_due(119).is_none());
    assert_eq!(store.next_due(120).unwrap().id, recurring.id);

    // Fired very late: one next run, no replay of missed intervals.
    store.advance(&recurring.id, 1_000);
    assert!(store.next_due(1_000).is_none());
    let left = ScheduleStore::open(path.clone()).unwrap().list();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, recurring.id);
    assert_eq!(left[0].next_fire_unix, 1_060);

    assert!(!store.cancel("sch-unknown").unwrap());
    assert!(store.cancel(&recurring.id).unwrap());
    assert!(!store.cancel(&recurring.id).unwrap());
    assert!(store.next_due(u64::MAX).is_none());
    assert!(ScheduleStore::open(path).unwrap().list().is_empty());
}

// TokenView.effective_status

fn view(store: &TokenStore, id: &str) -> TokenView {
    store.list().into_iter().find(|t| t.id == id).unwrap()
}

fn activation(ttl_secs: u64, max_uses: u32) -> ActivationTokenOpts {
    ActivationTokenOpts {
        ttl_secs: Some(ttl_secs),
        max_uses: Some(max_uses),
        ..Default::default()
    }
}

fn assert_status(view: &TokenView, status: TokenStatus, effective: &str) {
    assert_eq!(view.status, status, "{}", view.name);
    assert_eq!(view.effective_status, effective, "{}", view.name);
}

#[test]
fn effective_status_reports_expired_and_exhausted_without_changing_status() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
    let now = now_unix();

    let fresh = store
        .create_activation_at("fresh", activation(3_600, 2), now)
        .unwrap();
    assert_status(&view(&store, &fresh.view.id), TokenStatus::Active, "active");

    // Created far enough in the past that its TTL has run out.
    let expired = store
        .create_activation_at("expired", activation(60, 1), now - 3_600)
        .unwrap();
    let expired_view = view(&store, &expired.view.id);
    assert_status(&expired_view, TokenStatus::Active, "expired");
    assert_eq!(
        store.redeem_activation(&expired.view.id, peer),
        Err(ActivationError::Expired)
    );

    let used = store
        .create_activation_at("used", activation(3_600, 1), now)
        .unwrap();
    store.redeem_activation(&used.view.id, peer).unwrap();
    let used_view = view(&store, &used.view.id);
    assert_status(&used_view, TokenStatus::Active, "exhausted");
    assert_eq!(
        store.redeem_activation(&used.view.id, peer),
        Err(ActivationError::Exhausted)
    );

    // Existing consumers still see `"status": "active"` on the wire.
    for (v, effective) in [(&expired_view, "expired"), (&used_view, "exhausted")] {
        let wire = serde_json::to_value(v).unwrap();
        assert_eq!(wire["status"], "active");
        assert_eq!(wire["effective_status"], effective);
    }

    // An explicit admin state wins over expiry and use limits.
    store
        .set_status(&expired.view.id, TokenStatus::Frozen)
        .unwrap();
    assert_status(
        &view(&store, &expired.view.id),
        TokenStatus::Frozen,
        "frozen",
    );
    store
        .set_status(&used.view.id, TokenStatus::Revoked)
        .unwrap();
    assert_status(
        &view(&store, &used.view.id),
        TokenStatus::Revoked,
        "revoked",
    );
}
