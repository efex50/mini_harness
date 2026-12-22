use super::*;
use std::ffi::OsString;
use tempfile::TempDir;

#[test]
fn role_parse_and_display_roundtrip() {
    for (raw, role) in [
        ("worker", Role::Worker),
        ("CLIENT", Role::Client),
        (" Ctl ", Role::Ctl),
        ("admin", Role::Admin),
    ] {
        let parsed: Role = raw.parse().unwrap();
        assert_eq!(parsed, role);
        assert_eq!(parsed.to_string().parse::<Role>().unwrap(), role);
    }
    assert!("root".parse::<Role>().is_err());
}

#[test]
fn managed_token_format_parse_and_constant_time_auth() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    let created = store.create("gpu-prod-1", Role::Worker).unwrap();
    assert!(created.view.id.starts_with("tk_"));
    assert_eq!(created.view.id.len(), 11);
    assert!(
        created
            .secret
            .starts_with(&format!("mht_{}_", created.view.id))
    );
    assert!(parse_managed_token(&created.secret).is_some());

    let peer: SocketAddr = "10.0.0.5:4100".parse().unwrap();
    let id = store
        .authenticate(Role::Worker, Some(&created.secret), peer)
        .unwrap();
    assert_eq!(id.token_id, created.view.id);
    assert_eq!(id.token_name, "gpu-prod-1");
    assert_eq!(id.role, Role::Worker);
    assert_eq!(id.source, TokenSource::Managed);

    // Wrong secret with valid id fails.
    let bad_secret = format!("mht_{}_{}", created.view.id, "0".repeat(64));
    assert_eq!(
        store
            .authenticate(Role::Worker, Some(&bad_secret), peer)
            .unwrap_err(),
        "unauthorized"
    );

    // Wrong role fails even with valid secret.
    assert_eq!(
        store
            .authenticate(Role::Client, Some(&created.secret), peer)
            .unwrap_err(),
        "unauthorized"
    );
    assert_eq!(
        store
            .authenticate(
                Role::Ctl,
                Some(&created.secret),
                "127.0.0.1:4100".parse().unwrap()
            )
            .unwrap_err(),
        "unauthorized"
    );
}

#[test]
fn status_transitions_and_revoked_is_terminal() {
    let store = TokenStore::new(None, Some("legacy-sec".into()), None, None).unwrap();
    let created = store.create("builder", Role::Worker).unwrap();
    let id = &created.view.id;
    let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();

    assert!(store.is_token_active(id));
    let frozen = store.set_status(id, TokenStatus::Frozen).unwrap();
    assert_eq!(frozen.status, TokenStatus::Frozen);
    assert!(!store.is_token_active(id));
    assert_eq!(
        store
            .authenticate(Role::Worker, Some(&created.secret), peer)
            .unwrap_err(),
        "token_frozen"
    );

    let unfrozen = store.set_status(id, TokenStatus::Active).unwrap();
    assert_eq!(unfrozen.status, TokenStatus::Active);
    assert!(store.is_token_active(id));
    assert!(
        store
            .authenticate(Role::Worker, Some(&created.secret), peer)
            .is_ok()
    );

    let revoked = store.set_status(id, TokenStatus::Revoked).unwrap();
    assert_eq!(revoked.status, TokenStatus::Revoked);
    assert!(!store.is_token_active(id));
    assert_eq!(
        store
            .authenticate(Role::Worker, Some(&created.secret), peer)
            .unwrap_err(),
        "unauthorized"
    );

    // Revoked is terminal: unfreeze or freeze must error.
    assert!(store.set_status(id, TokenStatus::Active).is_err());
    assert!(store.set_status(id, TokenStatus::Frozen).is_err());

    // CLI token can be frozen/unfrozen, not revoked.
    assert!(store.set_status("cli:legacy", TokenStatus::Frozen).is_ok());
    assert!(!store.is_token_active("cli:legacy"));
    assert_eq!(
        store
            .authenticate(Role::Worker, Some("legacy-sec"), peer)
            .unwrap_err(),
        "token_frozen"
    );
    assert!(
        store
            .set_status("cli:legacy", TokenStatus::Revoked)
            .is_err()
    );
    assert!(store.set_status("cli:legacy", TokenStatus::Active).is_ok());
    assert!(
        store
            .authenticate(Role::Worker, Some("legacy-sec"), peer)
            .is_ok()
    );
}

#[test]
fn freezing_or_revoking_last_token_never_reopens_open_mode() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    let loopback: SocketAddr = "127.0.0.1:5000".parse().unwrap();

    // Initially open for Worker.
    assert_eq!(
        store
            .authenticate(Role::Worker, None, loopback)
            .unwrap()
            .token_id,
        "open:worker"
    );
    // Presenting an arbitrary token even in open mode is rejected.
    assert_eq!(
        store
            .authenticate(Role::Worker, Some("bogus"), loopback)
            .unwrap_err(),
        "unauthorized"
    );

    let created = store.create("w1", Role::Worker).unwrap();
    // Now Worker requires token.
    assert_eq!(
        store
            .authenticate(Role::Worker, None, loopback)
            .unwrap_err(),
        "unauthorized"
    );

    // Freezing last worker token keeps open mode CLOSED.
    store
        .set_status(&created.view.id, TokenStatus::Frozen)
        .unwrap();
    assert_eq!(
        store
            .authenticate(Role::Worker, None, loopback)
            .unwrap_err(),
        "unauthorized"
    );

    // Revoking last worker token keeps open mode CLOSED.
    store
        .set_status(&created.view.id, TokenStatus::Revoked)
        .unwrap();
    assert_eq!(
        store
            .authenticate(Role::Worker, None, loopback)
            .unwrap_err(),
        "unauthorized"
    );

    // Unrelated roles (Client, Ctl on loopback) remain open.
    assert_eq!(
        store
            .authenticate(Role::Client, None, loopback)
            .unwrap()
            .token_id,
        "open:client"
    );
    assert_eq!(
        store
            .authenticate(Role::Ctl, None, loopback)
            .unwrap()
            .token_id,
        "open:ctl"
    );
}

#[test]
fn internal_ctl_token_loopback_only_and_not_persisted() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tokens.json");
    let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
    let internal = store.register_internal_ctl_token().unwrap();
    let main_internal = store.register_internal_main_ctl_token().unwrap();
    assert_ne!(internal, main_internal);
    let loopback: SocketAddr = "127.0.0.1:7777".parse().unwrap();
    let remote: SocketAddr = "192.168.1.10:7777".parse().unwrap();

    let auth = store
        .authenticate(Role::Ctl, Some(&internal), loopback)
        .unwrap();
    assert_eq!(auth.token_id, "internal:admin-agent");
    assert!(store.is_token_active(&auth.token_id));

    let main_auth = store
        .authenticate(Role::Ctl, Some(&main_internal), loopback)
        .unwrap();
    assert_eq!(main_auth.token_id, "internal:main-agent");
    assert_eq!(main_auth.token_name, "Main Agent");
    assert!(store.is_token_active(&main_auth.token_id));

    for tok in [&internal, &main_internal] {
        assert_eq!(
            store
                .authenticate(Role::Ctl, Some(tok), remote)
                .unwrap_err(),
            "unauthorized"
        );
        assert_eq!(
            store
                .authenticate(Role::Worker, Some(tok), loopback)
                .unwrap_err(),
            "unauthorized"
        );
    }
    assert!(!path.exists());
}

#[test]
fn atomic_save_reload_and_unix_permissions_enforcement() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("sub").join("tokens.json");

    let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
    let created = store.create("alpha", Role::Client).unwrap();
    assert!(path.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Reload works cleanly.
    let reloaded = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
    let list = reloaded.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, created.view.id);
    let peer: SocketAddr = "127.0.0.1:1234".parse().unwrap();
    assert!(
        reloaded
            .authenticate(Role::Client, Some(&created.secret), peer)
            .is_ok()
    );

    // World/group-readable 0644 file must be refused on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = TokenStore::new(Some(path.clone()), None, None, None)
            .err()
            .expect("0644 token store must be refused")
            .to_string();
        assert!(err.starts_with("refusing to load token store "), "{err}");
        assert!(err.contains("insecure permissions 0644"), "{err}");

        // Control: the mode was the only cause.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(TokenStore::new(Some(path.clone()), None, None, None).is_ok());
    }
}

#[test]
fn default_token_store_path_precedence() {
    let p1 = resolve_token_store_path(
        Some(&OsString::from("/custom/cfg")),
        Some(&OsString::from("/xdg/cfg")),
        Some(&OsString::from("/home/u")),
    );
    assert_eq!(p1, PathBuf::from("/custom/cfg/tokens.json"));

    let p2 = resolve_token_store_path(
        None,
        Some(&OsString::from("/xdg/cfg")),
        Some(&OsString::from("/home/u")),
    );
    assert_eq!(p2, PathBuf::from("/xdg/cfg/mini_harness/tokens.json"));

    let p3 = resolve_token_store_path(None, None, Some(&OsString::from("/home/u")));
    assert_eq!(
        p3,
        PathBuf::from("/home/u/.config/mini_harness/tokens.json")
    );
}

#[test]
fn token_name_validation_rules() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    assert!(store.create("valid name_01-prod.x", Role::Worker).is_ok());
    assert!(store.create("", Role::Worker).is_err());
    assert!(store.create("   ", Role::Worker).is_err());
    assert!(store.create(&"a".repeat(65), Role::Worker).is_err());
    assert!(store.create("bad/name", Role::Worker).is_err());
    assert!(store.create("bad:name", Role::Worker).is_err());
}

fn peer() -> SocketAddr {
    "10.0.0.5:4100".parse().unwrap()
}

#[test]
fn expired_token_is_rejected_and_listed_as_expired() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    let t0 = 1_000_000u64;
    let created = store
        .create_with_at(
            "ttl",
            Role::Worker,
            CreateTokenOpts {
                ttl_secs: Some(120),
                scope: None,
                ..Default::default()
            },
            t0,
        )
        .unwrap();
    assert_eq!(created.view.expires_at, Some(t0 + 120));
    assert!(!created.view.expired);
    assert!(
        store
            .authenticate_at(Role::Worker, Some(&created.secret), peer(), t0 + 119)
            .is_ok()
    );
    assert_eq!(
        store
            .authenticate_at(Role::Worker, Some(&created.secret), peer(), t0 + 120)
            .unwrap_err(),
        "token_expired"
    );
    assert_eq!(store.expired_active_ids(t0 + 119), Vec::<String>::new());
    assert_eq!(
        store.expired_active_ids(t0 + 120),
        vec![created.view.id.clone()]
    );
    assert!(store.mark_expiry_reported(&created.view.id));
    assert!(!store.mark_expiry_reported(&created.view.id));
    // Real clock is far past t0 + 120.
    assert!(store.list()[0].expired);
    assert!(!store.is_token_active(&created.view.id));
}

#[test]
fn ttl_bounds_are_validated() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    for ttl in [0, 59, MAX_TOKEN_TTL_SECS + 1] {
        let opts = CreateTokenOpts {
            ttl_secs: Some(ttl),
            scope: None,
            ..Default::default()
        };
        assert!(store.create_with("x", Role::Worker, opts).is_err(), "{ttl}");
    }
    for ttl in [60, MAX_TOKEN_TTL_SECS] {
        let opts = CreateTokenOpts {
            ttl_secs: Some(ttl),
            scope: None,
            ..Default::default()
        };
        assert!(store.create_with("x", Role::Worker, opts).is_ok(), "{ttl}");
    }
}

#[test]
fn old_json_without_expiry_or_scope_loads() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tokens.json");
    let hash = sha256_hex(b"abc");
    let raw = format!(
        r#"{{"version":1,"tokens":[{{"id":"tk_00000001","name":"old","role":"ctl","status":"active","secret_hash":"{hash}","created_at":5,"last_used_at":null,"last_used_peer":null}}]}}"#
    );
    write_atomic_secure(&path, raw.as_bytes()).unwrap();
    let store = TokenStore::new(Some(path), None, None, None).unwrap();
    let views = store.list();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].expires_at, None);
    assert!(!views[0].expired);
    assert_eq!(views[0].scope, None);
}

#[test]
fn scope_round_trips_through_disk_and_auth() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tokens.json");
    let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
    let created = store
        .create_with(
            "scoped",
            Role::Ctl,
            CreateTokenOpts {
                ttl_secs: Some(3600),
                scope: Some(TokenScope {
                    workers: vec![" tag:web, w-1 ".into(), "w-1".into()],
                    actions: vec!["Exec".into(), "list".into(), "exec".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let expect = TokenScope {
        workers: vec!["tag:web".into(), "w-1".into()],
        actions: vec!["exec".into(), "list".into()],
        ..Default::default()
    };
    assert_eq!(created.view.scope.as_ref(), Some(&expect));

    let reloaded = TokenStore::new(Some(path), None, None, None).unwrap();
    let ident = reloaded
        .authenticate(
            Role::Ctl,
            Some(&created.secret),
            "127.0.0.1:1".parse().unwrap(),
        )
        .unwrap();
    assert_eq!(ident.scope, Some(expect));
    assert!(reloaded.list()[0].expires_at.is_some());
}

#[test]
fn scope_validation_and_role_restriction() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    let scope = || {
        Some(TokenScope {
            workers: vec!["w-1".into()],
            actions: vec![],
            ..Default::default()
        })
    };
    for role in [Role::Worker, Role::Client] {
        let err = store
            .create_with(
                "x",
                role,
                CreateTokenOpts {
                    ttl_secs: None,
                    scope: scope(),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("only supported for ctl"), "{err}");
    }
    let bad_action = TokenScope {
        workers: vec![],
        actions: vec!["rm".into()],
        ..Default::default()
    };
    assert!(
        store
            .create_with(
                "x",
                Role::Ctl,
                CreateTokenOpts {
                    ttl_secs: None,
                    scope: Some(bad_action),
                    ..Default::default()
                }
            )
            .is_err()
    );
    // An empty scope normalizes to unrestricted.
    let created = store
        .create_with(
            "x",
            Role::Ctl,
            CreateTokenOpts {
                ttl_secs: None,
                scope: Some(TokenScope::default()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(created.view.scope, None);

    // G6: the new per-tool actions are accepted scope actions.
    let mut sc = TokenScope::default();
    for a in ["edit", "subagent"] {
        sc.actions.push(a.into());
    }
    assert!(
        store
            .create_with(
                "x",
                Role::Ctl,
                CreateTokenOpts {
                    ttl_secs: None,
                    scope: Some(sc),
                    ..Default::default()
                }
            )
            .is_ok()
    );
}

#[test]
fn worker_cli_token_never_authenticates_as_client_g5() {
    // `--worker-token` is a worker credential; presenting it to a client (legacy ACP)
    // connection must fail, with or without a separate legacy token configured.
    let store = TokenStore::new(
        None,
        None,
        Some("worker-secret-0123456789abcdef".into()),
        None,
    )
    .unwrap();
    let peer: SocketAddr = "127.0.0.1:6000".parse().unwrap();
    assert_eq!(
        store
            .authenticate(Role::Worker, Some("worker-secret-0123456789abcdef"), peer)
            .unwrap()
            .token_id,
        "cli:worker"
    );
    assert_eq!(
        store
            .authenticate(Role::Client, Some("worker-secret-0123456789abcdef"), peer)
            .unwrap_err(),
        "unauthorized"
    );

    // With both configured, only the legacy token opens client connections.
    let store2 = TokenStore::new(
        None,
        Some("legacy-client-secret-0123456789".into()),
        Some("worker-secret-0123456789abcdef".into()),
        None,
    )
    .unwrap();
    assert_eq!(
        store2
            .authenticate(Role::Client, Some("legacy-client-secret-0123456789"), peer)
            .unwrap()
            .token_id,
        "cli:legacy"
    );
    assert_eq!(
        store2
            .authenticate(Role::Client, Some("worker-secret-0123456789abcdef"), peer)
            .unwrap_err(),
        "unauthorized"
    );

    // Open-mode client role is not granted just because a worker token exists.
    let store3 = TokenStore::new(
        None,
        None,
        Some("worker-secret-0123456789abcdef".into()),
        None,
    )
    .unwrap();
    // No client-role credential and no client records => open is allowed (loopback only
    // matters for ctl); verify worker token does not satisfy the client role.
    assert_eq!(
        store3
            .authenticate(Role::Client, Some("worker-secret-0123456789abcdef"), peer)
            .unwrap_err(),
        "unauthorized"
    );
}

#[test]
fn scope_action_for_tool_maps_read_only_and_mutating_tools_g6() {
    assert_eq!(crate::fleet::tokens::action_for_tool("ls"), "tool");
    assert_eq!(crate::fleet::tokens::action_for_tool("read"), "tool");
    assert_eq!(crate::fleet::tokens::action_for_tool(" Read "), "tool");
    assert_eq!(crate::fleet::tokens::action_for_tool("worker_read"), "tool");
    assert_eq!(crate::fleet::tokens::action_for_tool("search"), "tool");
    assert_eq!(crate::fleet::tokens::action_for_tool("shell"), "exec");
    assert_eq!(crate::fleet::tokens::action_for_tool("edit"), "edit");
    // Every proxy name derives its action from the descriptor rule.
    assert_eq!(crate::fleet::tokens::action_for_tool("worker_ls"), "tool");
    assert_eq!(
        crate::fleet::tokens::action_for_tool("worker_search"),
        "tool"
    );
    assert_eq!(crate::fleet::tokens::action_for_tool("worker_edit"), "edit");
    assert_eq!(
        crate::fleet::tokens::action_for_tool("worker_shell"),
        "exec"
    );
    assert_eq!(
        crate::fleet::tokens::action_for_tool("subagent"),
        "subagent"
    );
    // Unknown and non-descriptor `worker_*` tools fail closed: they require `exec`.
    for name in ["mystery", "worker_subagent", "worker_unknown"] {
        assert_eq!(
            crate::fleet::tokens::action_for_tool(name),
            "exec",
            "{name}"
        );
    }
}

#[test]
fn verify_principal_token_checks_provenance_lifecycle_and_open_mode() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    // Open mode permits `open:ctl` until a managed ctl token exists.
    assert!(
        store
            .verify_principal_token_at("open:ctl", 1_000)
            .unwrap()
            .is_none()
    );

    // Internal, empty, worker, and malformed principals always fail closed.
    for denied in [
        "",
        "   ",
        "internal:main-agent",
        "internal:admin-agent",
        "main-inbox",
        "cli:worker",
        "cli:ctl",
        "cli:legacy",
        "tg:",
        "tk_missing",
        "unknown-principal",
    ] {
        assert!(
            store.verify_principal_token_at(denied, 1_000).is_err(),
            "principal `{denied}` must be rejected"
        );
    }
    assert!(
        store
            .verify_principal_token_at("cli:admin", 1_000)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .verify_principal_token_at("tg:12345", 1_000)
            .unwrap()
            .is_none()
    );

    let ctl = store
        .create_with_at(
            "ctl-main",
            Role::Ctl,
            CreateTokenOpts {
                ttl_secs: Some(60),
                scope: Some(TokenScope {
                    actions: vec!["tool".into()],
                    tools: vec!["read".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            1_000,
        )
        .unwrap();
    // Adding a managed ctl token disables `open:ctl`.
    assert_eq!(
        store
            .verify_principal_token_at("open:ctl", 1_000)
            .unwrap_err(),
        "open mode disabled"
    );
    let grant = store
        .verify_principal_token_at(&ctl.view.id, 1_059)
        .unwrap()
        .unwrap();
    assert_eq!(grant.role, Role::Ctl);
    assert!(grant.active);
    assert_eq!(grant.scope.as_ref().unwrap().tools, vec!["read"]);
    // Expiry.
    assert_eq!(
        store
            .verify_principal_token_at(&ctl.view.id, 1_060)
            .unwrap_err(),
        "token_expired"
    );
    // Freeze and revoke.
    store.set_status(&ctl.view.id, TokenStatus::Frozen).unwrap();
    assert_eq!(
        store
            .verify_principal_token_at(&ctl.view.id, 1_010)
            .unwrap_err(),
        "token_frozen"
    );
    store
        .set_status(&ctl.view.id, TokenStatus::Revoked)
        .unwrap();
    assert_eq!(
        store
            .verify_principal_token_at(&ctl.view.id, 1_010)
            .unwrap_err(),
        "token_revoked"
    );
}

#[test]
fn empty_cli_secrets_are_rejected_and_weak_ones_warned_g8() {
    assert!(
        TokenStore::new(None, Some("   ".into()), None, None).is_err(),
        "empty CLI secret must be rejected"
    );
    use super::util::weak_secret_warning;
    let low_diversity = "xyxyxyxyxyxyxyxyxyxyxyxyxyxyxyxyxyxy";
    for secret in ["zq7short", low_diversity] {
        let warning = weak_secret_warning("CLI --token", secret).expect("weak secret is flagged");
        assert!(warning.contains("CLI --token looks weak"));
        assert!(!warning.contains(secret), "the warning leaks the secret");
    }
    let strong = "0123456789abcdefghijklmnopqrstuvwxyz";
    assert!(weak_secret_warning("CLI --token", strong).is_none());
    assert_eq!(MIN_RECOMMENDED_SECRET_LEN, 32);
}
#[test]
fn admin_tokens_are_role_separated_and_need_a_level() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
    assert!(store.create("a", Role::Admin).is_err());
    let bad = CreateTokenOpts {
        admin_level: Some(AdminLevel::Viewer),
        ..Default::default()
    };
    assert!(store.create_with("a", Role::Worker, bad.clone()).is_err());
    let admin = store.create_with("ops", Role::Admin, bad).unwrap();
    assert_eq!(admin.view.admin_level, Some(AdminLevel::Viewer));
    let id = store
        .authenticate(Role::Admin, Some(&admin.secret), peer)
        .unwrap();
    assert_eq!(id.admin_level, Some(AdminLevel::Viewer));
    // Admin-panel token is useless on every fleet handshake.
    for role in [Role::Worker, Role::Client, Role::Ctl] {
        assert!(
            store.authenticate(role, Some(&admin.secret), peer).is_err(),
            "{role}"
        );
    }
    // And fleet tokens are useless for the admin panel.
    for role in [Role::Worker, Role::Client, Role::Ctl] {
        let t = store.create(&format!("t-{role}"), role).unwrap();
        assert!(
            store
                .authenticate(Role::Admin, Some(&t.secret), peer)
                .is_err(),
            "{role}"
        );
    }
    // Never open without credentials.
    assert!(store.authenticate(Role::Admin, None, peer).is_err());
    assert!(AdminLevel::Viewer < AdminLevel::Operator);
    assert!(AdminLevel::Operator < AdminLevel::Admin);
}

#[test]
fn enrollment_token_binds_once_clears_expiry_and_rejects_second_worker() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tokens.json");
    let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
    let t0 = 1_000_000u64;

    // Non-worker roles cannot be enrollment tokens.
    assert!(
        store
            .create_with_at(
                "bad",
                Role::Ctl,
                CreateTokenOpts {
                    enroll: true,
                    ..Default::default()
                },
                t0,
            )
            .is_err()
    );

    // Default TTL is 900s, clamped to 60..=86400.
    let default_ttl = store
        .create_with_at(
            "enr-default",
            Role::Worker,
            CreateTokenOpts {
                enroll: true,
                ..Default::default()
            },
            t0,
        )
        .unwrap();
    assert!(default_ttl.view.enroll);
    assert_eq!(default_ttl.view.bound_worker, None);
    assert_eq!(default_ttl.view.expires_at, Some(t0 + 900));

    let clamped_low = store
        .create_with_at(
            "enr-low",
            Role::Worker,
            CreateTokenOpts {
                ttl_secs: Some(5),
                enroll: true,
                ..Default::default()
            },
            t0,
        )
        .unwrap();
    assert_eq!(clamped_low.view.expires_at, Some(t0 + 60));

    let clamped_high = store
        .create_with_at(
            "enr-high",
            Role::Worker,
            CreateTokenOpts {
                ttl_secs: Some(999_999),
                enroll: true,
                ..Default::default()
            },
            t0,
        )
        .unwrap();
    assert_eq!(clamped_high.view.expires_at, Some(t0 + 86_400));

    // First bind succeeds and clears expires_at.
    let outcome = store
        .bind_enrollment_at(&default_ttl.view.id, "worker-a", t0 + 10)
        .unwrap();
    assert_eq!(outcome, BindOutcome::NewlyBound);

    let view = store
        .list()
        .into_iter()
        .find(|v| v.id == default_ttl.view.id)
        .unwrap();
    assert!(view.enroll);
    assert_eq!(view.bound_worker.as_deref(), Some("worker-a"));
    assert_eq!(view.expires_at, None);
    assert!(!view.expired);

    // Same worker can re-bind and authenticate even long after the original TTL.
    assert_eq!(
        store
            .bind_enrollment_at(&default_ttl.view.id, "worker-a", t0 + 100_000)
            .unwrap(),
        BindOutcome::AlreadyBound
    );
    assert!(
        store
            .authenticate_at(
                Role::Worker,
                Some(&default_ttl.secret),
                peer(),
                t0 + 100_000
            )
            .is_ok()
    );

    // Second worker id is rejected.
    assert_eq!(
        store
            .bind_enrollment_at(&default_ttl.view.id, "worker-b", t0 + 20)
            .unwrap_err(),
        BindError::AlreadyBound {
            bound_worker: "worker-a".to_string()
        }
    );

    // Persisted across reload.
    let reloaded = TokenStore::new(Some(path), None, None, None).unwrap();
    let reloaded_view = reloaded
        .list()
        .into_iter()
        .find(|v| v.id == default_ttl.view.id)
        .unwrap();
    assert!(reloaded_view.enroll);
    assert_eq!(reloaded_view.bound_worker.as_deref(), Some("worker-a"));
    assert_eq!(reloaded_view.expires_at, None);
    assert_eq!(
        reloaded.bind_enrollment(&default_ttl.view.id, "worker-b"),
        Err(BindError::AlreadyBound {
            bound_worker: "worker-a".to_string()
        })
    );
}

#[test]
fn enrollment_concurrent_bind_single_winner() {
    use std::sync::{Arc, Barrier};

    let store = Arc::new(TokenStore::new(None, None, None, None).unwrap());
    let created = store
        .create_with(
            "race",
            Role::Worker,
            CreateTokenOpts {
                enroll: true,
                ttl_secs: Some(900),
                ..Default::default()
            },
        )
        .unwrap();

    let barrier = Arc::new(Barrier::new(2));
    let results: Vec<Result<(), BindError>> = std::thread::scope(|s| {
        let h1 = s.spawn({
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let id = created.view.id.clone();
            move || {
                barrier.wait();
                store.bind_enrollment(&id, "worker-1")
            }
        });
        let h2 = s.spawn({
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let id = created.view.id.clone();
            move || {
                barrier.wait();
                store.bind_enrollment(&id, "worker-2")
            }
        });
        vec![h1.join().unwrap(), h2.join().unwrap()]
    });

    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let bound_err_count = results
        .iter()
        .filter(|r| matches!(r, Err(BindError::AlreadyBound { .. })))
        .count();
    assert_eq!(ok_count, 1, "{results:?}");
    assert_eq!(bound_err_count, 1, "{results:?}");
}

#[test]
fn old_json_without_enroll_fields_loads() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tokens.json");
    let hash = sha256_hex(b"abc");
    let raw = format!(
        r#"{{"version":1,"tokens":[{{"id":"tk_00000002","name":"legacy","role":"worker","status":"active","secret_hash":"{hash}","created_at":5,"last_used_at":null,"last_used_peer":null}}]}}"#
    );
    write_atomic_secure(&path, raw.as_bytes()).unwrap();
    let store = TokenStore::new(Some(path), None, None, None).unwrap();
    let views = store.list();
    assert_eq!(views.len(), 1);
    assert!(!views[0].enroll);
    assert_eq!(views[0].bound_worker, None);
    assert_eq!(views[0].max_uses, None);
    assert_eq!(views[0].uses_count, 0);
    assert!(!views[0].debug_unlimited);
    assert!(!views[0].activation);
    assert!(views[0].allowed_tags.is_empty());
    assert_eq!(views[0].reactivate_worker_id, None);
}

#[test]
fn activation_token_creation_requires_bounds_unless_debug_unlimited() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    let t0 = 1_000_000u64;

    // Omitting ttl_secs or max_uses without debug_unlimited=true fails.
    assert_eq!(
        store
            .create_activation_at(
                "no-ttl",
                ActivationTokenOpts {
                    ttl_secs: None,
                    max_uses: Some(1),
                    debug_unlimited: false,
                    ..Default::default()
                },
                t0,
            )
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some(
            "unlimited activation tokens (no expiry or unlimited uses) require debug_unlimited=true"
        )
    );
    assert_eq!(
        store
            .create_activation_at(
                "no-uses",
                ActivationTokenOpts {
                    ttl_secs: Some(300),
                    max_uses: None,
                    debug_unlimited: false,
                    ..Default::default()
                },
                t0,
            )
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some(
            "unlimited activation tokens (no expiry or unlimited uses) require debug_unlimited=true"
        )
    );
    assert_eq!(
        store
            .create_activation_at(
                "zero-uses",
                ActivationTokenOpts {
                    ttl_secs: Some(300),
                    max_uses: Some(0),
                    debug_unlimited: true,
                    ..Default::default()
                },
                t0,
            )
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some("max_uses must be at least 1 (or omitted with debug_unlimited=true for unlimited)")
    );
    // Invalid tag rejected.
    assert_eq!(
        store
            .create_activation_at(
                "bad-tag",
                ActivationTokenOpts {
                    ttl_secs: Some(300),
                    max_uses: Some(1),
                    allowed_tags: vec!["bad tag".to_string()],
                    ..Default::default()
                },
                t0,
            )
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some("tag `bad tag` may only contain [A-Za-z0-9._:/-]")
    );

    // Control: with both bounds and a valid tag creation succeeds; refusals stored nothing.
    assert!(store.list().is_empty());
    store
        .create_activation_at(
            "bounded",
            ActivationTokenOpts {
                ttl_secs: Some(300),
                max_uses: Some(1),
                allowed_tags: vec!["good-tag".to_string()],
                ..Default::default()
            },
            t0,
        )
        .unwrap();

    // Debug unlimited token works and persists.
    let dbg = store
        .create_debug_token_with_at("debug-open", vec!["gpu".into(), "dev".into()], t0)
        .unwrap();
    assert!(dbg.view.activation);
    assert!(dbg.view.debug_unlimited);
    assert_eq!(dbg.view.expires_at, None);
    assert_eq!(dbg.view.max_uses, None);
    assert_eq!(dbg.view.remaining_uses, None);
    assert!(!dbg.view.exhausted);
    assert_eq!(dbg.view.allowed_tags, vec!["dev", "gpu"]);
}

#[test]
fn activation_token_verify_redeem_exhaustion_and_persistence() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tokens.json");
    let store = TokenStore::new(Some(path.clone()), None, None, None).unwrap();
    let t0 = 1_000_000u64;

    let created = store
        .create_activation_at(
            "fleet-batch",
            ActivationTokenOpts {
                ttl_secs: Some(600),
                max_uses: Some(2),
                debug_unlimited: false,
                allowed_tags: vec!["gpu".into(), "linux".into()],
                reactivate_worker_id: None,
                require_approval: Some(true),
                enroll_compat: false,
            },
            t0,
        )
        .unwrap();
    assert_eq!(created.view.max_uses, Some(2));
    assert_eq!(created.view.uses_count, 0);
    assert_eq!(created.view.remaining_uses, Some(2));
    assert!(!created.view.exhausted);
    assert!(created.view.activation);

    // Verify does not consume a use.
    let v1 = store
        .verify_activation_token_at(&created.secret, t0 + 10)
        .unwrap();
    assert_eq!(v1.remaining_uses, Some(2));
    assert_eq!(v1.allowed_tags, vec!["gpu", "linux"]);
    assert_eq!(v1.require_approval, Some(true));

    // First redeem.
    let r1 = store
        .redeem_activation_at(&created.view.id, peer(), t0 + 20)
        .unwrap();
    assert_eq!(r1.remaining_uses, Some(1));

    // Reload from disk and verify remaining_uses == 1.
    let reloaded = TokenStore::new(Some(path), None, None, None).unwrap();
    let v2 = reloaded
        .verify_activation_token_at(&created.secret, t0 + 30)
        .unwrap();
    assert_eq!(v2.remaining_uses, Some(1));

    // Expired at t0 + 600.
    assert_eq!(
        reloaded
            .verify_activation_token_at(&created.secret, t0 + 600)
            .unwrap_err(),
        ActivationError::Expired
    );

    // Second redeem succeeds before expiry, then exhausted.
    let r2 = reloaded
        .redeem_activation_at(&created.view.id, peer(), t0 + 40)
        .unwrap();
    assert_eq!(r2.remaining_uses, Some(0));
    assert_eq!(
        reloaded
            .verify_activation_token_at(&created.secret, t0 + 41)
            .unwrap_err(),
        ActivationError::Exhausted
    );
    assert_eq!(
        reloaded
            .redeem_activation_at(&created.view.id, peer(), t0 + 41)
            .unwrap_err(),
        ActivationError::Exhausted
    );

    let view = reloaded
        .list()
        .into_iter()
        .find(|v| v.id == created.view.id)
        .unwrap();
    assert_eq!(view.uses_count, 2);
    assert_eq!(view.remaining_uses, Some(0));
    assert!(view.exhausted);
}

#[test]
fn reactivation_token_and_frozen_revoked_and_legacy_enroll_checks() {
    let store = TokenStore::new(None, None, None, None).unwrap();
    let t0 = 1_000_000u64;

    // Reactivation token cannot be debug_unlimited, multi-use, or missing TTL.
    assert_eq!(
        store
            .create_activation_at(
                "bad-re-1",
                ActivationTokenOpts {
                    ttl_secs: Some(300),
                    max_uses: Some(1),
                    debug_unlimited: true,
                    reactivate_worker_id: Some("w-1".into()),
                    ..Default::default()
                },
                t0,
            )
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some("reactivation tokens cannot have debug_unlimited=true")
    );
    assert_eq!(
        store
            .create_activation_at(
                "bad-re-2",
                ActivationTokenOpts {
                    ttl_secs: Some(300),
                    max_uses: Some(2),
                    reactivate_worker_id: Some("w-1".into()),
                    ..Default::default()
                },
                t0,
            )
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some("reactivation tokens must have max_uses=1")
    );
    assert_eq!(
        store
            .create_activation_at(
                "bad-re-3",
                ActivationTokenOpts {
                    ttl_secs: None,
                    max_uses: Some(1),
                    reactivate_worker_id: Some("w-1".into()),
                    ..Default::default()
                },
                t0,
            )
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some("reactivation tokens require a finite ttl_secs (never unlimited)")
    );

    assert!(store.list().is_empty());

    // Control: same worker id with bounded TTL and default uses succeeds.
    let react = store
        .create_activation_at(
            "react-w1",
            ActivationTokenOpts {
                ttl_secs: Some(300),
                max_uses: None,
                debug_unlimited: false,
                reactivate_worker_id: Some("w-1".into()),
                ..Default::default()
            },
            t0,
        )
        .unwrap();
    assert_eq!(react.view.max_uses, Some(1));
    assert_eq!(react.view.reactivate_worker_id.as_deref(), Some("w-1"));
    assert!(!react.view.debug_unlimited);
    assert_eq!(
        store
            .set_debug_unlimited(&react.view.id)
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some("reactivation tokens cannot be marked debug_unlimited")
    );

    // Freeze/unfreeze/revoke checks.
    store
        .set_status(&react.view.id, TokenStatus::Frozen)
        .unwrap();
    assert_eq!(
        store
            .verify_activation_token_at(&react.secret, t0 + 10)
            .unwrap_err(),
        ActivationError::Frozen
    );
    store
        .set_status(&react.view.id, TokenStatus::Active)
        .unwrap();
    assert!(
        store
            .verify_activation_token_at(&react.secret, t0 + 10)
            .is_ok()
    );
    store
        .set_status(&react.view.id, TokenStatus::Revoked)
        .unwrap();
    assert_eq!(
        store
            .verify_activation_token_at(&react.secret, t0 + 10)
            .unwrap_err(),
        ActivationError::Unauthorized
    );

    // Legacy worker enroll token bound to a worker is treated as Exhausted for activation.
    let legacy_enr = store
        .create_with_at(
            "legacy-enr",
            Role::Worker,
            CreateTokenOpts {
                enroll: true,
                ttl_secs: Some(300),
                ..Default::default()
            },
            t0,
        )
        .unwrap();
    assert!(
        store
            .verify_activation_token_at(&legacy_enr.secret, t0 + 5)
            .is_ok()
    );
    store
        .bind_enrollment_at(&legacy_enr.view.id, "old-w", t0 + 5)
        .unwrap();
    assert_eq!(
        store
            .verify_activation_token_at(&legacy_enr.secret, t0 + 6)
            .unwrap_err(),
        ActivationError::Exhausted
    );

    // Non-worker token is rejected.
    let ctl = store.create("ctl", Role::Ctl).unwrap();
    assert_eq!(
        store
            .verify_activation_token_at(&ctl.secret, t0 + 6)
            .unwrap_err(),
        ActivationError::Unauthorized
    );

    // set_debug_unlimited works on regular worker tokens.
    let plain_worker = store.create("plain-w", Role::Worker).unwrap();
    let dbg_view = store.set_debug_unlimited(&plain_worker.view.id).unwrap();
    assert!(dbg_view.debug_unlimited);
}
