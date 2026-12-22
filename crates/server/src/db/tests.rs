use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use harness_agent::accounts::{Account, AccountBackend};
use harness_core::net_policy::{GitPolicy, NetPolicy, PodmanLimits, PodmanPolicy};
use harness_core::permission::PermissionMode;
use harness_core::tools::ScopeAccess;
use serde_json::json;

use super::migrations::{LATEST_VERSION, backup_path, current_version, list_applied_migrations};
use super::*;
use crate::admin::agent::AdminAgentConfig;
use crate::config::BackendPreset;
use crate::fleet::audit::{AuditActor, AuditLog, AuditOutcome, AuditQuery};
use crate::fleet::proto::FleetServerConfig;
use crate::fleet::server::FleetState;
use crate::fleet::tokens::{
    ActivationTokenOpts, AdminLevel, CreateTokenOpts, Role, TokenScope, TokenStatus, TokenStore,
};
use crate::main_agent::schedule::{MIN_DELAY_SECS, MIN_INTERVAL_SECS, NewSchedule, ScheduleStore};
use crate::main_agent::workflow::{Handoff, HandoffRequest, HandoffState};
use crate::main_agent::{MainAgentHub, MainAgentOptions};
use crate::projects::{
    EscapeMode, EscapePolicy, PreapprovedGrant, ProjectPermission, ProjectRegistry, ProjectSpec,
};
use crate::provision::Origin;
use crate::telegram::acl::{ACL_DIR, ACL_FILE_NAME, ChatCap, TelegramAcl, UserRole, UserTarget};
use crate::telegram::config::{ChatRole, TelegramChatRule, TelegramConfig, TelegramUserRule};
use crate::telegram::targets::{ChatTarget, ChatTargetStore};

fn tg_cfg(admin_id: i64) -> TelegramConfig {
    TelegramConfig {
        users: vec![TelegramUserRule {
            id: admin_id,
            name: "admin".to_string(),
        }],
        chats: vec![TelegramChatRule {
            id: admin_id,
            thread_id: None,
            role: ChatRole::Admin,
            users: Vec::new(),
            events: Vec::new(),
            approvals: true,
        }],
        ..TelegramConfig::default()
    }
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

#[test]
fn fresh_open_configures_wal_pragmas_and_private_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("state");
    let db_path = data_dir.join(DB_FILE_NAME);
    let db = ServerDb::open(&db_path).unwrap();

    db.with_conn(|conn| {
        let jm: String =
            conn.query_row("PRAGMA journal_mode;", rusqlite::params![], |r| r.get(0))?;
        let fk: i64 = conn.query_row("PRAGMA foreign_keys;", rusqlite::params![], |r| r.get(0))?;
        let bt: i64 = conn.query_row("PRAGMA busy_timeout;", rusqlite::params![], |r| r.get(0))?;
        assert_eq!(jm.to_ascii_lowercase(), "wal");
        assert_eq!(fk, 1);
        assert_eq!(bt, 5000);
        assert_eq!(current_version(conn)?, LATEST_VERSION);
        Ok(())
    })
    .unwrap();

    // Perform a write so -wal and -shm sidecars are materialized, then verify 0600/0700.
    db.upsert_project(&crate::projects::Project {
        id: "alpha".into(),
        name: "Alpha".into(),
        worker_id: "w-1".into(),
        subdir: "alpha".into(),
        manager: Default::default(),
        manager_session_id: None,
        permission: ProjectPermission::default(),
        escape: EscapePolicy::default(),
        workflow_default: None,
        created_by: "test".into(),
        created_at: 1_700_000_000,
        status: crate::projects::ProjectStatus::Active,
        confined: false,
    })
    .unwrap();

    #[cfg(unix)]
    {
        assert_eq!(mode_of(&data_dir), 0o700);
        assert_eq!(mode_of(&db_path), 0o600);
        for suffix in ["-wal", "-shm"] {
            let sidecar = sqlite_sidecar_path(&db_path, suffix);
            if sidecar.exists() {
                assert_eq!(mode_of(&sidecar), 0o600, "sidecar {}", sidecar.display());
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn refuses_symlinks_on_db_path_parent_and_wal() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Symlinked DB path
    let real_db = dir.path().join("real.db");
    std::fs::write(&real_db, b"").unwrap();
    let link_db = dir.path().join("link.db");
    std::os::unix::fs::symlink(&real_db, &link_db).unwrap();
    assert!(ServerDb::open(&link_db).is_err());

    // 2. Symlinked parent dir
    let real_dir = dir.path().join("real_dir");
    std::fs::create_dir(&real_dir).unwrap();
    let link_dir = dir.path().join("link_dir");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    assert!(ServerDb::open(link_dir.join(DB_FILE_NAME)).is_err());

    // 3. Symlinked -wal file
    let wal_target = dir.path().join("evil-wal");
    std::fs::write(&wal_target, b"").unwrap();
    let db_with_wal_link = dir.path().join("guarded.db");
    std::os::unix::fs::symlink(&wal_target, sqlite_sidecar_path(&db_with_wal_link, "-wal"))
        .unwrap();
    assert!(ServerDb::open(&db_with_wal_link).is_err());
}

#[test]
fn v1_to_v2_migration_creates_0600_backup_and_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(DB_FILE_NAME);

    // 1. Create DB at schema v1 and seed rows across core tables.
    {
        let db_v1 = ServerDb::open_at_version(&db_path, 1).unwrap();
        db_v1
            .with_conn(|conn| {
                assert_eq!(current_version(conn)?, 1);
                let meta_exists: Option<String> = conn
                    .query_row(
                        "SELECT name FROM sqlite_master WHERE type='table' AND name='schema_meta'",
                        rusqlite::params![],
                        |r| r.get(0),
                    )
                    .ok();
                assert!(meta_exists.is_none());
                Ok(())
            })
            .unwrap();

        // Raw insert: `upsert_project` writes columns added after v1.
        db_v1
            .with_conn_mut(|conn| {
                conn.execute(
                    "INSERT INTO projects (
                        id, name, worker_id, subdir, status, manager_session_id,
                        workflow_default, created_by, created_at, manager_json,
                        permission_json, escape_json
                     ) VALUES ('legacy-proj', 'Legacy', 'w-9', 'legacy', 'active', 'sess-1',
                        'direct', 'op', 1700000010, '{}', '{\"mode\":\"auto-read\"}', '{}')",
                    rusqlite::params![],
                )?;
                Ok(())
            })
            .unwrap();

        db_v1
            .save_schedules(&[crate::main_agent::schedule::MainSchedule {
                id: "sch-v1".into(),
                label: "heartbeat".into(),
                prompt: "check".into(),
                next_fire_unix: 1_700_000_999,
                interval_secs: Some(300),
                reply_chat_id: Some(-100),
                created_by: "tg:1".into(),
                level: AdminLevel::Operator,
                created_at: 1_700_000_000,
            }])
            .unwrap();

        db_v1
            .index_audit_record(&crate::fleet::audit::AuditRecord {
                seq: 1,
                ts_ms: 1_700_000_123_000,
                action: "project.create".into(),
                outcome: AuditOutcome::Ok,
                actor: AuditActor::new("admin_web"),
                target: Some("legacy-proj".into()),
                detail: json!({ "status": 201 }),
                error: None,
            })
            .unwrap();
    }

    // 2. Reopen at v2: triggers backup + v1->v2 upgrade.
    let db_v2 = ServerDb::open_at_version(&db_path, 2).unwrap();
    let bak = backup_path(&db_path, 1);
    assert!(bak.exists(), "expected v1 backup at {}", bak.display());
    #[cfg(unix)]
    assert_eq!(mode_of(&bak), 0o600);

    // Verify backup itself is a valid v1 SQLite database containing pre-upgrade rows.
    let bak_conn = rusqlite::Connection::open(&bak).unwrap();
    assert_eq!(current_version(&bak_conn).unwrap(), 1);
    let bak_proj_count: i64 = bak_conn
        .query_row("SELECT COUNT(*) FROM projects", rusqlite::params![], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(bak_proj_count, 1);
    drop(bak_conn);

    // Verify v2 metadata, indexes, and preserved data.
    db_v2
        .with_conn(|conn| {
            assert_eq!(current_version(conn)?, 2);
            let applied = list_applied_migrations(conn)?;
            assert_eq!(applied.len(), 2);
            assert_eq!(applied[0].0, 1);
            assert_eq!(applied[1].0, 2);

            for idx in [
                "idx_audit_ts",
                "idx_audit_action",
                "idx_handoffs_state",
                "idx_schedules_next_run",
            ] {
                let found: Option<String> = conn
                    .query_row(
                        "SELECT name FROM sqlite_master WHERE type='index' AND name=?1",
                        [idx],
                        |r| r.get(0),
                    )
                    .ok();
                assert_eq!(found.as_deref(), Some(idx), "missing index {idx}");
            }
            let meta_ver: String = conn.query_row(
                "SELECT value FROM schema_meta WHERE key='schema_version'",
                rusqlite::params![],
                |r| r.get(0),
            )?;
            assert_eq!(meta_ver, "2");
            Ok(())
        })
        .unwrap();

    db_v2
        .with_conn(|conn| {
            let row: (String, Option<String>) = conn.query_row(
                "SELECT worker_id, manager_session_id FROM projects WHERE id='legacy-proj'",
                rusqlite::params![],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(row, ("w-9".to_string(), Some("sess-1".to_string())));
            Ok(())
        })
        .unwrap();
    let schedules = db_v2.load_schedules().unwrap();
    assert_eq!(schedules.len(), 1);
    assert_eq!(schedules[0].id, "sch-v1");
    let indexed = db_v2.query_audit_index(&AuditQuery::default()).unwrap();
    assert_eq!(indexed.len(), 1);
    assert_eq!(indexed[0].action, "project.create");

    // 3. Downgrade must be refused.
    drop(db_v2);
    assert!(ServerDb::open_at_version(&db_path, 1).is_err());
}

#[test]
fn v2_to_v3_migration_persists_handoff_timeout_secs() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(DB_FILE_NAME);

    // 1. Create DB at schema v2 and seed a legacy handoff row without `timeout_secs`.
    {
        let db_v2 = ServerDb::open_at_version(&db_path, 2).unwrap();
        let origin_json = serde_json::to_string(&Origin {
            frontend: "telegram".into(),
            principal_id: "tg:1001".into(),
            level: AdminLevel::Admin,
        })
        .unwrap();
        db_v2
            .with_conn_mut(|conn| {
                assert_eq!(current_version(conn)?, 2);
                conn.execute(
                    "INSERT INTO handoffs (
                        id, workflow, project_id, title, panel, state,
                        workflow_state_json, outcome_json, asks_json, outstanding_json,
                        origin_json, reply_chat_id, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    rusqlite::params![
                        "h-v2-legacy",
                        "direct",
                        Some("proj-legacy"),
                        "Legacy v2 handoff",
                        Option::<String>::None,
                        "running",
                        r#"{"step":"working"}"#,
                        Option::<String>::None,
                        "[]",
                        "[]",
                        origin_json,
                        Some(-500i64),
                        1_700_000_001i64,
                        1_700_000_002i64,
                    ],
                )?;
                Ok(())
            })
            .unwrap();
    }

    // 2. Reopen with latest: creates 0600 v2 backup, migrates forward, preserves legacy row.
    let db_v3 = ServerDb::open(&db_path).unwrap();
    let bak = backup_path(&db_path, 2);
    assert!(bak.exists(), "expected v2 backup at {}", bak.display());
    #[cfg(unix)]
    assert_eq!(mode_of(&bak), 0o600);

    db_v3
        .with_conn(|conn| {
            assert_eq!(current_version(conn)?, LATEST_VERSION);
            let applied = list_applied_migrations(conn)?;
            assert_eq!(applied.len(), LATEST_VERSION as usize);
            assert_eq!(applied[2].0, 3);
            assert_eq!(applied[2].1, "handoff_timeout_secs");
            let meta_ver: String = conn.query_row(
                "SELECT value FROM schema_meta WHERE key='schema_version'",
                rusqlite::params![],
                |r| r.get(0),
            )?;
            assert_eq!(meta_ver, LATEST_VERSION.to_string());
            Ok(())
        })
        .unwrap();

    let legacy = db_v3.load_handoffs().unwrap();
    assert_eq!(legacy["h-v2-legacy"].title, "Legacy v2 handoff");
    assert_eq!(legacy["h-v2-legacy"].timeout_secs, None);

    // 3. Upsert Some(0), Some(900), and None, then reload and verify all round-trip.
    let make_handoff = |id: &str, timeout_secs: Option<u64>| Handoff {
        id: id.into(),
        workflow: "direct".into(),
        project_id: Some("proj-t".into()),
        title: format!("Handoff {id}"),
        panel: None,
        state: HandoffState::Running,
        workflow_state: json!({ "step": "queued" }),
        outcome: None,
        asks: Vec::new(),
        outstanding: Vec::new(),
        origin: Origin {
            frontend: "telegram".into(),
            principal_id: "tg:1001".into(),
            level: AdminLevel::Admin,
        },
        reply_chat_id: Some(-500),
        last_report_changed_files: Vec::new(),
        timeout_secs,
        created_at: 1_700_000_010,
        updated_at: 1_700_000_020,
    };

    db_v3
        .upsert_handoff(&make_handoff("h-zero", Some(0)))
        .unwrap();
    db_v3
        .upsert_handoff(&make_handoff("h-pos", Some(900)))
        .unwrap();
    db_v3.upsert_handoff(&make_handoff("h-none", None)).unwrap();

    drop(db_v3);
    let reopened = ServerDb::open(&db_path).unwrap();
    let loaded = reopened.load_handoffs().unwrap();
    assert_eq!(loaded["h-v2-legacy"].timeout_secs, None);
    assert_eq!(loaded["h-zero"].timeout_secs, Some(0));
    assert_eq!(loaded["h-pos"].timeout_secs, Some(900));
    assert_eq!(loaded["h-none"].timeout_secs, None);

    // Verify ON CONFLICT DO UPDATE transitions Some(900) -> Some(0) -> None.
    reopened
        .upsert_handoff(&make_handoff("h-pos", Some(0)))
        .unwrap();
    assert_eq!(
        reopened.load_handoffs().unwrap()["h-pos"].timeout_secs,
        Some(0)
    );
    reopened
        .upsert_handoff(&make_handoff("h-pos", None))
        .unwrap();
    assert_eq!(
        reopened.load_handoffs().unwrap()["h-pos"].timeout_secs,
        None
    );

    // 4. Downgrade from v3 to v2 must be refused.
    drop(reopened);
    assert!(ServerDb::open_at_version(&db_path, 2).is_err());
}

#[test]
fn legacy_json_import_is_lossless_idempotent_and_creates_0600_backups() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // 1. Seed legacy JSON files using existing stores.
    let projects_path = root.join("projects.json");
    {
        let reg = ProjectRegistry::open(Some(projects_path.clone())).unwrap();
        let created = reg
            .create(
                ProjectSpec {
                    id: "proj-x".into(),
                    name: "Project X".into(),
                    worker_id: "worker-1".into(),
                    subdir: "apps/x".into(),
                    escape: EscapePolicy {
                        mode: EscapeMode::Preapproved,
                        grants: vec![PreapprovedGrant {
                            path: "shared".into(),
                            access: ScopeAccess::Read,
                            ttl_secs: 120,
                        }],
                        ..EscapePolicy::default()
                    },
                    workflow_default: Some("design_loop".into()),
                    ..Default::default()
                },
                "admin",
            )
            .unwrap();
        reg.set_net_policy(&created.id, NetPolicy::On).unwrap();
        reg.set_manager_session(&created.id, "mgr-sess-77").unwrap();
    }

    let targets_path = root.join(ACL_DIR).join("chat_targets.json");
    {
        let targets = ChatTargetStore::open(Some(targets_path.clone())).unwrap();
        targets
            .set(
                -500,
                Some(12),
                ChatTarget::Project {
                    project_id: "proj-x".into(),
                },
                99,
            )
            .unwrap();
        targets.set(99, None, ChatTarget::Main, 99).unwrap();
    }

    let acl_path = root.join(ACL_DIR).join(ACL_FILE_NAME);
    let admin_id = 1001;
    {
        let acl = TelegramAcl::load(Some(root));
        let cfg = tg_cfg(admin_id);
        acl.register_chat(
            &cfg,
            -500,
            "ops",
            ChatCap::Operator,
            admin_id,
            1_700_000_000,
        )
        .unwrap();
        acl.allow_user(
            &cfg,
            &UserTarget::Id(2002),
            UserRole::Operator,
            admin_id,
            1_700_000_000,
        )
        .unwrap();
    }

    let schedules_path = root.join("main_agent").join("schedules.json");
    let sch_id;
    {
        let sched = ScheduleStore::open(schedules_path.clone()).unwrap();
        let s = sched
            .create(
                NewSchedule {
                    label: "daily".into(),
                    prompt: "summarize status".into(),
                    delay_secs: 60,
                    interval_secs: Some(3600),
                    reply_chat_id: Some(-500),
                    created_by: "tg:1001".into(),
                    level: AdminLevel::Operator,
                },
                1_700_000_000,
            )
            .unwrap();
        sch_id = s.id;
    }

    let handoffs_dir = root.join("main_agent").join("handoffs");
    std::fs::create_dir_all(&handoffs_dir).unwrap();
    let handoff_path = handoffs_dir.join("h-legacy-1.json");
    let handoff = Handoff {
        id: "h-legacy-1".into(),
        workflow: "direct".into(),
        project_id: Some("proj-x".into()),
        title: "Legacy Handoff".into(),
        panel: None,
        state: HandoffState::Done,
        workflow_state: json!({ "step": "finished" }),
        outcome: Some(workflow_core::Outcome::Completed {
            summary: "ok".into(),
        }),
        asks: Vec::new(),
        outstanding: Vec::new(),
        origin: Origin {
            frontend: "telegram".into(),
            principal_id: "tg:1001".into(),
            level: AdminLevel::Admin,
        },
        reply_chat_id: Some(-500),
        last_report_changed_files: Vec::new(),
        timeout_secs: None,
        created_at: 1_700_000_001,
        updated_at: 1_700_000_009,
    };
    std::fs::write(&handoff_path, serde_json::to_vec_pretty(&handoff).unwrap()).unwrap();

    let handoffs_flat_path = root.join("handoffs.json");
    let mut handoff_flat = handoff.clone();
    handoff_flat.id = "h-legacy-flat".into();
    handoff_flat.title = "Flat Handoff".into();
    std::fs::write(
        &handoffs_flat_path,
        serde_json::to_vec_pretty(&vec![&handoff_flat]).unwrap(),
    )
    .unwrap();

    let tokens_path = root.join("tokens.json");
    let created_tok = {
        let ts = TokenStore::new(Some(tokens_path.clone()), None, None, None).unwrap();
        ts.create_with_at(
            "ci-ctl",
            Role::Ctl,
            CreateTokenOpts {
                ttl_secs: Some(7200),
                scope: Some(TokenScope {
                    workers: vec!["tag:prod".into()],
                    actions: vec!["list".into()],
                    tools: vec!["read".into()],
                }),
                ..Default::default()
            },
            1_700_000_000,
        )
        .unwrap()
    };

    // Read-only accounts/registry.json fixture (must NEVER be renamed or modified!).
    let accounts_dir = root.join("accounts");
    std::fs::create_dir_all(&accounts_dir).unwrap();
    let registry_path = accounts_dir.join("registry.json");
    let registry_bytes = serde_json::to_vec_pretty(&json!({
        "version": 1,
        "accounts": [{
            "name": "claude-main",
            "backend": "claude",
            "tags": ["fast"],
            "enabled": true,
            "created_at": 1_700_000_000u64,
            "priority": 10
        }]
    }))
    .unwrap();
    std::fs::write(&registry_path, &registry_bytes).unwrap();

    // 2. Open ServerDb and run import_legacy_json.
    let db = Arc::new(ServerDb::open(root.join(DB_FILE_NAME)).unwrap());
    let mut layout = LegacyJsonPaths::from_data_dir(root, Some(&tokens_path));
    layout.accounts_registry = Some(registry_path.clone());

    let report = import_legacy_json(&db, &layout).unwrap();
    assert_eq!(report.projects.imported, 1);
    assert_eq!(report.chat_targets.imported, 2);
    assert_eq!(report.telegram_acl.imported, 2);
    assert_eq!(report.schedules.imported, 1);
    assert_eq!(report.handoffs.imported, 2);
    assert_eq!(report.tokens.imported, 1);
    assert_eq!(report.accounts_mirror.imported, 1);

    // Server-owned JSON files were moved to .migrated.bak (0600); original paths are gone.
    for migrated in [
        &projects_path,
        &targets_path,
        &acl_path,
        &schedules_path,
        &handoff_path,
        &handoffs_flat_path,
        &tokens_path,
    ] {
        assert!(
            !migrated.exists(),
            "{} should be renamed",
            migrated.display()
        );
        let bak = import::migrated_backup_path(migrated);
        assert!(bak.exists(), "missing backup {}", bak.display());
        #[cfg(unix)]
        assert_eq!(mode_of(&bak), 0o600);
    }

    // Human-only accounts/registry.json is untouched and NOT renamed!
    assert!(registry_path.exists());
    assert!(!import::migrated_backup_path(&registry_path).exists());
    assert_eq!(std::fs::read(&registry_path).unwrap(), registry_bytes);

    // 3. Re-running import_legacy_json is idempotent (all skipped via import_markers).
    let second = import_legacy_json(&db, &layout).unwrap();
    assert_eq!(second.total_imported(), 0);
    assert!(second.projects.skipped_existing_marker);
    assert!(second.chat_targets.skipped_existing_marker);
    assert!(second.telegram_acl.skipped_existing_marker);
    assert!(second.schedules.skipped_existing_marker);
    assert!(second.handoffs.skipped_existing_marker);
    assert!(second.tokens.skipped_existing_marker);
    assert!(second.accounts_mirror.skipped_existing_marker);

    // 4. Verify 100% lossless round-trip through store APIs.
    let reg = ProjectRegistry::open_with_db(None, Arc::clone(&db)).unwrap();
    let proj = reg.get("proj-x").unwrap();
    assert_eq!(proj.escape.net_policy, NetPolicy::On);
    assert_eq!(proj.manager_session_id.as_deref(), Some("mgr-sess-77"));
    assert_eq!(proj.workflow_default.as_deref(), Some("design_loop"));

    let targets = ChatTargetStore::open_with_db(None, Arc::clone(&db)).unwrap();
    assert_eq!(
        targets.resolve(-500, Some(12)),
        ChatTarget::Project {
            project_id: "proj-x".into()
        }
    );
    assert_eq!(targets.resolve(99, None), ChatTarget::Main);

    let acl = TelegramAcl::load_with_db(None, Arc::clone(&db));
    assert!(acl.load_error().is_none());
    let cfg = tg_cfg(admin_id);
    assert_eq!(acl.dynamic_chat_cap(&cfg, -500), Some(ChatCap::Operator));
    assert_eq!(acl.user_role(&cfg, 2002), Some(UserRole::Operator));

    let sched = ScheduleStore::open_with_db(schedules_path, Arc::clone(&db)).unwrap();
    assert_eq!(sched.get(&sch_id).unwrap().label, "daily");

    let loaded_handoffs = db.load_handoffs().unwrap();
    assert_eq!(loaded_handoffs["h-legacy-1"].title, "Legacy Handoff");
    assert_eq!(loaded_handoffs["h-legacy-1"].reply_chat_id, Some(-500));
    assert_eq!(loaded_handoffs["h-legacy-flat"].title, "Flat Handoff");

    let tokens = TokenStore::new_with_db(None, None, None, None, Arc::clone(&db)).unwrap();
    let peer: SocketAddr = "127.0.0.1:4000".parse().unwrap();
    let auth = tokens
        .authenticate_at(Role::Ctl, Some(&created_tok.secret), peer, 1_700_000_100)
        .unwrap();
    assert_eq!(auth.token_id, created_tok.view.id);
    assert_eq!(auth.scope.unwrap().tools, vec!["read"]);

    let mirror = db.load_accounts_mirror().unwrap();
    assert_eq!(
        mirror,
        vec![Account {
            name: "claude-main".into(),
            backend: AccountBackend::Claude,
            tags: BTreeSet::from(["fast".to_string()]),
            enabled: true,
            created_at: 1_700_000_000,
            priority: 10,
        }]
    );

    let oai = Account {
        name: "oai-main".into(),
        backend: AccountBackend::Chatgpt,
        tags: BTreeSet::new(),
        enabled: true,
        created_at: 1_700_000_200,
        priority: 100,
    };
    let reg_dir = tempfile::tempdir().unwrap();
    let reg_path = reg_dir.path().join("registry.json");
    std::fs::write(
        &reg_path,
        serde_json::to_vec(&serde_json::json!({ "version": 1, "accounts": [oai.clone()] }))
            .unwrap(),
    )
    .unwrap();
    crate::db::sync_accounts_mirror(&db, &reg_path).unwrap();
    assert_eq!(db.load_accounts_mirror().unwrap(), vec![oai]);
}

#[cfg(unix)]
#[test]
fn json_import_refuses_symlinks_and_insecure_tokens() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let db = ServerDb::open_in_memory().unwrap();

    // Symlinked projects.json is refused and leaves no marker.
    let target = dir.path().join("real_projects.json");
    std::fs::write(&target, b"{}").unwrap();
    let link = dir.path().join("projects.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let layout = LegacyJsonPaths {
        projects: Some(link),
        ..Default::default()
    };
    assert!(import_legacy_json(&db, &layout).is_err());

    // World-readable tokens.json (0644) is refused.
    let tok_file = dir.path().join("tokens.json");
    std::fs::write(&tok_file, br#"{"version":1,"tokens":[]}"#).unwrap();
    std::fs::set_permissions(&tok_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let tok_layout = LegacyJsonPaths {
        tokens: Some(tok_file),
        ..Default::default()
    };
    assert!(import_legacy_json(&db, &tok_layout).is_err());

    // Symlinked mini_harness.db causes TelegramAcl::load to fail closed.
    let acl_dir = tempfile::tempdir().unwrap();
    let real = acl_dir.path().join("real.db");
    std::fs::write(&real, b"").unwrap();
    std::os::unix::fs::symlink(&real, acl_dir.path().join(DB_FILE_NAME)).unwrap();
    let acl = TelegramAcl::load(Some(acl_dir.path()));
    assert!(acl.load_error().is_some());
}

#[tokio::test]
async fn stores_persist_round_trip_through_server_db() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(DB_FILE_NAME);
    let db = Arc::new(ServerDb::open(&db_path).unwrap());

    // 1. ProjectRegistry round-trip + auto-attach from projects.json sibling
    {
        let reg = ProjectRegistry::open_with_db(None, Arc::clone(&db)).unwrap();
        reg.create(
            ProjectSpec {
                id: "svc-a".into(),
                name: "Service A".into(),
                worker_id: "w1".into(),
                subdir: "svcA".into(),
                ..Default::default()
            },
            "admin",
        )
        .unwrap();
        reg.set_permission(
            "svc-a",
            ProjectPermission {
                mode: PermissionMode::AutoAll,
                unattended_until: Some(1_800_000_000),
            },
        )
        .unwrap();
        reg.set_podman_policy("svc-a", PodmanPolicy::Ask).unwrap();
        reg.set_git_policy("svc-a", GitPolicy::On).unwrap();
        reg.set_podman_limits(
            "svc-a",
            &PodmanLimits {
                max_pids: 128,
                ..PodmanLimits::default()
            },
        )
        .unwrap();
    }
    let reg_reloaded = ProjectRegistry::open(Some(dir.path().join("projects.json"))).unwrap();
    let p = reg_reloaded.get("svc-a").unwrap();
    assert_eq!(p.permission.mode, PermissionMode::AutoAll);
    assert_eq!(p.escape.podman_policy, PodmanPolicy::Ask);
    assert_eq!(p.escape.git_policy, GitPolicy::On);
    assert_eq!(p.escape.podman_limits.max_pids, 128);
    reg_reloaded.delete("svc-a").unwrap();
    assert!(
        ProjectRegistry::open_with_db(None, Arc::clone(&db))
            .unwrap()
            .get("svc-a")
            .is_none()
    );

    // 2. ChatTargetStore round-trip + auto-attach from <data>/telegram/chat_targets.json
    let tg_dir = dir.path().join(ACL_DIR);
    std::fs::create_dir_all(&tg_dir).unwrap();
    {
        let targets = ChatTargetStore::open_with_db(None, Arc::clone(&db)).unwrap();
        targets
            .set(
                -777,
                Some(3),
                ChatTarget::Project {
                    project_id: "svc-b".into(),
                },
                55,
            )
            .unwrap();
    }
    let targets_reloaded = ChatTargetStore::open(Some(tg_dir.join("chat_targets.json"))).unwrap();
    assert_eq!(
        targets_reloaded.resolve(-777, Some(3)),
        ChatTarget::Project {
            project_id: "svc-b".into()
        }
    );

    // 3. TelegramAcl round-trip + auto-attach from <data>
    let cfg = tg_cfg(10);
    {
        let acl = TelegramAcl::load_with_db(None, Arc::clone(&db));
        acl.register_chat(&cfg, -777, "room", ChatCap::Admin, 10, 1_700_000_000)
            .unwrap();
        acl.allow_user(
            &cfg,
            &UserTarget::Username("alice".into()),
            UserRole::Operator,
            10,
            1_700_000_000,
        )
        .unwrap();
        acl.claim(&cfg, "alice", 22, 1_700_000_010).unwrap();
        acl.confirm_binding(&cfg, 22, "alice", 10, 1_700_000_020)
            .unwrap();
    }
    let acl_reloaded = TelegramAcl::load(Some(dir.path()));
    assert!(acl_reloaded.load_error().is_none());
    assert_eq!(
        acl_reloaded.dynamic_chat_cap(&cfg, -777),
        Some(ChatCap::Admin)
    );
    assert_eq!(acl_reloaded.user_role(&cfg, 22), Some(UserRole::Operator));

    // 4. ScheduleStore round-trip
    let sched_path = dir.path().join("schedules.json");
    let s1 = {
        let sched = ScheduleStore::open_with_db(sched_path.clone(), Arc::clone(&db)).unwrap();
        let s1 = sched
            .create(
                NewSchedule {
                    label: "one".into(),
                    prompt: "first".into(),
                    delay_secs: MIN_DELAY_SECS,
                    interval_secs: None,
                    reply_chat_id: None,
                    created_by: "admin".into(),
                    level: AdminLevel::Admin,
                },
                1_700_000_000,
            )
            .unwrap();
        let s2 = sched
            .create(
                NewSchedule {
                    label: "two".into(),
                    prompt: "second".into(),
                    delay_secs: MIN_DELAY_SECS,
                    interval_secs: Some(MIN_INTERVAL_SECS),
                    reply_chat_id: Some(-777),
                    created_by: "admin".into(),
                    level: AdminLevel::Operator,
                },
                1_700_000_000,
            )
            .unwrap();
        sched.advance(&s1.id, 1_700_000_100);
        s2
    };
    let sched_reloaded = ScheduleStore::open_with_db(sched_path, Arc::clone(&db)).unwrap();
    let list = sched_reloaded.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, s1.id);

    // 5. TokenStore round-trip (managed + activation + status + last_used flush)
    let created_secret;
    let act_secret;
    let act_id;
    {
        let ts = TokenStore::new_with_db(None, None, None, None, Arc::clone(&db)).unwrap();
        let tok = ts
            .create_with_at(
                "adm",
                Role::Admin,
                CreateTokenOpts {
                    admin_level: Some(AdminLevel::Operator),
                    ttl_secs: Some(3600),
                    ..Default::default()
                },
                1_700_000_000,
            )
            .unwrap();
        created_secret = tok.secret;
        let peer: SocketAddr = "127.0.0.1:9001".parse().unwrap();
        ts.authenticate_at(Role::Admin, Some(&created_secret), peer, 1_700_000_050)
            .unwrap();

        let act = ts
            .create_activation_at(
                "act-1",
                ActivationTokenOpts {
                    ttl_secs: Some(600),
                    max_uses: Some(2),
                    allowed_tags: vec!["linux".into()],
                    ..Default::default()
                },
                1_700_000_000,
            )
            .unwrap();
        act_id = act.view.id;
        act_secret = act.secret;
        ts.redeem_activation_at(&act_id, peer, 1_700_000_060)
            .unwrap();
    }
    let ts_reloaded = TokenStore::new_with_db(None, None, None, None, Arc::clone(&db)).unwrap();
    let peer: SocketAddr = "127.0.0.1:9002".parse().unwrap();
    let auth = ts_reloaded
        .authenticate_at(Role::Admin, Some(&created_secret), peer, 1_700_000_100)
        .unwrap();
    assert_eq!(auth.admin_level, Some(AdminLevel::Operator));
    let info = ts_reloaded
        .verify_activation_token_at(&act_secret, 1_700_000_100)
        .unwrap();
    assert_eq!(info.remaining_uses, Some(1));
    ts_reloaded
        .set_status(&act_id, TokenStatus::Frozen)
        .unwrap();

    // 6. AuditLog append-only JSONL + audit_index round-trip
    let audit_path = dir.path().join("audit.jsonl");
    {
        let log = AuditLog::open_with_db(&audit_path, Arc::clone(&db)).unwrap();
        log.ok(
            "fleet.exec",
            AuditActor::new("ctl").token("tk_1", "ops"),
            Some("w-1".into()),
            json!({ "command": "uname" }),
        );
        log.denied(
            "auth.worker",
            AuditActor::new("worker").peer_str("10.0.0.2:1234"),
            None,
            json!({}),
            "invalid_token",
        );
        let fleet_hits = log
            .query_indexed(&AuditQuery {
                action_prefix: Some("fleet.".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(fleet_hits.len(), 1);
        assert_eq!(fleet_hits[0].target.as_deref(), Some("w-1"));
        assert!(
            std::fs::read_to_string(&audit_path)
                .unwrap()
                .lines()
                .count()
                == 2
        );
    }
    // Reopen fresh DB handle and query audit_index directly.
    drop(db);
    let reopened_db = ServerDb::open(&db_path).unwrap();
    let denied_hits = reopened_db
        .query_audit_index(&AuditQuery {
            outcome: Some(AuditOutcome::Denied),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(denied_hits.len(), 1);
    assert_eq!(denied_hits[0].action, "auth.worker");

    // 7. Handoff persistence through MainAgentHub + FleetState startup wiring
    let fleet_dir = tempfile::tempdir().unwrap();
    let legacy_reg = ProjectRegistry::open(Some(fleet_dir.path().join("projects.json"))).unwrap();
    legacy_reg
        .create(
            ProjectSpec {
                id: "proj-h".into(),
                name: "Proj H".into(),
                worker_id: "w-1".into(),
                subdir: "h".into(),
                ..Default::default()
            },
            "test",
        )
        .unwrap();
    drop(legacy_reg);

    let legacy_tok =
        TokenStore::new(Some(fleet_dir.path().join("tokens.json")), None, None, None).unwrap();
    let legacy_created = legacy_tok.create("migrated-ctl", Role::Ctl).unwrap();
    drop(legacy_tok);

    let main_root = fleet_dir.path().join("main_agent");
    let state = Arc::new(
        FleetState::try_new(
            FleetServerConfig {
                token_store_path: Some(fleet_dir.path().join("tokens.json")),
                audit_log_path: Some(fleet_dir.path().join("audit.jsonl")),
                ..Default::default()
            },
            None,
        )
        .unwrap(),
    );
    assert!(state.projects.get("proj-h").is_some());
    assert!(
        state
            .tokens
            .authenticate(
                Role::Ctl,
                Some(&legacy_created.secret),
                "127.0.0.1:5000".parse().unwrap(),
            )
            .is_ok()
    );
    assert!(!fleet_dir.path().join("projects.json").exists());
    assert!(import::migrated_backup_path(&fleet_dir.path().join("projects.json")).exists());
    assert!(!fleet_dir.path().join("tokens.json").exists());
    assert!(import::migrated_backup_path(&fleet_dir.path().join("tokens.json")).exists());

    let agent_cfg = AdminAgentConfig {
        default_backend: BackendPreset::Custom,
        custom_cmd: Some("false".to_string()),
        fleet_addr: "127.0.0.1:1".to_string(),
        fleet_tls: None,
        ..Default::default()
    };
    let hub = MainAgentHub::new(
        state.admin_core(),
        agent_cfg.clone(),
        MainAgentOptions {
            root: Some(main_root.clone()),
            db: state.db(),
            ..Default::default()
        },
    )
    .unwrap();
    let handoff = hub
        .start_handoff(
            HandoffRequest {
                project_id: Some("proj-h".into()),
                title: "Persist me".into(),
                spec: "Check DB".into(),
                acceptance: vec![],
                workflow: Some("direct".into()),
                panel: None,
                timeout_secs: None,
            },
            Origin {
                frontend: "web".into(),
                principal_id: "cli:admin".into(),
                level: AdminLevel::Admin,
            },
        )
        .unwrap();
    let db_from_state = state.db().unwrap();
    assert!(
        db_from_state
            .load_handoffs()
            .unwrap()
            .contains_key(&handoff.id)
    );
    let _ = hub.cancel_handoff(&handoff.id);
    drop(hub);

    // Reloading MainAgentHub restores the handoff from SQLite.
    let hub2 = MainAgentHub::new(
        state.admin_core(),
        agent_cfg,
        MainAgentOptions {
            root: Some(main_root),
            db: state.db(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(hub2.handoff(&handoff.id).unwrap().title, "Persist me");

    // AuditLog attached by FleetState::try_new indexes new entries.
    let indexed = state
        .audit
        .query_indexed(&AuditQuery {
            action_prefix: Some("main.handoff".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(!indexed.is_empty());
}

#[test]
fn parse_account_backend_exact_roundtrip_and_rejects_unknown_or_mixed_case() {
    let db = ServerDb::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let reg_path = dir.path().join("registry.json");

    let expected = vec![
        Account {
            name: "acct-claude".into(),
            backend: AccountBackend::Claude,
            tags: BTreeSet::from(["t1".to_string()]),
            enabled: true,
            created_at: 1_700_000_001,
            priority: 1,
        },
        Account {
            name: "acct-agy".into(),
            backend: AccountBackend::Agy,
            tags: BTreeSet::new(),
            enabled: false,
            created_at: 1_700_000_002,
            priority: 2,
        },
        Account {
            name: "acct-chatgpt".into(),
            backend: AccountBackend::Chatgpt,
            tags: BTreeSet::from(["local".to_string()]),
            enabled: true,
            created_at: 1_700_000_003,
            priority: 3,
        },
    ];
    std::fs::write(
        &reg_path,
        serde_json::to_vec(&json!({ "version": 1, "accounts": &expected })).unwrap(),
    )
    .unwrap();
    assert_eq!(crate::db::sync_accounts_mirror(&db, &reg_path).unwrap(), 3);
    assert_eq!(db.load_accounts_mirror().unwrap(), expected);

    db.with_conn(|conn| {
        let mut stmt =
            conn.prepare("SELECT name, backend FROM accounts_mirror ORDER BY priority ASC")?;
        let stored: Vec<(String, String)> = stmt
            .query_map(rusqlite::params![], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        assert_eq!(
            stored,
            vec![
                ("acct-claude".into(), AccountBackend::Claude.label().into()),
                ("acct-agy".into(), AccountBackend::Agy.label().into()),
                (
                    "acct-chatgpt".into(),
                    AccountBackend::Chatgpt.label().into()
                ),
            ]
        );
        Ok(())
    })
    .unwrap();

    for bad_backend in ["CLAUDE", "codex", "", "opencode", " agy "] {
        db.with_conn(|conn| {
            conn.execute("DELETE FROM accounts_mirror", rusqlite::params![])?;
            conn.execute(
                "INSERT INTO accounts_mirror (
                    name, backend, tags_json, enabled, created_at, priority, synced_at
                 ) VALUES (?1, ?2, '[]', 1, 1700000000, 100, 1700000000)",
                rusqlite::params!["bad", bad_backend],
            )?;
            Ok(())
        })
        .unwrap();
        let err = db.load_accounts_mirror().unwrap_err();
        let sql_err = err.downcast_ref::<rusqlite::Error>();
        assert!(
            matches!(
                sql_err,
                Some(rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    _
                ))
            ),
            "expected FromSqlConversionFailure for {bad_backend:?}, got {err:?}"
        );
    }
}

#[test]
fn confined_project_flag_migrates_to_false_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(DB_FILE_NAME);
    {
        let db_v3 = ServerDb::open_at_version(&db_path, 3).unwrap();
        db_v3
            .with_conn_mut(|conn| {
                conn.execute(
                    "INSERT INTO projects (
                        id, name, worker_id, subdir, status, created_by, created_at,
                        manager_json, permission_json, escape_json
                     ) VALUES ('old', 'Old', 'w', 'old', 'active', 'op', 1,
                        '{}', '{\"mode\":\"ask\"}', '{}')",
                    rusqlite::params![],
                )?;
                Ok(())
            })
            .unwrap();
    }
    let db = ServerDb::open(&db_path).unwrap();
    let mut project = db.load_projects().unwrap().remove("old").unwrap();
    assert!(!project.confined);
    project.confined = true;
    db.upsert_project(&project).unwrap();
    assert!(db.load_projects().unwrap()["old"].confined);
}
