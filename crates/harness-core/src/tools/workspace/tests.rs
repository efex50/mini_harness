use clap::Parser;
use serde::Deserialize;

use super::*;
use crate::tools::{content_hash, core_tool_schemas, execute_core_tool, execute_workspace_tool};

#[derive(Debug, clap::Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadUpperArgs {
    path: String,
}

fn run_upper(guard: &WorkspaceGuard, args: ReadUpperArgs) -> anyhow::Result<String> {
    run_read(
        guard,
        ReadArgs {
            path: args.path,
            ..ReadArgs::default()
        },
    )
    .map(|output| output.to_uppercase())
}

workspace_inventory! {
    ReadUpper(ReadUpperArgs) => {
        name: "read_upper",
        aliases: ["read-up"],
        about: "Uppercase numbered file lines",
        summary: "Test read-like operation",
        output: Text,
        access: Read,
        group: WorkspaceRead,
        surfaces: [Cli, LocalMcp],
        worker_rule: None,
        project_remote: false,
        bind: bind_read(run_upper, |args: &ReadUpperArgs| &args.path),
    },
}

#[derive(clap::Subcommand)]
enum CliCommand {
    #[command(flatten)]
    Workspace(WorkspaceCommand),
}

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
}

#[test]
fn remote_specs_are_gated_by_surface_opt_in_and_access() {
    let rules = [
        (WorkerRule::ReadPath, AccessClass::Read, "tool"),
        (WorkerRule::Traverse, AccessClass::Read, "tool"),
        (WorkerRule::EditPath, AccessClass::Write, "edit"),
        (WorkerRule::Shell, AccessClass::Execute, "exec"),
    ];
    for (rule, expected, action) in rules {
        assert_eq!(required_scope_action(rule), action);
        for access in [AccessClass::Read, AccessClass::Write, AccessClass::Execute] {
            assert_eq!(
                remote_rule(&[WorkspaceSurface::FleetWorker], true, Some(rule), access),
                (access == expected).then_some(rule),
            );
        }
        assert_eq!(
            remote_rule(&[WorkspaceSurface::Cli], true, Some(rule), expected),
            None
        );
        assert_eq!(
            remote_rule(
                &[WorkspaceSurface::FleetWorker],
                false,
                Some(rule),
                expected
            ),
            None,
        );
        assert_eq!(
            remote_rule(&[WorkspaceSurface::FleetWorker], true, None, expected),
            None
        );
    }
}

#[test]
fn remote_inventory_uses_unique_static_names() {
    let specs = build_remote_specs(WORKSPACE_TOOL_DESCRIPTORS).unwrap();
    assert_eq!(specs.len(), 1);
    let read = remote_workspace_tools().next().unwrap();
    assert_eq!(specs[0].proxy_name, read.proxy_name);
    assert_eq!(read.meta.name, "read");
    assert_eq!(read.proxy_name, "worker_read");
    assert_eq!(read.rule, WorkerRule::ReadPath);
    assert!(std::ptr::eq(remote_workspace_tool("read").unwrap(), read));
    assert!(std::ptr::eq(
        remote_workspace_tool("worker_read").unwrap(),
        read
    ));
    assert_eq!(
        (read.validate)(json!({"path": "a.txt"})).unwrap(),
        json!({"path": "a.txt"})
    );
    assert!((read.validate)(json!({"path": "a.txt", "exec_id": "injected"})).is_err());
    for name in [
        "read_upper",
        "read-up",
        "ls",
        "edit",
        "search",
        "shell",
        "worker_shell",
    ] {
        assert!(remote_workspace_tool(name).is_none(), "{name}");
    }
    assert!(build_remote_specs([&WORKSPACE_TOOL_DESCRIPTORS[0]; 2]).is_none());
}

#[test]
fn read_schema_matches_wire_contract() {
    let schema = core_tool_schemas()
        .into_iter()
        .find(|entry| entry["name"] == "read")
        .unwrap();
    assert_eq!(
        schema["description"],
        "Read a UTF-8 text file with 1-based line numbers, CRLF/mixed line-ending header marker when applicable, hash=<hex> for edit.expected_hash, and per-line character truncation (max_line_chars)."
    );
    let mut input = schema["inputSchema"].clone();
    for (name, minimum, maximum) in [
        ("offset", 1.0, None),
        ("limit", 1.0, Some(2000.0)),
        ("max_line_chars", 40.0, Some(10000.0)),
    ] {
        let property = input["properties"][name].as_object_mut().unwrap();
        assert_eq!(property.remove("minimum").unwrap().as_f64(), Some(minimum));
        assert_eq!(property.remove("maximum").and_then(|v| v.as_f64()), maximum);
    }
    assert_eq!(
        input,
        json!({
            "type": "object",
            "required": ["path"],
            "additionalProperties": false,
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path to read."
                },
                "offset": {
                    "type": "integer",
                    "description": "1-based starting line number (default 1)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of lines to return (1..=2000, default 200)."
                },
                "max_line_chars": {
                    "type": "integer",
                    "description": "Maximum characters per line before truncating with '... (+N chars)' (40..=10000, default 500)."
                }
            }
        })
    );
}

#[tokio::test]
async fn cli_and_mcp_read_keep_hash_crlf_clamps_and_truncation() {
    let temp = tempfile::tempdir().unwrap();
    let lines = format!("{}\r\n{}", "é".repeat(501), "next\r\n".repeat(200));
    std::fs::write(temp.path().join("sample.txt"), &lines).unwrap();
    let guard = WorkspaceGuard::new(temp.path().into(), false).unwrap();

    let CliCommand::Workspace(command) = Cli::try_parse_from(["tool", "read", "sample.txt"])
        .unwrap()
        .command;
    let request = command.into_request().unwrap();
    assert_eq!(request.arguments, json!({"path":"sample.txt"}));
    assert!(Cli::try_parse_from(["tool", "read", "sample.txt", "--max-line-chars", "40"]).is_err());

    let direct = run_read(
        &guard,
        ReadArgs {
            path: "sample.txt".into(),
            ..ReadArgs::default()
        },
    )
    .unwrap();
    let cli = execute_workspace_tool(
        WorkspaceSurface::Cli,
        &guard,
        request.name,
        request.arguments,
    )
    .await;
    let mcp = execute_core_tool(&guard, "read", json!({"path":"sample.txt"})).await;
    assert!(!cli.is_error);
    assert!(!mcp.is_error);
    assert_eq!(cli.output, direct);
    assert_eq!(mcp.output, direct);
    let hash = content_hash(lines.as_bytes());
    assert!(direct.starts_with(&format!(
        "[sample.txt | CRLF | lines 1-200 of 201 | hash={hash}]"
    )));
    assert!(direct.contains(&format!("{}... (+1 chars)", "é".repeat(500))));

    let clamped = execute_core_tool(
        &guard,
        "read",
        json!({"path":"sample.txt","offset":0,"limit":0,"max_line_chars":1}),
    )
    .await;
    assert!(!clamped.is_error);
    assert!(clamped.output.contains("lines 1-1 of 201"));
    assert!(
        clamped
            .output
            .contains(&format!("{}... (+461 chars)", "é".repeat(40)))
    );

    let explicit = Cli::try_parse_from([
        "tool",
        "read",
        "sample.txt",
        "--offset",
        "2",
        "--limit",
        "1",
    ])
    .unwrap();
    let CliCommand::Workspace(command) = explicit.command;
    let request = command.into_request().unwrap();
    let cli = execute_workspace_tool(
        WorkspaceSurface::Cli,
        &guard,
        request.name,
        request.arguments,
    )
    .await;
    assert!(!cli.is_error);
    assert!(
        cli.output
            .ends_with("    2 | next\n... (199 more lines; limit reached)")
    );

    let malformed = execute_core_tool(&guard, "read", json!({"path":"sample.txt","typo":12})).await;
    assert!(malformed.is_error);
    assert!(malformed.output.contains("unknown field"));
}

#[tokio::test]
async fn adding_a_read_like_row_registers_cli_schema_and_executor() {
    assert!(CORE_WORKSPACE_TOOLS.contains(&"read_upper"));
    assert!(HARNESS_TOOL_NAMES.contains(&"read_upper"));
    let names: Vec<_> = WORKSPACE_TOOL_DESCRIPTORS
        .iter()
        .map(|row| row.meta.name)
        .collect();
    assert_eq!(names, ["read", "read_upper"]);
    let schemas = descriptor_schemas(WORKSPACE_TOOL_DESCRIPTORS, WorkspaceSurface::LocalMcp);
    assert_eq!(schemas[1]["name"], "read_upper");
    assert_eq!(schemas[1]["inputSchema"]["required"], json!(["path"]));

    let CliCommand::Workspace(command) = Cli::try_parse_from(["tool", "read_upper", "sample.txt"])
        .unwrap()
        .command;
    let request = command.into_request().unwrap();
    assert_eq!(request.name, "read_upper");
    assert_eq!(request.arguments, json!({"path":"sample.txt"}));

    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("sample.txt"), "hello\n").unwrap();
    let guard = WorkspaceGuard::new(temp.path().into(), false).unwrap();
    let ctx = CallCtx::with_workspace(&guard);
    let registry = build_registry(WORKSPACE_TOOL_DESCRIPTORS, WorkspaceSurface::LocalMcp).unwrap();
    let result = registry
        .dispatch(&ctx, "read-up", request.arguments.clone())
        .await;
    assert!(!result.is_error);
    assert!(result.output.ends_with("    1 | HELLO"));

    let worker = build_registry(WORKSPACE_TOOL_DESCRIPTORS, WorkspaceSurface::FleetWorker).unwrap();
    for name in ["read_upper", "read-up"] {
        let hidden = worker.dispatch(&ctx, name, request.arguments.clone()).await;
        assert!(hidden.is_error);
        assert!(hidden.output.starts_with("unknown tool:"));
    }
}
