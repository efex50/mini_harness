//! Serialization fixtures for the public token wire shape.
//!
//! Every expected JSON string below is written by hand (independent oracle) in the exact field
//! order the server has always emitted, so `to_string` equality also pins byte-level output.

use harness_wire::tokens::{AdminLevel, Role, TokenScope, TokenSource, TokenStatus, TokenView};
use serde_json::{Value, json};

/// Managed ctl token with a scope; optional/skip-if-empty fields absent.
const MANAGED_JSON: &str = concat!(
    r#"{"id":"tk_0a1b2c3d","name":"ops-ctl","role":"ctl","status":"active","#,
    r#""effective_status":"active","source":"managed","created_at":1700000000,"#,
    r#""last_used_at":1700000100,"last_used_peer":"10.0.0.5:4242","active_connections":2,"#,
    r#""connected_ids":["c-1","c-2"],"expires_at":1700086400,"expired":false,"#,
    r#""expiring_soon":true,"scope":{"workers":["tag:web"],"actions":["list","exec"],"#,
    r#""tools":["read"]},"enroll":false,"uses_count":0,"exhausted":false,"#,
    r#""debug_unlimited":false,"activation":false}"#,
);

/// CLI-provided token (`--ctl-token`): no expiry, no scope, never used.
const CLI_JSON: &str = concat!(
    r#"{"id":"cli:ctl","name":"CLI --ctl-token","role":"ctl","status":"active","#,
    r#""effective_status":"active","source":"cli","created_at":1700000000,"#,
    r#""last_used_at":null,"last_used_peer":null,"active_connections":0,"connected_ids":[],"#,
    r#""expires_at":null,"expired":false,"expiring_soon":false,"scope":null,"#,
    r#""enroll":false,"uses_count":0,"exhausted":false,"debug_unlimited":false,"#,
    r#""activation":false}"#,
);

/// Every optional field present (admin level, enrollment binding, use limits, activation).
const FULL_JSON: &str = concat!(
    r#"{"id":"tk_ffffffff","name":"full","role":"admin","status":"frozen","#,
    r#""effective_status":"frozen","source":"managed","created_at":1,"#,
    r#""last_used_at":2,"last_used_peer":"peer","active_connections":0,"connected_ids":[],"#,
    r#""expires_at":3,"expired":false,"expiring_soon":false,"scope":null,"#,
    r#""admin_level":"operator","enroll":true,"bound_worker":"w-3","max_uses":5,"#,
    r#""uses_count":2,"remaining_uses":3,"exhausted":false,"debug_unlimited":false,"#,
    r#""activation":true,"allowed_tags":["gpu"],"reactivate_worker_id":"w-7"}"#,
);

/// What the first released server emitted: no effective_status / expiring_soon / admin_level /
/// enroll / max_uses / ... (all added later), and `last_used_*` simply absent.
const LEGACY_JSON: &str = concat!(
    r#"{"id":"tk_00000001","name":"old","role":"client","status":"revoked","#,
    r#""source":"managed","created_at":1600000000,"active_connections":0,"#,
    r#""connected_ids":[]}"#,
);

fn managed_view() -> TokenView {
    TokenView {
        id: "tk_0a1b2c3d".into(),
        name: "ops-ctl".into(),
        role: Role::Ctl,
        status: TokenStatus::Active,
        effective_status: "active".into(),
        source: TokenSource::Managed,
        created_at: 1_700_000_000,
        last_used_at: Some(1_700_000_100),
        last_used_peer: Some("10.0.0.5:4242".into()),
        active_connections: 2,
        connected_ids: vec!["c-1".into(), "c-2".into()],
        expires_at: Some(1_700_086_400),
        expired: false,
        expiring_soon: true,
        scope: Some(TokenScope {
            workers: vec!["tag:web".into()],
            actions: vec!["list".into(), "exec".into()],
            tools: vec!["read".into()],
        }),
        admin_level: None,
        enroll: false,
        bound_worker: None,
        max_uses: None,
        uses_count: 0,
        remaining_uses: None,
        exhausted: false,
        debug_unlimited: false,
        activation: false,
        allowed_tags: Vec::new(),
        reactivate_worker_id: None,
    }
}

fn cli_view() -> TokenView {
    TokenView {
        id: "cli:ctl".into(),
        name: "CLI --ctl-token".into(),
        role: Role::Ctl,
        status: TokenStatus::Active,
        effective_status: "active".into(),
        source: TokenSource::Cli,
        created_at: 1_700_000_000,
        last_used_at: None,
        last_used_peer: None,
        active_connections: 0,
        connected_ids: Vec::new(),
        expires_at: None,
        expired: false,
        expiring_soon: false,
        scope: None,
        admin_level: None,
        enroll: false,
        bound_worker: None,
        max_uses: None,
        uses_count: 0,
        remaining_uses: None,
        exhausted: false,
        debug_unlimited: false,
        activation: false,
        allowed_tags: Vec::new(),
        reactivate_worker_id: None,
    }
}

fn full_view() -> TokenView {
    TokenView {
        id: "tk_ffffffff".into(),
        name: "full".into(),
        role: Role::Admin,
        status: TokenStatus::Frozen,
        effective_status: "frozen".into(),
        source: TokenSource::Managed,
        created_at: 1,
        last_used_at: Some(2),
        last_used_peer: Some("peer".into()),
        active_connections: 0,
        connected_ids: Vec::new(),
        expires_at: Some(3),
        expired: false,
        expiring_soon: false,
        scope: None,
        admin_level: Some(AdminLevel::Operator),
        enroll: true,
        bound_worker: Some("w-3".into()),
        max_uses: Some(5),
        uses_count: 2,
        remaining_uses: Some(3),
        exhausted: false,
        debug_unlimited: false,
        activation: true,
        allowed_tags: vec!["gpu".into()],
        reactivate_worker_id: Some("w-7".into()),
    }
}

#[test]
fn managed_token_serializes_byte_identically() {
    assert_eq!(
        serde_json::to_string(&managed_view()).unwrap(),
        MANAGED_JSON
    );
}

#[test]
fn cli_token_serializes_byte_identically() {
    assert_eq!(serde_json::to_string(&cli_view()).unwrap(), CLI_JSON);
}

#[test]
fn full_token_serializes_byte_identically() {
    assert_eq!(serde_json::to_string(&full_view()).unwrap(), FULL_JSON);
}

#[test]
fn fixtures_decode_to_expected_views() {
    assert_eq!(
        serde_json::from_str::<TokenView>(MANAGED_JSON).unwrap(),
        managed_view()
    );
    assert_eq!(
        serde_json::from_str::<TokenView>(CLI_JSON).unwrap(),
        cli_view()
    );
    assert_eq!(
        serde_json::from_str::<TokenView>(FULL_JSON).unwrap(),
        full_view()
    );
}

#[test]
fn skip_serializing_if_fields_are_omitted_not_null() {
    let v: Value = serde_json::to_value(managed_view()).unwrap();
    let obj = v.as_object().unwrap();
    for key in [
        "admin_level",
        "bound_worker",
        "max_uses",
        "remaining_uses",
        "allowed_tags",
        "reactivate_worker_id",
    ] {
        assert!(!obj.contains_key(key), "`{key}` must be omitted, not null");
    }
    // ...whereas these are always present, `null` when unset.
    let v: Value = serde_json::to_value(cli_view()).unwrap();
    let obj = v.as_object().unwrap();
    for key in ["last_used_at", "last_used_peer", "expires_at", "scope"] {
        assert_eq!(obj.get(key), Some(&Value::Null), "`{key}` must be null");
    }
}

#[test]
fn legacy_json_missing_new_fields_gets_defaults() {
    let v: TokenView = serde_json::from_str(LEGACY_JSON).unwrap();
    assert_eq!(v.id, "tk_00000001");
    assert_eq!(v.role, Role::Client);
    assert_eq!(v.status, TokenStatus::Revoked);
    assert_eq!(v.source, TokenSource::Managed);
    assert_eq!(v.created_at, 1_600_000_000);
    // Added later => defaults.
    assert_eq!(v.effective_status, "");
    assert!(!v.expiring_soon && !v.expired && !v.exhausted);
    assert!(!v.enroll && !v.activation && !v.debug_unlimited);
    assert_eq!(v.uses_count, 0);
    assert_eq!(v.expires_at, None);
    assert_eq!(v.scope, None);
    assert_eq!(v.admin_level, None);
    assert_eq!(v.bound_worker, None);
    assert_eq!(v.max_uses, None);
    assert_eq!(v.remaining_uses, None);
    assert!(v.allowed_tags.is_empty());
    assert_eq!(v.reactivate_worker_id, None);
    // `Option` fields without `#[serde(default)]` still accept an absent key.
    assert_eq!(v.last_used_at, None);
    assert_eq!(v.last_used_peer, None);
}

#[test]
fn absent_and_null_optionals_decode_identically() {
    let mut with_null: Value = serde_json::from_str(CLI_JSON).unwrap();
    let mut absent = with_null.clone();
    for key in ["last_used_at", "last_used_peer", "expires_at", "scope"] {
        assert_eq!(with_null[key], Value::Null);
        absent.as_object_mut().unwrap().remove(key);
    }
    with_null["admin_level"] = Value::Null;
    let a: TokenView = serde_json::from_value(with_null).unwrap();
    let b: TokenView = serde_json::from_value(absent).unwrap();
    assert_eq!(a, b);
    assert_eq!(a, cli_view());
}

#[test]
fn unknown_fields_from_newer_servers_are_ignored() {
    let mut v: Value = serde_json::from_str(MANAGED_JSON).unwrap();
    v["future_field"] = json!({"x": 1});
    v["scope"]["future_axis"] = json!(["a"]);
    let view: TokenView = serde_json::from_value(v).unwrap();
    assert_eq!(view, managed_view());
}

#[test]
fn scope_arrays_default_when_absent() {
    let s: TokenScope = serde_json::from_str("{}").unwrap();
    assert_eq!(s, TokenScope::default());
    let s: TokenScope = serde_json::from_str(r#"{"actions":["list"]}"#).unwrap();
    assert_eq!(s.actions, vec!["list".to_string()]);
    assert!(s.workers.is_empty() && s.tools.is_empty());
    assert_eq!(
        serde_json::to_string(&TokenScope::default()).unwrap(),
        r#"{"workers":[],"actions":[],"tools":[]}"#
    );
}

#[test]
fn scope_pure_checks() {
    let open = TokenScope::default();
    assert!(open.allows_action("exec") && open.allows_tool("shell"));
    let s = TokenScope {
        workers: Vec::new(),
        actions: vec!["list".into()],
        tools: vec!["read".into()],
    };
    assert!(s.allows_action("list") && !s.allows_action("exec"));
    assert!(s.allows_tool(" READ ") && !s.allows_tool("shell"));
}

fn quoted(s: &str) -> String {
    format!("\"{s}\"")
}

#[test]
fn enum_spellings_are_snake_case() {
    for (role, text) in [
        (Role::Worker, "worker"),
        (Role::Client, "client"),
        (Role::Ctl, "ctl"),
        (Role::Admin, "admin"),
    ] {
        assert_eq!(serde_json::to_string(&role).unwrap(), quoted(text));
        assert_eq!(role.to_string(), text);
        assert_eq!(text.parse::<Role>().unwrap(), role);
    }
    for (st, text) in [
        (TokenStatus::Active, "active"),
        (TokenStatus::Frozen, "frozen"),
        (TokenStatus::Revoked, "revoked"),
    ] {
        assert_eq!(serde_json::to_string(&st).unwrap(), quoted(text));
        assert_eq!(st.to_string(), text);
    }
    for (src, text) in [(TokenSource::Managed, "managed"), (TokenSource::Cli, "cli")] {
        assert_eq!(serde_json::to_string(&src).unwrap(), quoted(text));
    }
    for (lvl, text) in [
        (AdminLevel::Viewer, "viewer"),
        (AdminLevel::Operator, "operator"),
        (AdminLevel::Admin, "admin"),
    ] {
        assert_eq!(serde_json::to_string(&lvl).unwrap(), quoted(text));
        assert_eq!(lvl.to_string(), text);
        assert_eq!(lvl.as_str(), text);
        assert_eq!(text.parse::<AdminLevel>().unwrap(), lvl);
    }
    assert!(AdminLevel::Viewer < AdminLevel::Operator && AdminLevel::Operator < AdminLevel::Admin);
}

#[test]
fn unknown_or_miscased_enum_values_are_rejected_by_serde() {
    // serde is strict and case-sensitive for server-validated enums: a newer server adding a
    // role/status/level breaks older decoders unless handled explicitly.
    assert!(serde_json::from_str::<Role>(&quoted("root")).is_err());
    assert!(serde_json::from_str::<Role>(&quoted("Admin")).is_err());
    assert!(serde_json::from_str::<TokenStatus>(&quoted("expired")).is_err());
    assert!(serde_json::from_str::<AdminLevel>(&quoted("superuser")).is_err());
    let mut v: Value = serde_json::from_str(MANAGED_JSON).unwrap();
    v["role"] = json!("root");
    assert!(serde_json::from_value::<TokenView>(v).is_err());
}

#[test]
fn unknown_token_source_decodes_to_unknown_variant() {
    assert_eq!(
        serde_json::from_str::<TokenSource>("\"import\"").unwrap(),
        TokenSource::Unknown
    );
    assert_eq!(
        serde_json::from_str::<TokenSource>("\"Managed\"").unwrap(),
        TokenSource::Unknown
    );
    let mut v: Value = serde_json::from_str(MANAGED_JSON).unwrap();
    v["source"] = json!("import");
    let view: TokenView = serde_json::from_value(v).unwrap();
    assert_eq!(view.source, TokenSource::Unknown);
}

#[test]
fn from_str_is_case_and_whitespace_insensitive_with_exact_errors() {
    assert_eq!("  CTL ".parse::<Role>().unwrap(), Role::Ctl);
    assert_eq!(
        " Operator".parse::<AdminLevel>().unwrap(),
        AdminLevel::Operator
    );
    assert_eq!(
        "Root".parse::<Role>().unwrap_err().to_string(),
        "unknown token role `root` (expected worker, client, ctl, or admin)"
    );
    assert_eq!(
        "su".parse::<AdminLevel>().unwrap_err().to_string(),
        "unknown admin level `su` (expected viewer, operator, or admin)"
    );
}

#[test]
fn effective_status_is_a_free_form_string() {
    // The server derives `expired` / `exhausted` from an active token; clients must not map it
    // onto `TokenStatus`.
    let mut v: Value = serde_json::from_str(MANAGED_JSON).unwrap();
    v["effective_status"] = json!("expired");
    let view: TokenView = serde_json::from_value(v).unwrap();
    assert_eq!(view.status, TokenStatus::Active);
    assert_eq!(view.effective_status, "expired");
}
