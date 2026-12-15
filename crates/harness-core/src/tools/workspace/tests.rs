use std::time::Instant;

use clap::Parser;
use serde::Deserialize;

use super::*;
use crate::tools::{
    GrantOrigin, ScopeAccess, ScopeGrantSpec, content_hash, core_tool_schemas, execute_core_tool,
    execute_workspace_tool,
};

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
    let expected = [
        ("ls", "worker_ls", WorkerRule::Traverse),
        ("read", "worker_read", WorkerRule::ReadPath),
        ("edit", "worker_edit", WorkerRule::EditPath),
        ("shell", "worker_shell", WorkerRule::Shell),
        ("search", "worker_search", WorkerRule::Traverse),
    ];
    assert_eq!(specs.len(), expected.len());
    assert_eq!(remote_workspace_tools().count(), expected.len());
    for ((name, proxy, rule), (spec, remote)) in expected
        .iter()
        .zip(specs.iter().zip(remote_workspace_tools()))
    {
        assert_eq!(spec.proxy_name, remote.proxy_name);
        assert_eq!(remote.meta.name, *name);
        assert_eq!(remote.proxy_name, *proxy);
        assert_eq!(remote.rule, *rule);
        assert!(std::ptr::eq(remote_workspace_tool(name).unwrap(), remote));
        assert!(std::ptr::eq(remote_workspace_tool(proxy).unwrap(), remote));
    }
    let read = remote_workspace_tool("read").unwrap();
    assert_eq!(
        (read.validate)(json!({"path": "a.txt"})).unwrap(),
        json!({"path": "a.txt"})
    );
    assert!((read.validate)(json!({"path": "a.txt", "exec_id": "injected"})).is_err());
    for name in [
        "read_upper",
        "read-up",
        "worker_read_upper",
        "subagent",
        "fleet",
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
    assert_eq!(
        names,
        ["ls", "read", "edit", "shell", "search", "read_upper"]
    );
    let schemas = descriptor_schemas(WORKSPACE_TOOL_DESCRIPTORS, WorkspaceSurface::LocalMcp);
    assert_eq!(schemas[5]["name"], "read_upper");
    assert_eq!(schemas[5]["inputSchema"]["required"], json!(["path"]));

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

fn schema_entry(name: &str) -> Value {
    core_tool_schemas()
        .into_iter()
        .find(|entry| entry["name"] == name)
        .unwrap()
}

/// `minimum`/`maximum` may serialize as integers or floats; compare them as floats.
fn with_f64_bounds(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                match (key.as_str(), child.as_f64()) {
                    ("minimum" | "maximum", Some(number)) => *child = json!(number),
                    _ => with_f64_bounds(child),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(with_f64_bounds),
        _ => {}
    }
}

fn input_schema(name: &str) -> Value {
    let mut schema = schema_entry(name)["inputSchema"].clone();
    with_f64_bounds(&mut schema);
    schema
}

fn text_prop(ty: &str, description: &str) -> Value {
    json!({"type": ty, "description": description})
}

fn int_prop(minimum: f64, maximum: f64, description: &str) -> Value {
    json!({
        "type": "integer",
        "minimum": minimum,
        "maximum": maximum,
        "description": description,
    })
}

fn cli_request(argv: &[&str]) -> Result<WorkspaceRequest, clap::Error> {
    let cli = Cli::try_parse_from(["tool"].into_iter().chain(argv.iter().copied()))?;
    let CliCommand::Workspace(command) = cli.command;
    Ok(command.into_request().unwrap())
}

fn secret_workspace() -> (tempfile::TempDir, WorkspaceGuard) {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join(".env"), "hunter2-secret\n").unwrap();
    std::fs::write(temp.path().join("a.txt"), "visible hunter2\n").unwrap();
    let guard = WorkspaceGuard::new(temp.path().into(), false).unwrap();
    (temp, guard)
}

#[test]
fn ls_and_search_schemas_match_legacy_contract() {
    assert_eq!(
        schema_entry("ls")["description"],
        "List files and directories inside the workspace in tree order (or inspect a single file, returning 1 entry), respecting .gitignore and skipping .git/target/node_modules/__pycache__ by default."
    );
    assert_eq!(
        input_schema("ls"),
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": text_prop("string", "Directory or single file path relative to the workspace root (default '.'); passing a file returns 1 entry."),
                "depth": int_prop(1.0, 4.0, "Maximum directory traversal depth (1..=4, default 1)."),
                "show_hidden": text_prop("boolean", "Include dotfiles and dot-directories (default false; ignored paths like .git remain excluded unless respect_ignore=false)."),
                "max_entries": int_prop(1.0, 2000.0, "Maximum entries to return (1..=2000, default 200)."),
                "respect_ignore": text_prop("boolean", "Respect .gitignore and default ignored directories (.git, target, node_modules, __pycache__, .venv, .hg, .svn) (default true)."),
            },
        })
    );

    assert_eq!(
        schema_entry("search")["description"],
        "Search workspace files by content (plain substring by default, or regular expression with regex=true) and/or relative file path glob, respecting .gitignore and default ignore rules. Supports context_lines and files_only modes."
    );
    assert_eq!(
        input_schema("search"),
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": text_prop("string", "Pattern to search for inside text files (plain substring by default, or regular expression when regex=true; case-insensitive by default)."),
                "glob": text_prop("string", "File path glob filter (e.g. '*.rs', 'src/**/*.rs')."),
                "path": text_prop("string", "Directory or file path relative to the workspace root (default '.')."),
                "case_sensitive": text_prop("boolean", "Perform case-sensitive matching for query (default false)."),
                "regex": text_prop("boolean", "Treat query as a regular expression instead of a plain substring (default false)."),
                "context_lines": int_prop(0.0, 10.0, "Number of surrounding context lines to include before and after each match in grep mode (0..=10, default 0)."),
                "files_only": text_prop("boolean", "In grep mode, return matching relative file paths with match counts instead of matching lines (default false)."),
                "max_results": int_prop(1.0, 500.0, "Maximum matches or files to return (1..=500, default 50)."),
                "respect_ignore": text_prop("boolean", "Respect .gitignore and default ignored directories (default true)."),
            },
        })
    );
}

#[test]
fn edit_schema_matches_legacy_contract_with_text_edit_def() {
    assert_eq!(
        schema_entry("edit")["description"],
        "Edit an existing file via single or atomic multi-edit replacements (edits[]), or overwrite/create a file atomically (overwrite/content). Supports expected_hash staleness checks, CRLF auto-normalization/preservation, rejects no-op edits (old_text == new_text), and returns byte delta, new hash=<hex>, and a two-column unified diff preview."
    );
    let schema = input_schema("edit");
    assert_eq!(
        schema["$defs"]["TextEdit"],
        json!({
            "type": "object",
            "properties": {
                "old_text": {"type": "string"},
                "new_text": {"type": "string"},
                "replace_all": {"type": "boolean"},
            },
            "required": ["old_text", "new_text"],
            "additionalProperties": false,
        })
    );
    assert_eq!(schema["$defs"].as_object().unwrap().len(), 1);
    assert_eq!(
        schema["properties"],
        json!({
            "path": text_prop("string", "File path to edit or create."),
            "old_text": text_prop("string", "Exact existing text to replace (empty when creating with create_if_missing=true or using overwrite/edits)."),
            "new_text": text_prop("string", "Replacement text (or initial content when creating/overwriting if content is omitted)."),
            "replace_all": text_prop("boolean", "Replace all occurrences of old_text instead of requiring a unique match (default false)."),
            "create_if_missing": text_prop("boolean", "Create the file with new_text when it does not exist and old_text is empty (default false)."),
            "overwrite": text_prop("boolean", "Explicitly overwrite an existing file or create a new file atomically using content (or new_text) (default false)."),
            "content": text_prop("string", "Full file content to write when overwrite=true (falls back to new_text)."),
            "expected_hash": text_prop("string", "Optional 16-char hex content hash from read (hash=<hex>) for optimistic staleness verification; fails if the file changed or is missing."),
            "edits": {
                "type": "array",
                "description": "Apply multiple {old_text, new_text, replace_all?} replacements atomically in sequence; fails all if any edit fails.",
                "items": {"$ref": "#/$defs/TextEdit"},
            },
        })
    );
    assert_eq!(schema["required"], json!(["path"]));
    assert_eq!(schema["additionalProperties"], json!(false));
    assert_eq!(schema["type"], "object");
    assert!(schema.get("title").is_none() && schema.get("$schema").is_none());
}

#[test]
fn shell_schema_matches_legacy_contract() {
    assert_eq!(
        schema_entry("shell")["description"],
        "Run a shell command via `sh -c` with cwd inside the workspace, LC_ALL=C for predictable English errors, timeout (default 30s), and a 20 KiB per-stream head+tail line-aware output cap (configurable via max_output). When workspace confinement is enabled, sandbox defaults to true and passing sandbox=false is REJECTED unless started with --allow-outside-workspace. Under bwrap sandbox: read-only /usr, /bin, /sbin, /lib, /lib64, /etc/ssl, /etc/ca-certificates, /etc/resolv.conf, /etc/hosts, /etc/alternatives; /dev, /proc, /tmp; workspace bound read-write with .git/hooks and .git/config protected read-only; --unshare-net network isolation when supported; /home and /etc/passwd omitted. Do NOT invoke external agent CLIs via `-p` (e.g. `agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`) on your own; ONLY invoke them if explicitly requested by the user/prompt, and otherwise use the `subagent` tool."
    );
    assert_eq!(
        input_schema("shell"),
        json!({
            "type": "object",
            "required": ["command"],
            "additionalProperties": false,
            "properties": {
                "command": text_prop("string", "Shell command string to execute via `sh -c`."),
                "cwd": text_prop("string", "Working directory relative to the workspace root (default '.')."),
                "timeout_ms": int_prop(100.0, 300000.0, "Timeout in milliseconds (100..=300000, default 30000)."),
                "max_output": int_prop(1024.0, 262144.0, "Maximum captured output bytes per stream (stdout and stderr each capped up to max_output; default 20480)."),
                "sandbox": text_prop("boolean", "Confine the command via bwrap (read-only /usr, /bin, /sbin, /lib, /lib64, /etc/ssl, /etc/ca-certificates, /etc/resolv.conf, /etc/hosts, /etc/alternatives; /dev, /proc, /tmp; workspace read-write with .git/hooks and .git/config protected read-only; --unshare-net network isolation when supported; /home and /etc/passwd omitted). Defaults to true when workspace confinement is enabled; passing sandbox=false is rejected unless started with --allow-outside-workspace."),
            },
        })
    );
}

#[test]
fn cli_ls_and_edit_match_legacy_flags() {
    assert_eq!(cli_request(&["ls"]).unwrap().arguments, json!({}));
    let ls = cli_request(&["ls", "src"]).unwrap();
    assert_eq!(ls.name, "ls");
    assert_eq!(ls.arguments, json!({"path": "src"}));
    assert!(cli_request(&["ls", "--depth", "2"]).is_err());

    let edit = cli_request(&["edit", "a.txt", "--old", "x", "--new", "y"]).unwrap();
    assert_eq!(edit.name, "edit");
    assert_eq!(
        edit.arguments,
        json!({"path": "a.txt", "old_text": "x", "new_text": "y", "create_if_missing": true})
    );
    let created = cli_request(&["edit", "a.txt", "--old", "", "--new", "y"]).unwrap();
    assert_eq!(
        created.arguments,
        json!({"path": "a.txt", "new_text": "y", "create_if_missing": true})
    );
    assert!(cli_request(&["edit", "a.txt", "--old", "x", "--new", "y", "--overwrite"]).is_err());
    assert!(cli_request(&["edit", "a.txt"]).is_err());

    // `create_if_missing` is CLI-only: the MCP surface never sets it implicitly.
    let mcp: EditArgs = serde_json::from_value(json!({"path": "a.txt"})).unwrap();
    assert_eq!(mcp.create_if_missing, None);
}

#[test]
fn cli_shell_and_search_match_legacy_flags() {
    let shell = cli_request(&["shell", "echo", "hi", "there"]).unwrap();
    assert_eq!(shell.name, "shell");
    assert_eq!(shell.arguments, json!({"command": "echo hi there"}));
    let timed = cli_request(&["shell", "--timeout-secs", "3", "true"]).unwrap();
    assert_eq!(
        timed.arguments,
        json!({"command": "true", "timeout_ms": 3000})
    );
    let huge = cli_request(&["shell", "--timeout-secs", "18446744073709551615", "true"]).unwrap();
    assert_eq!(huge.arguments["timeout_ms"], json!(u64::MAX));
    assert!(cli_request(&["shell"]).is_err());

    let bare = cli_request(&["search", "--query", "foo"]).unwrap();
    assert_eq!(bare.name, "search");
    assert_eq!(
        bare.arguments,
        json!({"query": "foo", "case_sensitive": false, "regex": false, "files_only": false})
    );
    let full = cli_request(&[
        "search",
        "--query",
        "foo",
        "--glob",
        "*.rs",
        "--path",
        "src",
        "--case-sensitive",
        "--regex",
        "--files-only",
        "--max-results",
        "5",
        "-C",
        "3",
    ])
    .unwrap();
    assert_eq!(
        full.arguments,
        json!({
            "query": "foo",
            "glob": "*.rs",
            "path": "src",
            "case_sensitive": true,
            "regex": true,
            "context_lines": 3,
            "files_only": true,
            "max_results": 5,
        })
    );
    let long = cli_request(&["search", "--glob", "*.rs", "--context", "2"]).unwrap();
    assert_eq!(long.arguments["context_lines"], json!(2));
    assert!(long.arguments.get("respect_ignore").is_none());
}

#[tokio::test]
async fn migrated_tools_reject_unknown_fields() {
    let temp = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(temp.path().into(), false).unwrap();
    let cases = [
        ("ls", json!({"typo": 1})),
        ("edit", json!({"path": "a.txt", "typo": 1})),
        (
            "edit",
            json!({"path": "a.txt", "edits": [{"old_text": "a", "new_text": "b", "typo": 1}]}),
        ),
        ("shell", json!({"command": "true", "typo": 1})),
        ("search", json!({"query": "a", "typo": 1})),
    ];
    for (name, args) in cases {
        let result = execute_core_tool(&guard, name, args).await;
        assert!(result.is_error, "{name}");
        assert!(
            result.output.contains("unknown field"),
            "{name}: {}",
            result.output
        );
    }
    let unknown = execute_core_tool(&guard, "nope", json!({})).await;
    assert!(unknown.is_error);
    assert_eq!(unknown.output, "unknown tool: nope");
}

#[tokio::test]
async fn secret_files_stay_denied_to_search_and_edit_but_listed_by_ls() {
    let (temp, guard) = secret_workspace();

    let direct = execute_core_tool(
        &guard,
        "search",
        json!({"query": "hunter2", "path": ".env"}),
    )
    .await;
    assert!(direct.is_error);
    assert!(direct.output.contains("secret"), "{}", direct.output);

    let scan = execute_core_tool(
        &guard,
        "search",
        json!({"query": "hunter2", "respect_ignore": false}),
    )
    .await;
    assert!(!scan.is_error, "{}", scan.output);
    assert!(scan.output.contains("a.txt"), "{}", scan.output);
    assert!(!scan.output.contains("hunter2-secret"), "{}", scan.output);

    let edit = execute_core_tool(
        &guard,
        "edit",
        json!({"path": ".env", "old_text": "hunter2", "new_text": "x"}),
    )
    .await;
    assert!(edit.is_error);
    assert!(edit.output.contains("secret"), "{}", edit.output);
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".env")).unwrap(),
        "hunter2-secret\n"
    );

    let listing = execute_core_tool(&guard, "ls", json!({"show_hidden": true})).await;
    assert!(!listing.is_error, "{}", listing.output);
    assert!(listing.output.contains(".env"), "{}", listing.output);
    assert!(!listing.output.contains("hunter2"), "{}", listing.output);
}

#[tokio::test]
async fn shell_rejects_unsandboxed_calls_under_confinement() {
    let temp = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(temp.path().into(), false).unwrap();
    let result = execute_core_tool(
        &guard,
        "shell",
        json!({"command": "echo hi", "sandbox": false}),
    )
    .await;
    assert!(result.is_error);
    assert!(
        result.output.contains("sandbox=false is not allowed"),
        "{}",
        result.output
    );

    let bad_cwd = execute_core_tool(
        &guard,
        "shell",
        json!({"command": "true", "cwd": "missing"}),
    )
    .await;
    assert!(bad_cwd.is_error);
}

#[test]
fn remote_validators_reject_semantic_errors_and_injected_keys() {
    let validate = |tool: &str, args: Value| (remote_workspace_tool(tool).unwrap().validate)(args);
    let reason = |tool: &str, args: Value| validate(tool, args).unwrap_err().to_string();

    assert!(reason("edit", json!({"path": ""})).contains("'path' cannot be empty"));
    assert!(reason("edit", json!({"path": "  "})).contains("'path' cannot be empty"));
    assert!(
        reason(
            "edit",
            json!({"path": "a", "overwrite": true, "edits": [{"old_text": "a", "new_text": "b"}]}),
        )
        .contains("cannot combine overwrite=true with edits")
    );
    assert!(
        reason(
            "edit",
            json!({"path": "a", "old_text": "a", "edits": [{"old_text": "a", "new_text": "b"}]}),
        )
        .contains("cannot combine old_text with edits")
    );
    assert!(
        reason("edit", json!({"path": "a", "edits": []})).contains("edits array cannot be empty")
    );
    assert!(reason("shell", json!({"command": ""})).contains("command cannot be empty"));
    assert!(reason("shell", json!({"command": "  \n"})).contains("command cannot be empty"));
    assert!(
        reason("search", json!({})).contains("search requires at least one of 'query' or 'glob'")
    );
    assert!(reason("search", json!({"query": "", "glob": "  "})).contains("search requires"));

    assert_eq!(
        validate("search", json!({"glob": "*.rs"})).unwrap(),
        json!({"glob": "*.rs"})
    );
    assert_eq!(
        validate("edit", json!({"path": "a", "new_text": "b"})).unwrap(),
        json!({"path": "a", "new_text": "b"})
    );

    let bases = [
        ("ls", json!({})),
        ("read", json!({"path": "a"})),
        ("edit", json!({"path": "a"})),
        ("shell", json!({"command": "true"})),
        ("search", json!({"query": "x"})),
    ];
    for (tool, base) in bases {
        assert!(validate(tool, base.clone()).is_ok(), "{tool}");
        for key in ["exec_id", "lease", "project_root"] {
            let mut injected = base.clone();
            injected[key] = json!("injected");
            assert!(validate(tool, injected).is_err(), "{tool} accepted {key}");
        }
    }
}

#[tokio::test]
async fn edit_spends_a_single_use_write_grant_exactly_once() {
    let base = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(base.path()).unwrap();
    let (ws, other) = (base.join("ws"), base.join("other"));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("a.txt"), "one").unwrap();
    let guard = WorkspaceGuard::new(ws, false).unwrap();
    let grant = ScopeGrantSpec {
        grant_id: "once".into(),
        path: other.display().to_string(),
        access: ScopeAccess::Write,
        origin: GrantOrigin::Human,
        task_id: "t1".into(),
        ttl_secs: 60,
        max_uses: Some(1),
    }
    .to_grant(Instant::now())
    .unwrap();
    guard.scope().insert(grant).unwrap();

    // The gate's `prepare` checks the path with `consume = false`; only `run_edit` spends the use.
    let target = other.join("a.txt").display().to_string();
    let first = execute_workspace_tool(
        WorkspaceSurface::LocalMcp,
        &guard,
        "edit",
        json!({"path": target, "old_text": "one", "new_text": "two"}),
    )
    .await;
    assert!(!first.is_error, "{}", first.output);
    assert_eq!(std::fs::read_to_string(other.join("a.txt")).unwrap(), "two");

    let second = execute_workspace_tool(
        WorkspaceSurface::LocalMcp,
        &guard,
        "edit",
        json!({"path": target, "old_text": "two", "new_text": "three"}),
    )
    .await;
    assert!(second.is_error);
    assert_eq!(std::fs::read_to_string(other.join("a.txt")).unwrap(), "two");
}
