use std::collections::BTreeMap;

use harness_core::tools::remote_workspace_tools;
use serde_json::{Value, json};

use super::policy::{never_auto_safe, never_read_only, no_approval};
use super::*;
use crate::admin::agent::AdminToolPolicy;
use crate::admin::tools::AdminMcpOptions;
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::MainApprovalMode;

const FROZEN_MAIN_STATIC: &[&str] = &[
    "admin_tokens",
    "fleet",
    "ask_human",
    "inbox",
    "provision",
    "update_request",
    "project",
    "handoff",
    "main_memory",
    "knowledge",
    "bug_report",
    "schedule",
    "diagnostics",
    "telegram",
    "skill_read",
];

const FROZEN_WORKER_PROXIES: &[&str] = &[
    "worker_ls",
    "worker_read",
    "worker_edit",
    "worker_shell",
    "worker_search",
];

fn sorted_names<'a>(iter: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut names: Vec<&'a str> = iter.into_iter().collect();
    names.sort_unstable();
    names
}

fn schema_map(schemas: Vec<Value>) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for schema in schemas {
        let name = schema["name"]
            .as_str()
            .expect("schema must contain string name")
            .to_string();
        assert!(
            out.insert(name.clone(), schema).is_none(),
            "duplicate schema `{name}`"
        );
    }
    out
}

#[test]
fn catalog_validates_and_every_op_has_surface_and_nonempty_schema() {
    assert_eq!(validate_catalog(), Ok(()));

    for op in SERVER_OPS {
        assert!(
            !op.surfaces.is_empty(),
            "op `{}` must expose at least one surface",
            op.id
        );
        for exp in op.surfaces {
            let schema = (exp.schema)();
            let obj = schema.as_object().unwrap_or_else(|| {
                panic!("op `{}` {:?} schema must be object", op.id, exp.surface)
            });
            assert_eq!(
                obj.get("name").and_then(Value::as_str),
                Some(op.name),
                "op `{}` {:?} schema name mismatch",
                op.id,
                exp.surface
            );
            let desc_nonempty = obj
                .get("description")
                .and_then(Value::as_str)
                .is_some_and(|d| !d.trim().is_empty());
            assert!(
                desc_nonempty,
                "op `{}` {:?} schema description must be non-empty",
                op.id, exp.surface
            );
            assert!(
                obj.get("inputSchema").is_some_and(Value::is_object),
                "op `{}` {:?} schema inputSchema must be object",
                op.id,
                exp.surface
            );
        }
    }
}

#[test]
fn profile_names_parity() {
    assert_eq!(
        ADMIN_TOOL_NAMES,
        &["admin_tokens", "admin_connections", "fleet"]
    );
    assert_eq!(ADMIN_TOOL_NAMES, crate::admin::tools::ADMIN_TOOL_NAMES);

    let admin_default = AdminMcpOptions::default();
    let admin_ask = AdminMcpOptions {
        with_ask_human: true,
        ..AdminMcpOptions::default()
    };

    assert_eq!(
        profile_tool_names(
            ServerSurface::AdminMcp,
            SurfaceOffers::admin(admin_default, false)
        ),
        vec!["admin_tokens", "admin_connections", "fleet", "inbox"]
    );
    assert_eq!(
        profile_tool_names(
            ServerSurface::AdminMcp,
            SurfaceOffers::admin(admin_ask, false)
        ),
        vec![
            "admin_tokens",
            "admin_connections",
            "fleet",
            "ask_human",
            "inbox",
        ]
    );
    assert_eq!(
        profile_tool_names(
            ServerSurface::AdminMcp,
            SurfaceOffers::admin(admin_default, true)
        ),
        vec![
            "admin_tokens",
            "admin_connections",
            "fleet",
            "inbox",
            "telegram",
        ]
    );
    assert_eq!(
        profile_tool_names(
            ServerSurface::AdminMcp,
            SurfaceOffers::admin(admin_ask, true)
        ),
        vec![
            "admin_tokens",
            "admin_connections",
            "fleet",
            "ask_human",
            "inbox",
            "telegram",
        ]
    );

    assert_eq!(
        profile_tool_names(
            ServerSurface::TelegramAdmin,
            SurfaceOffers::telegram_admin(false)
        ),
        vec![
            "admin_tokens",
            "admin_connections",
            "fleet",
            "ask_human",
            "inbox",
        ]
    );
    assert_eq!(
        profile_tool_names(
            ServerSurface::TelegramAdmin,
            SurfaceOffers::telegram_admin(true)
        ),
        vec![
            "admin_tokens",
            "admin_connections",
            "fleet",
            "ask_human",
            "inbox",
            "telegram",
        ]
    );

    let expected_main = sorted_names(
        FROZEN_MAIN_STATIC
            .iter()
            .copied()
            .chain(FROZEN_WORKER_PROXIES.iter().copied()),
    );
    let actual_main = sorted_names(profile_tool_names(
        ServerSurface::Main,
        SurfaceOffers::main(),
    ));
    let legacy_main = sorted_names(crate::main_agent::tools::main_tool_names());
    assert_eq!(actual_main, expected_main);
    assert_eq!(actual_main, legacy_main);
    assert_eq!(sorted_names(main_tool_names()), legacy_main);
    assert!(is_main_tool("provision"));
    assert!(is_main_tool("worker_read"));
    assert!(!is_main_tool("PROVISION"));
    assert!(!is_main_tool(" provision "));
    assert!(!is_main_tool("admin_connections"));

    // surface_for_policy + is_tool_admitted across all policies and telegram availability.
    let cases = [
        (
            AdminToolPolicy::default(),
            false,
            ServerSurface::AdminMcp,
            vec!["admin_tokens", "admin_connections", "fleet", "inbox"],
            vec!["ask_human", "telegram", "provision", "worker_read"],
        ),
        (
            AdminToolPolicy::default(),
            true,
            ServerSurface::AdminMcp,
            vec![
                "admin_tokens",
                "admin_connections",
                "fleet",
                "inbox",
                "telegram",
            ],
            vec!["ask_human", "provision", "worker_read"],
        ),
        (
            AdminToolPolicy::telegram(),
            false,
            ServerSurface::TelegramAdmin,
            vec![
                "admin_tokens",
                "admin_connections",
                "fleet",
                "ask_human",
                "inbox",
            ],
            vec!["telegram", "provision", "worker_read"],
        ),
        (
            AdminToolPolicy::telegram(),
            true,
            ServerSurface::TelegramAdmin,
            vec![
                "admin_tokens",
                "admin_connections",
                "fleet",
                "ask_human",
                "inbox",
                "telegram",
            ],
            vec!["provision", "worker_read"],
        ),
        (
            AdminToolPolicy::main(),
            false,
            ServerSurface::Main,
            expected_main.clone(),
            vec!["admin_connections", "unknown"],
        ),
        (
            AdminToolPolicy::main(),
            true,
            ServerSurface::Main,
            expected_main,
            vec!["admin_connections", "unknown"],
        ),
    ];

    for (policy, has_tg, want_surface, admitted, denied) in cases {
        let (surface, offers) = surface_for_policy(&policy, has_tg);
        assert_eq!(surface, want_surface, "policy={policy:?} tg={has_tg}");
        for tool in admitted {
            assert!(
                is_tool_admitted(surface, offers, tool),
                "expected `{tool}` admitted for {surface:?} {offers:?}"
            );
        }
        for tool in denied {
            assert!(
                !is_tool_admitted(surface, offers, tool),
                "expected `{tool}` denied for {surface:?} {offers:?}"
            );
        }
    }
}

#[test]
fn schemas_json_parity() {
    let default_opts = AdminMcpOptions::default();
    let ask_opts = AdminMcpOptions {
        with_ask_human: true,
        ..AdminMcpOptions::default()
    };

    assert_eq!(
        admin_tool_schemas_with_opts(default_opts),
        crate::admin::tools::admin_tool_schemas()
    );
    assert_eq!(
        admin_tool_schemas_with_opts(ask_opts),
        crate::admin::tools::admin_tool_schemas_with_opts(ask_opts)
    );

    for opts in [default_opts, ask_opts] {
        assert_eq!(
            admin_mcp_schemas(false, opts, false),
            admin_tool_schemas_with_opts(opts)
        );
        let mut expected_with_tg = admin_tool_schemas_with_opts(opts);
        expected_with_tg.push(crate::admin::tools::telegram_tool_schema());
        assert_eq!(admin_mcp_schemas(false, opts, true), expected_with_tg);
        assert_eq!(admin_mcp_schemas(true, opts, false), main_tool_schemas());
    }

    let actual_main = schema_map(main_tool_schemas());
    let legacy_main = schema_map(crate::main_agent::tools::main_tool_schemas());
    assert_eq!(actual_main.len(), 20);
    assert_eq!(actual_main.len(), legacy_main.len());
    for (name, legacy_schema) in &legacy_main {
        let actual_schema = actual_main
            .get(name)
            .unwrap_or_else(|| panic!("missing main schema `{name}`"));
        assert_eq!(
            serde_json::to_string(actual_schema).unwrap(),
            serde_json::to_string(legacy_schema).unwrap(),
            "byte-for-byte JSON mismatch for main tool `{name}`"
        );
    }

    let admin_map = schema_map(admin_tool_schemas_with_opts(ask_opts));
    assert_eq!(
        admin_map["admin_tokens"]["inputSchema"]["properties"]["action"]["enum"],
        json!(["list", "freeze", "unfreeze", "revoke"])
    );
    assert_eq!(
        actual_main["admin_tokens"]["inputSchema"]["properties"]["action"]["enum"],
        json!(["list"])
    );
    assert!(
        admin_map["ask_human"]["inputSchema"]["properties"]
            .get("chat_id")
            .is_some()
    );
    assert!(
        actual_main["ask_human"]["inputSchema"]["properties"]
            .get("chat_id")
            .is_none()
    );
}

#[test]
fn read_only_classification_parity() {
    let cases: Vec<(&str, Value, bool)> = vec![
        // admin_tokens
        ("admin_tokens", json!({}), true),
        ("admin_tokens", json!({ "action": null }), true),
        ("admin_tokens", json!({ "action": "" }), true),
        ("admin_tokens", json!({ "action": " LIST " }), true),
        ("admin_tokens", json!({ "action": "freeze" }), false),
        ("admin_tokens", json!({ "action": "revoke" }), false),
        ("admin_tokens", json!({ "action": "unknown" }), false),
        ("admin_tokens", json!({ "action": 123 }), false),
        // admin_connections
        ("admin_connections", json!({}), true),
        ("admin_connections", json!({ "action": "list" }), true),
        (
            "admin_connections",
            json!({ "action": "disconnect" }),
            false,
        ),
        ("admin_connections", json!({ "action": "unknown" }), false),
        ("admin_connections", json!({ "action": 42 }), false),
        // inbox
        ("inbox", json!({}), false),
        ("inbox", json!({ "action": "peek" }), true),
        ("inbox", json!({ "action": "READ" }), true),
        ("inbox", json!({ "action": "other" }), false),
        ("inbox", json!({ "action": 1 }), false),
        // telegram
        ("telegram", json!({}), true),
        ("telegram", json!({ "action": "status" }), true),
        ("telegram", json!({ "action": "get_commands" }), true),
        ("telegram", json!({ "action": "list" }), true),
        ("telegram", json!({ "action": "notify" }), false),
        ("telegram", json!({ "action": "set_commands" }), false),
        (
            "telegram",
            json!({ "action": "force_sync_commands" }),
            false,
        ),
        ("telegram", json!({ "action": "unknown" }), false),
        ("telegram", json!({ "action": 1 }), false),
        // fleet
        ("fleet", json!({}), true),
        ("fleet", json!({ "action": "list" }), true),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "read" }),
            true,
        ),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "ls" }),
            true,
        ),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "search" }),
            true,
        ),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "worker_read" }),
            true,
        ),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "edit" }),
            false,
        ),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "shell" }),
            false,
        ),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "subagent" }),
            false,
        ),
        ("fleet", json!({ "action": "tool" }), false),
        ("fleet", json!({ "action": "exec" }), false),
        ("fleet", json!({ "action": "prompt" }), false),
        ("fleet", json!({ "action": "unknown" }), false),
        // Direct proxies and non-matching names
        ("worker_ls", json!({}), true),
        ("worker_ls", json!({ "action": 7 }), true),
        ("worker_read", json!({}), true),
        ("worker_read", json!({ "action": 7 }), true),
        ("worker_search", json!({}), true),
        ("worker_search", json!({ "action": 7 }), true),
        ("worker_edit", json!({}), false),
        ("worker_shell", json!({}), false),
        ("read", json!({}), false),
        ("WORKER_READ", json!({}), false),
        ("worker_unknown", json!({}), false),
        ("unknown", json!({}), false),
    ];

    let mut all_cases = cases;
    for tool in [
        "ask_human",
        "provision",
        "update_request",
        "project",
        "handoff",
        "main_memory",
        "knowledge",
        "bug_report",
        "schedule",
        "diagnostics",
        "skill_read",
    ] {
        all_cases.push((tool, json!({}), false));
        all_cases.push((tool, json!({ "action": "list" }), false));
        all_cases.push((tool, json!({ "action": "read" }), false));
    }

    for (tool, args, expected) in all_cases {
        let actual = is_admin_tool_read_only(tool, &args);
        let legacy = crate::admin::tools::is_admin_tool_read_only(tool, &args);
        assert_eq!(actual, expected, "ops read_only `{tool}` {args}");
        assert_eq!(actual, legacy, "parity read_only `{tool}` {args}");
    }
}

#[test]
fn approval_classification_parity() {
    for tool in [
        "ask_human",
        "provision",
        "update_request",
        "project",
        "handoff",
        "main_memory",
        "knowledge",
        "bug_report",
        "schedule",
        "diagnostics",
        "telegram",
        "skill_read",
    ] {
        assert!(is_main_orchestration(tool), "`{tool}` is orchestration");
    }
    for tool in [
        "admin_tokens",
        "admin_connections",
        "fleet",
        "inbox",
        "worker_read",
        "unknown",
    ] {
        assert!(
            !is_main_orchestration(tool),
            "`{tool}` is not orchestration"
        );
    }

    let main_cases: Vec<(&str, Value, Option<AdminLevel>)> = vec![
        (
            "update_request",
            json!({ "action": "request" }),
            Some(AdminLevel::Admin),
        ),
        ("update_request", json!({}), Some(AdminLevel::Admin)),
        (
            "update_request",
            json!({ "action": "unknown" }),
            Some(AdminLevel::Admin),
        ),
        (
            "update_request",
            json!({ "action": 7 }),
            Some(AdminLevel::Admin),
        ),
        (
            "project",
            json!({ "action": "archive" }),
            Some(AdminLevel::Admin),
        ),
        ("project", json!({ "action": "ARCHIVE" }), None),
        ("project", json!({ "action": "create" }), None),
        ("project", json!({ "action": "list" }), None),
        ("project", json!({}), None),
        ("project", json!({ "action": "unknown" }), None),
        ("telegram", json!({ "action": "status" }), None),
        ("telegram", json!({ "action": "get_commands" }), None),
        ("telegram", json!({ "action": "list" }), None),
        ("telegram", json!({}), None),
        ("telegram", json!({ "action": "notify" }), None),
        (
            "telegram",
            json!({ "action": "NOTIFY" }),
            Some(AdminLevel::Admin),
        ),
        (
            "telegram",
            json!({ "action": "set_commands" }),
            Some(AdminLevel::Admin),
        ),
        (
            "telegram",
            json!({ "action": "force_sync_commands" }),
            Some(AdminLevel::Admin),
        ),
        (
            "telegram",
            json!({ "action": "unknown" }),
            Some(AdminLevel::Admin),
        ),
        ("telegram", json!({ "action": 1 }), Some(AdminLevel::Admin)),
    ];

    let mut all_main_cases = main_cases;
    for tool in [
        "provision",
        "handoff",
        "main_memory",
        "knowledge",
        "bug_report",
        "schedule",
        "diagnostics",
        "skill_read",
        "ask_human",
        "fleet",
        "admin_tokens",
        "inbox",
        "admin_connections",
        "unknown",
    ] {
        all_main_cases.push((tool, json!({}), None));
        all_main_cases.push((tool, json!({ "action": "request" }), None));
        all_main_cases.push((tool, json!({ "action": "unknown" }), None));
    }

    for (tool, args, expected) in all_main_cases {
        let actual = main_orchestration_required_approval(tool, &args);
        let legacy = crate::main_agent::tools::required_approval(tool, &args);
        assert_eq!(actual, expected, "main approval `{tool}` {args}");
        assert_eq!(actual, legacy, "main approval parity `{tool}` {args}");
    }

    let admin_cases = [
        ("admin_tokens", json!({}), None),
        ("admin_tokens", json!({ "action": "list" }), None),
        (
            "admin_tokens",
            json!({ "action": "freeze" }),
            Some(AdminLevel::Admin),
        ),
        (
            "admin_tokens",
            json!({ "action": "unfreeze" }),
            Some(AdminLevel::Admin),
        ),
        (
            "admin_tokens",
            json!({ "action": "revoke" }),
            Some(AdminLevel::Admin),
        ),
        (
            "admin_tokens",
            json!({ "action": "create" }),
            Some(AdminLevel::Admin),
        ),
        (
            "admin_tokens",
            json!({ "action": "rotate" }),
            Some(AdminLevel::Admin),
        ),
        (
            "admin_tokens",
            json!({ "action": "unknown" }),
            Some(AdminLevel::Admin),
        ),
        (
            "admin_tokens",
            json!({ "action": 1 }),
            Some(AdminLevel::Admin),
        ),
        ("admin_connections", json!({}), None),
        ("admin_connections", json!({ "action": "list" }), None),
        (
            "admin_connections",
            json!({ "action": "disconnect" }),
            Some(AdminLevel::Operator),
        ),
        (
            "admin_connections",
            json!({ "action": "unknown" }),
            Some(AdminLevel::Operator),
        ),
        (
            "admin_connections",
            json!({ "action": 1 }),
            Some(AdminLevel::Operator),
        ),
        ("fleet", json!({}), None),
        ("fleet", json!({ "action": "list" }), None),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "read" }),
            None,
        ),
        (
            "fleet",
            json!({ "action": "tool", "tool_name": "edit" }),
            Some(AdminLevel::Operator),
        ),
        (
            "fleet",
            json!({ "action": "exec" }),
            Some(AdminLevel::Operator),
        ),
        (
            "fleet",
            json!({ "action": "prompt" }),
            Some(AdminLevel::Operator),
        ),
        (
            "fleet",
            json!({ "action": "unknown" }),
            Some(AdminLevel::Operator),
        ),
        ("inbox", json!({}), None),
        ("inbox", json!({ "action": "peek" }), None),
        ("inbox", json!({ "action": "read" }), None),
        ("inbox", json!({ "action": "unknown" }), None),
        ("ask_human", json!({}), None),
        ("ask_human", json!({ "action": "peek" }), None),
        ("ask_human", json!({ "action": "read" }), None),
        ("ask_human", json!({ "action": "unknown" }), None),
        ("telegram", json!({}), None),
        ("telegram", json!({ "action": "status" }), None),
        ("telegram", json!({ "action": "get_commands" }), None),
        ("telegram", json!({ "action": "list" }), None),
        (
            "telegram",
            json!({ "action": "notify" }),
            Some(AdminLevel::Admin),
        ),
        (
            "telegram",
            json!({ "action": "set_commands" }),
            Some(AdminLevel::Admin),
        ),
        (
            "telegram",
            json!({ "action": "force_sync_commands" }),
            Some(AdminLevel::Admin),
        ),
        (
            "telegram",
            json!({ "action": "unknown" }),
            Some(AdminLevel::Admin),
        ),
        ("update_request", json!({ "action": "request" }), None),
    ];

    for surface in [ServerSurface::AdminMcp, ServerSurface::TelegramAdmin] {
        for (tool, args, expected) in &admin_cases {
            assert_eq!(
                required_approval(surface, tool, args),
                *expected,
                "surface={surface:?} tool=`{tool}` args={args}"
            );
        }
    }

    assert_eq!(
        required_approval(ServerSurface::Main, "fleet", &json!({ "action": "prompt" })),
        Some(AdminLevel::Operator)
    );
    assert_eq!(
        required_approval(ServerSurface::Main, "fleet", &json!({ "action": "list" })),
        None
    );
    assert_eq!(
        required_approval(
            ServerSurface::Main,
            "admin_connections",
            &json!({ "action": "disconnect" })
        ),
        None
    );
}

#[test]
fn main_approval_mode_parity_and_default_auto_all_coverage() {
    assert_eq!(AutoModePolicy::default(), AutoModePolicy::Covered);

    // (tool, args, auto_safe, auto_all, full_auto)
    let cases: Vec<(&str, Value, bool, bool, bool)> = vec![
        // Excluded from AutoAll, allowed in FullAuto
        ("admin_tokens", json!({}), false, false, true),
        (
            "admin_tokens",
            json!({ "action": "list" }),
            false,
            false,
            true,
        ),
        (
            "admin_tokens",
            json!({ "action": "unknown" }),
            false,
            false,
            true,
        ),
        ("admin_tokens", json!({ "action": 7 }), false, false, true),
        ("provision", json!({}), false, false, true),
        (
            "provision",
            json!({ "action": "request" }),
            false,
            false,
            true,
        ),
        (
            "provision",
            json!({ "action": "unknown" }),
            false,
            false,
            true,
        ),
        ("provision", json!({ "action": 7 }), false, false, true),
        ("update_request", json!({}), false, false, true),
        (
            "update_request",
            json!({ "action": "request" }),
            false,
            false,
            true,
        ),
        (
            "update_request",
            json!({ "action": "unknown" }),
            false,
            false,
            true,
        ),
        ("update_request", json!({ "action": 7 }), false, false, true),
        // Covered in AutoAll, denied in AutoSafe
        ("fleet", json!({}), false, true, true),
        ("fleet", json!({ "action": "list" }), false, true, true),
        ("fleet", json!({ "action": "unknown" }), false, true, true),
        ("fleet", json!({ "action": 7 }), false, true, true),
        ("ask_human", json!({}), false, true, true),
        (
            "ask_human",
            json!({ "action": "unknown" }),
            false,
            true,
            true,
        ),
        ("ask_human", json!({ "action": 7 }), false, true, true),
        ("inbox", json!({}), false, true, true),
        ("inbox", json!({ "action": "read" }), false, true, true),
        ("inbox", json!({ "action": "unknown" }), false, true, true),
        ("inbox", json!({ "action": 7 }), false, true, true),
        // Partially AutoSafe
        ("project", json!({}), true, true, true),
        ("project", json!({ "action": "create" }), true, true, true),
        ("project", json!({ "action": "pause" }), true, true, true),
        ("project", json!({ "action": "annotate" }), true, true, true),
        ("project", json!({ "action": "list" }), true, true, true),
        ("project", json!({ "action": "show" }), true, true, true),
        (
            "project",
            json!({ "action": "approvals_list" }),
            true,
            true,
            true,
        ),
        ("project", json!({ "action": "archive" }), false, true, true),
        ("project", json!({ "action": "unknown" }), false, true, true),
        ("project", json!({ "action": 7 }), true, true, true),
        ("handoff", json!({}), true, true, true),
        ("handoff", json!({ "action": "list" }), true, true, true),
        ("handoff", json!({ "action": "start" }), true, true, true),
        ("handoff", json!({ "action": "reply" }), true, true, true),
        ("handoff", json!({ "action": "cancel" }), true, true, true),
        ("handoff", json!({ "action": "status" }), true, true, true),
        (
            "handoff",
            json!({ "action": "transcript" }),
            true,
            true,
            true,
        ),
        ("handoff", json!({ "action": "unknown" }), false, true, true),
        ("handoff", json!({ "action": 7 }), true, true, true),
        ("schedule", json!({}), true, true, true),
        ("schedule", json!({ "action": "create" }), true, true, true),
        ("schedule", json!({ "action": "cancel" }), true, true, true),
        ("schedule", json!({ "action": "list" }), true, true, true),
        (
            "schedule",
            json!({ "action": "unknown" }),
            false,
            true,
            true,
        ),
        ("schedule", json!({ "action": 7 }), true, true, true),
        ("telegram", json!({}), true, true, true),
        ("telegram", json!({ "action": "status" }), true, true, true),
        (
            "telegram",
            json!({ "action": "get_commands" }),
            true,
            true,
            true,
        ),
        ("telegram", json!({ "action": "list" }), true, true, true),
        ("telegram", json!({ "action": "notify" }), true, true, true),
        (
            "telegram",
            json!({ "action": "set_commands" }),
            false,
            true,
            true,
        ),
        (
            "telegram",
            json!({ "action": "unknown" }),
            false,
            true,
            true,
        ),
        ("telegram", json!({ "action": 7 }), true, true, true),
        // Always AutoSafe
        ("main_memory", json!({}), true, true, true),
        (
            "main_memory",
            json!({ "action": "unknown" }),
            true,
            true,
            true,
        ),
        ("main_memory", json!({ "action": 7 }), true, true, true),
        ("knowledge", json!({}), true, true, true),
        (
            "knowledge",
            json!({ "action": "unknown" }),
            true,
            true,
            true,
        ),
        ("knowledge", json!({ "action": 7 }), true, true, true),
        ("bug_report", json!({}), true, true, true),
        (
            "bug_report",
            json!({ "action": "unknown" }),
            true,
            true,
            true,
        ),
        ("bug_report", json!({ "action": 7 }), true, true, true),
        ("diagnostics", json!({}), true, true, true),
        (
            "diagnostics",
            json!({ "action": "unknown" }),
            true,
            true,
            true,
        ),
        ("diagnostics", json!({ "action": 7 }), true, true, true),
        ("skill_read", json!({}), true, true, true),
        (
            "skill_read",
            json!({ "action": "unknown" }),
            true,
            true,
            true,
        ),
        ("skill_read", json!({ "action": 7 }), true, true, true),
        // Worker proxies
        ("worker_ls", json!({}), false, true, true),
        ("worker_ls", json!({ "action": 7 }), false, true, true),
        ("worker_read", json!({}), false, true, true),
        ("worker_read", json!({ "action": 7 }), false, true, true),
        ("worker_edit", json!({}), false, true, true),
        ("worker_shell", json!({}), false, true, true),
        ("worker_search", json!({}), false, true, true),
        // Non-Main tools
        ("admin_connections", json!({}), false, false, false),
        (
            "admin_connections",
            json!({ "action": "list" }),
            false,
            false,
            false,
        ),
        ("unknown_tool", json!({}), false, false, false),
        ("unknown_tool", json!({ "action": 7 }), false, false, false),
    ];

    for (tool, args, want_safe, want_all, want_full) in cases {
        for (mode, expected) in [
            (MainApprovalMode::Ask, false),
            (MainApprovalMode::AutoSafe, want_safe),
            (MainApprovalMode::AutoAll, want_all),
            (MainApprovalMode::FullAuto, want_full),
        ] {
            let actual = main_mode_allows(mode, tool, &args);
            let legacy = mode.allows(tool, &args);
            assert_eq!(actual, expected, "mode={mode:?} tool=`{tool}` args={args}");
            assert_eq!(
                actual, legacy,
                "parity mode={mode:?} tool=`{tool}` args={args}"
            );
        }
    }
}

#[test]
fn acp_canonical_name_recognition_parity() {
    let meta = json!({ "serverName": "mini-harness-admin" });
    let null = json!(null);

    let all_names: Vec<&'static str> = SERVER_OPS
        .iter()
        .map(|op| op.name)
        .chain(remote_workspace_tools().map(|spec| spec.proxy_name))
        .collect();

    for name in all_names {
        for variant in [
            name.to_string(),
            name.to_ascii_uppercase(),
            format!("  {}  ", name.to_ascii_uppercase()),
        ] {
            assert_eq!(
                canonical_server_op_name(&variant),
                Some(name),
                "canonical_server_op_name(`{variant}`)"
            );
            assert_eq!(
                crate::admin::tools::is_admin_mcp_tool(&variant, &null, Some(&meta)),
                Some(name),
                "is_admin_mcp_tool(`{variant}`)"
            );
        }
    }

    for invalid in [
        "",
        "   ",
        "unknown",
        "read",
        "shell",
        "ls",
        "edit",
        "search",
        "worker_",
        "worker_unknown",
        "worker_subagent",
    ] {
        assert_eq!(
            canonical_server_op_name(invalid),
            None,
            "canonical_server_op_name(`{invalid}`)"
        );
        assert_eq!(
            crate::admin::tools::is_admin_mcp_tool(invalid, &null, Some(&meta)),
            None,
            "is_admin_mcp_tool(`{invalid}`)"
        );
    }
}

#[test]
fn validation_rejects_collisions_and_invalid_descriptors() {
    fn foo_schema() -> Value {
        json!({ "name": "foo", "description": "foo op", "inputSchema": { "type": "object" } })
    }
    fn bar_schema() -> Value {
        json!({ "name": "bar", "description": "bar op", "inputSchema": { "type": "object" } })
    }
    fn wrong_name_schema() -> Value {
        json!({ "name": "other", "description": "wrong name", "inputSchema": { "type": "object" } })
    }
    fn empty_desc_schema() -> Value {
        json!({ "name": "foo", "description": "   ", "inputSchema": { "type": "object" } })
    }
    fn bad_input_schema() -> Value {
        json!({ "name": "foo", "description": "bad input", "inputSchema": [] })
    }
    fn make_op(
        id: &'static str,
        name: &'static str,
        aliases: &'static [&'static str],
        surfaces: &'static [SurfaceExposure],
    ) -> ServerOpDescriptor {
        ServerOpDescriptor {
            id,
            name,
            aliases,
            surfaces,
            admin_base: false,
            is_main_orchestration: false,
            read_only: never_read_only,
            approval: no_approval,
            auto_safe: never_auto_safe,
            auto_mode: AutoModePolicy::Covered,
        }
    }

    const FOO_SURFACE: &[SurfaceExposure] = &[SurfaceExposure {
        surface: ServerSurface::Main,
        condition: OfferCondition::Always,
        schema: foo_schema,
    }];
    const BAR_SURFACE: &[SurfaceExposure] = &[SurfaceExposure {
        surface: ServerSurface::Main,
        condition: OfferCondition::Always,
        schema: bar_schema,
    }];
    const DUP_SURFACE: &[SurfaceExposure] = &[
        SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: foo_schema,
        },
        SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: foo_schema,
        },
    ];
    const WRONG_NAME_SURFACE: &[SurfaceExposure] = &[SurfaceExposure {
        surface: ServerSurface::Main,
        condition: OfferCondition::Always,
        schema: wrong_name_schema,
    }];
    const EMPTY_DESC_SURFACE: &[SurfaceExposure] = &[SurfaceExposure {
        surface: ServerSurface::Main,
        condition: OfferCondition::Always,
        schema: empty_desc_schema,
    }];
    const BAD_INPUT_SURFACE: &[SurfaceExposure] = &[SurfaceExposure {
        surface: ServerSurface::Main,
        condition: OfferCondition::Always,
        schema: bad_input_schema,
    }];

    // Duplicate canonical name (exact).
    let err = validate_ops(&[
        make_op("server.a", "foo", &[], FOO_SURFACE),
        make_op("server.b", "foo", &[], FOO_SURFACE),
    ])
    .unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::DuplicateNameOrAlias { ref normalized, ref first_id, ref second_id }
            if normalized == "foo" && first_id == "server.a" && second_id == "server.b"
    ));

    // Duplicate canonical name under trim + ASCII lowercase.
    let err = validate_ops(&[
        make_op("server.a", "foo", &[], FOO_SURFACE),
        make_op("server.b", " FOO ", &[], FOO_SURFACE),
    ])
    .unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::DuplicateNameOrAlias { ref normalized, ref first_id, ref second_id }
            if normalized == "foo" && first_id == "server.a" && second_id == "server.b"
    ));

    // Alias colliding with another op's canonical name.
    let err = validate_ops(&[
        make_op("server.a", "foo", &[], FOO_SURFACE),
        make_op("server.b", "bar", &[" FOO "], BAR_SURFACE),
    ])
    .unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::DuplicateNameOrAlias { ref normalized, ref first_id, ref second_id }
            if normalized == "foo" && first_id == "server.a" && second_id == "server.b"
    ));

    // Alias colliding with another op's alias.
    let err = validate_ops(&[
        make_op("server.a", "foo", &["shared_alias"], FOO_SURFACE),
        make_op("server.b", "bar", &["SHARED_ALIAS"], BAR_SURFACE),
    ])
    .unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::DuplicateNameOrAlias { ref normalized, ref first_id, ref second_id }
            if normalized == "shared_alias" && first_id == "server.a" && second_id == "server.b"
    ));

    // Self-alias colliding with own canonical name.
    let err = validate_ops(&[make_op("server.a", "foo", &[" FOO "], FOO_SURFACE)]).unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::DuplicateNameOrAlias { ref normalized, ref first_id, ref second_id }
            if normalized == "foo" && first_id == "server.a" && second_id == "server.a"
    ));

    // Reserved worker_ prefix on canonical name and alias.
    let err = validate_ops(&[make_op("server.a", "worker_custom", &[], FOO_SURFACE)]).unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::ReservedWorkerPrefix { ref id, ref name }
            if id == "server.a" && name == "worker_custom"
    ));
    let err =
        validate_ops(&[make_op("server.a", "foo", &[" WORKER_alias "], FOO_SURFACE)]).unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::ReservedWorkerPrefix { ref id, ref name }
            if id == "server.a" && name == "worker_alias"
    ));

    // Accidental overlap with agent and workspace tools.
    for overlap in ["subagent", "web_search", "read"] {
        let err =
            validate_ops(&[make_op("server.overlap", overlap, &[], FOO_SURFACE)]).unwrap_err();
        assert!(matches!(
            err,
            OpRegistryError::AccidentalAgentOverlap { ref id, ref name }
                if id == "server.overlap" && name == overlap
        ));
    }

    // Empty surfaces.
    let err = validate_ops(&[make_op("server.empty", "foo", &[], &[])]).unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::EmptySurfaces { ref id } if id == "server.empty"
    ));

    // Duplicate surface on the same op.
    let err = validate_ops(&[make_op("server.dup", "foo", &[], DUP_SURFACE)]).unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::DuplicateSurface { ref id, surface: ServerSurface::Main }
            if id == "server.dup"
    ));

    // Duplicate id.
    let err = validate_ops(&[
        make_op("server.same", "foo", &[], FOO_SURFACE),
        make_op("server.same", "bar", &[], BAR_SURFACE),
    ])
    .unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::DuplicateId { ref id } if id == "server.same"
    ));

    // Invalid id (not starting with "server.").
    let err = validate_ops(&[make_op("bad.id", "foo", &[], FOO_SURFACE)]).unwrap_err();
    assert!(matches!(
        err,
        OpRegistryError::InvalidId { ref id, .. } if id == "bad.id"
    ));

    // Invalid schemas: wrong name, empty description, non-object inputSchema.
    for surface in [WRONG_NAME_SURFACE, EMPTY_DESC_SURFACE, BAD_INPUT_SURFACE] {
        let err = validate_ops(&[make_op("server.schema", "foo", &[], surface)]).unwrap_err();
        assert!(matches!(
            err,
            OpRegistryError::InvalidSchema { ref id, surface: ServerSurface::Main, .. }
                if id == "server.schema"
        ));
    }
}
