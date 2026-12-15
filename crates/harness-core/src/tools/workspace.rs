use std::sync::{Arc, OnceLock};

use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::contract::{
    AccessClass, ApprovalPolicy, BoxCall, CallCtx, Decision, Denied, ExecutionPlane, Gate, Guarded,
    GuardedTool, OutputKind, Registry, RegistryError, Tool, ToolMeta,
};
use super::edit::{EditArgs, EditCliArgs, run_edit};
use super::ls::{LsArgs, run_ls};
use super::read::{ReadArgs, run_read};
use super::search::{SearchArgs, SearchCliArgs, run_search};
use super::shell::{ShellArgs, ShellCliArgs, run_shell};
use super::toolset::RESERVED_WORKSPACE_NAMES;
use super::{ToolGroup, ToolResult, WorkspaceGuard};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSurface {
    Cli,
    LocalMcp,
    Acp,
    FleetWorker,
}

/// Routing hint for the worker's own path, lease and approval checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerRule {
    ReadPath,
    EditPath,
    Traverse,
    Shell,
}

/// Executor-free projection for authorized remote workspace calls.
pub struct RemoteSpec {
    pub meta: &'static ToolMeta,
    pub proxy_name: &'static str,
    pub rule: WorkerRule,
    pub validate: fn(Value) -> Result<Value, Denied>,
}

/// Token action required by a worker rule.
pub fn required_scope_action(rule: WorkerRule) -> &'static str {
    match rule {
        WorkerRule::ReadPath | WorkerRule::Traverse => "tool",
        WorkerRule::EditPath => "edit",
        WorkerRule::Shell => "exec",
    }
}

const fn remote_rule(
    surfaces: &[WorkspaceSurface],
    project_remote: bool,
    rule: Option<WorkerRule>,
    access: AccessClass,
) -> Option<WorkerRule> {
    if !project_remote {
        return None;
    }
    let mut index = 0;
    while index < surfaces.len() {
        if matches!(surfaces[index], WorkspaceSurface::FleetWorker) {
            return match (rule, access) {
                (Some(WorkerRule::ReadPath | WorkerRule::Traverse), AccessClass::Read)
                | (Some(WorkerRule::EditPath), AccessClass::Write)
                | (Some(WorkerRule::Shell), AccessClass::Execute) => rule,
                _ => None,
            };
        }
        index += 1;
    }
    None
}

pub struct WorkspaceToolDescriptor {
    pub meta: &'static ToolMeta,
    pub surfaces: &'static [WorkspaceSurface],
    pub group: ToolGroup,
    pub worker_rule: Option<WorkerRule>,
    pub project_remote: bool,
    pub bind_local: fn() -> GuardedTool,
    pub validate: fn(Value) -> Result<Value, Denied>,
    remote_spec: Option<RemoteSpec>,
}

impl WorkspaceToolDescriptor {
    pub fn supports(&self, surface: WorkspaceSurface) -> bool {
        self.surfaces.contains(&surface)
    }
}

#[derive(Debug)]
pub struct WorkspaceRequest {
    pub name: &'static str,
    pub arguments: Value,
}

/// Generates the normalized MCP input schema for a typed argument object.
pub fn mcp_input_schema<A: JsonSchema>() -> Value {
    let mut schema = json!(schemars::schema_for!(A));
    assert!(schema.is_object(), "workspace Args object schema");
    normalize_schema(&mut schema);
    schema
}

/// Rewrites a generated schema into the shape MCP has historically advertised: omittable,
/// non-null scalars without schemars-only annotations (`format`, `default`, `title`).
fn normalize_schema(node: &mut Value) {
    let Some(object) = node.as_object_mut() else {
        return;
    };
    object.remove("$schema");
    object.remove("title");
    object.remove("default");
    let mut single = None;
    if let Some(types) = object.get_mut("type").and_then(Value::as_array_mut) {
        types.retain(|ty| ty.as_str() != Some("null"));
        if let [ty] = types.as_slice() {
            single = Some(ty.clone());
        }
    }
    if let Some(ty) = single {
        object.insert("type".into(), ty);
    }
    if object.get("type").and_then(Value::as_str) == Some("integer") {
        object.remove("format");
    }
    for key in ["properties", "$defs", "definitions"] {
        if let Some(children) = object.get_mut(key).and_then(Value::as_object_mut) {
            children.values_mut().for_each(normalize_schema);
        }
    }
    if let Some(items) = object.get_mut("items") {
        normalize_schema(items);
    }
}

fn decode<A: DeserializeOwned>(name: &str, raw: Value) -> Result<A, Denied> {
    if !raw.is_object() {
        return Err(Denied::new(format!(
            "invalid arguments for {name}: expected an object"
        )));
    }
    serde_json::from_value(raw)
        .map_err(|err| Denied::new(format!("invalid arguments for {name}: {err}")))
}

fn encode<A: Serialize>(name: &str, args: A) -> Result<Value, Denied> {
    serde_json::to_value(args)
        .map_err(|err| Denied::new(format!("invalid arguments for {name}: {err}")))
}

struct SyncBinding<A> {
    meta: &'static ToolMeta,
    execute: fn(&WorkspaceGuard, A) -> anyhow::Result<String>,
}

impl<A: Send + 'static> Tool<A> for SyncBinding<A> {
    fn meta(&self) -> &ToolMeta {
        self.meta
    }

    fn plane(&self) -> ExecutionPlane {
        ExecutionPlane::Workspace
    }

    fn call<'a>(&'a self, ctx: &'a CallCtx<'_>, args: A) -> BoxCall<'a, ToolResult> {
        Box::pin(async move {
            let guard = match ctx.workspace() {
                Ok(guard) => guard,
                Err(denied) => return denied.into_result(),
            };
            match (self.execute)(guard, args) {
                Ok(output) => ToolResult::ok(output),
                Err(err) => Denied::new(format!("{err:#}")).into_result(),
            }
        })
    }
}

/// Boxed executor so async tools (`shell`) share one binding shape.
type AsyncExecute<A> = for<'a> fn(&'a WorkspaceGuard, A) -> BoxCall<'a, anyhow::Result<String>>;

struct AsyncBinding<A> {
    meta: &'static ToolMeta,
    execute: AsyncExecute<A>,
}

impl<A: Send + 'static> Tool<A> for AsyncBinding<A> {
    fn meta(&self) -> &ToolMeta {
        self.meta
    }

    fn plane(&self) -> ExecutionPlane {
        ExecutionPlane::Workspace
    }

    fn call<'a>(&'a self, ctx: &'a CallCtx<'_>, args: A) -> BoxCall<'a, ToolResult> {
        Box::pin(async move {
            let guard = match ctx.workspace() {
                Ok(guard) => guard,
                Err(denied) => return denied.into_result(),
            };
            match (self.execute)(guard, args).await {
                Ok(output) => ToolResult::ok(output),
                Err(err) => Denied::new(format!("{err:#}")).into_result(),
            }
        })
    }
}

fn boxed_shell(guard: &WorkspaceGuard, args: ShellArgs) -> BoxCall<'_, anyhow::Result<String>> {
    Box::pin(run_shell(guard, args))
}

struct LocalPolicy;

impl<A> ApprovalPolicy<A, ()> for LocalPolicy {
    fn classify(&self, _: &CallCtx<'_>, _: &A) -> Result<(), Denied> {
        Ok(())
    }
}

struct LocalReadGate<A> {
    name: &'static str,
    path: fn(&A) -> &str,
}

impl<A: DeserializeOwned + Send + Sync + 'static> Gate<A, ()> for LocalReadGate<A> {
    fn prepare<'a>(&'a self, ctx: &'a CallCtx<'_>, raw: Value) -> BoxCall<'a, Result<A, Denied>> {
        Box::pin(async move {
            let args = decode(self.name, raw)?;
            let guard = ctx.workspace()?;
            let path = (self.path)(&args);
            let target = guard
                .resolve_existing_with(path, false)
                .map_err(|err| Denied::new(format!("{err:#}")))?;
            guard
                .check_not_secret(&target, path)
                .map_err(|err| Denied::new(format!("{err:#}")))?;
            Ok(args)
        })
    }

    fn resolve<'a>(
        &'a self,
        _: &'a CallCtx<'_>,
        _: &'a A,
        _: &'a (),
    ) -> BoxCall<'a, Result<Decision, Denied>> {
        Box::pin(async { Ok(Decision::approved()) })
    }

    fn recheck<'a>(
        &'a self,
        _: &'a CallCtx<'_>,
        _: &'a A,
        _: &'a (),
        _: &'a Decision,
    ) -> BoxCall<'a, Result<(), Denied>> {
        // Local reads resolve again and spend a grant use immediately before opening the file.
        Box::pin(async { Ok(()) })
    }
}

fn bind_read<A: DeserializeOwned + Send + Sync + 'static>(
    meta: &'static ToolMeta,
    execute: fn(&WorkspaceGuard, A) -> anyhow::Result<String>,
    path: fn(&A) -> &str,
) -> GuardedTool {
    Guarded::new(
        Arc::new(SyncBinding { meta, execute }),
        Arc::new(LocalPolicy),
        Arc::new(LocalReadGate {
            name: meta.name,
            path,
        }),
        *meta,
    )
    .into_entry()
}

fn into_denied(err: anyhow::Error) -> Denied {
    Denied::new(format!("{err:#}"))
}

/// Semantic pre-check shared by the local gate and the remote validator.
fn validate_edit(args: &EditArgs) -> Result<(), Denied> {
    if args.path.trim().is_empty() {
        return Err(Denied::new(
            "invalid arguments for edit: 'path' cannot be empty",
        ));
    }
    let has_edits = args.edits.as_ref().is_some_and(|edits| !edits.is_empty());
    if args.overwrite == Some(true) && has_edits {
        return Err(Denied::new("cannot combine overwrite=true with edits"));
    }
    if let Some(edits) = &args.edits {
        if edits.is_empty() {
            return Err(Denied::new("edits array cannot be empty"));
        }
        if !args.old_text.is_empty() {
            return Err(Denied::new(
                "cannot combine old_text with edits; place all replacements inside edits",
            ));
        }
    }
    Ok(())
}

fn validate_shell(args: &ShellArgs) -> Result<(), Denied> {
    if args.command.trim().is_empty() {
        return Err(Denied::new("command cannot be empty"));
    }
    Ok(())
}

fn validate_search(args: &SearchArgs) -> Result<(), Denied> {
    let query = args.query.as_deref().filter(|query| !query.is_empty());
    let glob = args
        .glob
        .as_deref()
        .map(str::trim)
        .filter(|glob| !glob.is_empty());
    if query.is_none() && glob.is_none() {
        return Err(Denied::new(
            "search requires at least one of 'query' or 'glob'",
        ));
    }
    Ok(())
}

fn check_ls(guard: &WorkspaceGuard, args: &LsArgs) -> Result<(), Denied> {
    // `ls` lists names only, so it deliberately skips the secret deny-list.
    let raw = args
        .path
        .as_deref()
        .filter(|path| !path.trim().is_empty())
        .unwrap_or(".");
    guard
        .resolve_existing_with(raw, false)
        .map_err(into_denied)?;
    Ok(())
}

fn check_search(guard: &WorkspaceGuard, args: &SearchArgs) -> Result<(), Denied> {
    validate_search(args)?;
    let raw = args
        .path
        .as_deref()
        .filter(|path| !path.trim().is_empty())
        .unwrap_or(".");
    let target = guard
        .resolve_existing_with(raw, false)
        .map_err(into_denied)?;
    guard.check_not_secret(&target, raw).map_err(into_denied)
}

fn check_edit(guard: &WorkspaceGuard, args: &EditArgs) -> Result<(), Denied> {
    validate_edit(args)?;
    // Every write check runs here without spending a grant use; `run_edit` spends it.
    guard
        .resolve_for_write_with(&args.path, false)
        .map_err(into_denied)?;
    Ok(())
}

fn check_shell(guard: &WorkspaceGuard, args: &ShellArgs) -> Result<(), Denied> {
    validate_shell(args)?;
    if !guard.allow_outside() && args.sandbox == Some(false) {
        return Err(Denied::new(
            "sandbox=false is not allowed while workspace confinement is enabled (start mini_harness with --allow-outside-workspace to allow unsandboxed shell commands)",
        ));
    }
    let raw_cwd = args.cwd.as_deref().unwrap_or(".");
    let cwd = guard
        .resolve_existing_with(raw_cwd, false)
        .map_err(into_denied)?;
    if !cwd.is_dir() {
        return Err(Denied::new(format!(
            "cwd is not a directory: {}",
            guard.display_rel(&cwd)
        )));
    }
    Ok(())
}

struct LocalGate<A> {
    name: &'static str,
    check: fn(&WorkspaceGuard, &A) -> Result<(), Denied>,
}

impl<A: DeserializeOwned + Send + Sync + 'static> Gate<A, ()> for LocalGate<A> {
    fn prepare<'a>(&'a self, ctx: &'a CallCtx<'_>, raw: Value) -> BoxCall<'a, Result<A, Denied>> {
        Box::pin(async move {
            let args = decode(self.name, raw)?;
            (self.check)(ctx.workspace()?, &args)?;
            Ok(args)
        })
    }

    fn resolve<'a>(
        &'a self,
        _: &'a CallCtx<'_>,
        _: &'a A,
        _: &'a (),
    ) -> BoxCall<'a, Result<Decision, Denied>> {
        Box::pin(async { Ok(Decision::approved()) })
    }

    fn recheck<'a>(
        &'a self,
        _: &'a CallCtx<'_>,
        _: &'a A,
        _: &'a (),
        _: &'a Decision,
    ) -> BoxCall<'a, Result<(), Denied>> {
        // The executor resolves again and spends a grant use; `prepare` never does.
        Box::pin(async { Ok(()) })
    }
}

fn bind_checked<A: DeserializeOwned + Send + Sync + 'static>(
    meta: &'static ToolMeta,
    tool: impl Tool<A> + 'static,
    check: fn(&WorkspaceGuard, &A) -> Result<(), Denied>,
) -> GuardedTool {
    Guarded::new(
        Arc::new(tool),
        Arc::new(LocalPolicy),
        Arc::new(LocalGate {
            name: meta.name,
            check,
        }),
        *meta,
    )
    .into_entry()
}

fn bind_ls(
    meta: &'static ToolMeta,
    execute: fn(&WorkspaceGuard, LsArgs) -> anyhow::Result<String>,
) -> GuardedTool {
    bind_checked(meta, SyncBinding { meta, execute }, check_ls)
}

fn bind_search(
    meta: &'static ToolMeta,
    execute: fn(&WorkspaceGuard, SearchArgs) -> anyhow::Result<String>,
) -> GuardedTool {
    bind_checked(meta, SyncBinding { meta, execute }, check_search)
}

fn bind_edit(
    meta: &'static ToolMeta,
    execute: fn(&WorkspaceGuard, EditArgs) -> anyhow::Result<String>,
) -> GuardedTool {
    bind_checked(meta, SyncBinding { meta, execute }, check_edit)
}

fn bind_shell(meta: &'static ToolMeta, execute: AsyncExecute<ShellArgs>) -> GuardedTool {
    bind_checked(meta, AsyncBinding { meta, execute }, check_shell)
}

// Entry point: rows are `Variant(Args) => {..}` (the Args type doubles as the clap type) or
// `Variant(Args, cli: CliArgs => CliArgs::into_args) => {..}`. `workspace_tools_norm!` rewrites
// the shorthand so `workspace_tools_emit!` (and the clap derive) only ever see concrete types.
macro_rules! workspace_tools {
    ($($rows:tt)*) => {
        workspace_tools_norm! { [] $($rows)* }
    };
}

macro_rules! workspace_tools_norm {
    ([$($done:tt)*]) => {
        workspace_tools_emit! { $($done)* }
    };
    (
        [$($done:tt)*]
        $variant:ident($args:ty, cli: $cli:ty => $from_cli:path) => $body:tt
        $(, $($rest:tt)*)?
    ) => {
        workspace_tools_norm! {
            [$($done)* $variant($args, cli: $cli => $from_cli) => $body,]
            $($($rest)*)?
        }
    };
    (
        [$($done:tt)*]
        $variant:ident($args:ty) => $body:tt
        $(, $($rest:tt)*)?
    ) => {
        workspace_tools_norm! {
            [$($done)* $variant($args, cli: $args => std::convert::identity) => $body,]
            $($($rest)*)?
        }
    };
}

macro_rules! workspace_tools_emit {
    ($(
        $variant:ident($args:ty, cli: $cli:ty => $from_cli:path) => {
            name: $name:literal,
            aliases: [$($alias:literal),* $(,)?],
            about: $about:literal,
            summary: $summary:literal,
            output: $output:ident,
            access: $access:ident,
            group: $group:ident,
            surfaces: [$($surface:ident),* $(,)?],
            worker_rule: $worker_rule:expr,
            project_remote: $project_remote:expr,
            bind: $bind:ident($executor:path $(, $binding_arg:expr)*),
            $(normalize: $normalize:path,)?
            $(validate: $validate:path,)?
        }
    ),+ $(,)?) => {
        #[derive(Debug, clap::Subcommand)]
        pub enum WorkspaceCommand {
            $(
                #[command(name = $name, about = $about $(, alias = $alias)*)]
                $variant {
                    #[command(flatten)]
                    args: $cli,
                },
            )+
        }

        impl WorkspaceCommand {
            pub fn into_request(self) -> Result<WorkspaceRequest, serde_json::Error> {
                match self {
                    $(
                        Self::$variant { args } => {
                            let args = $from_cli(args);
                            $(let args = $normalize(args);)?
                            Ok(WorkspaceRequest {
                                name: $name,
                                arguments: serde_json::to_value(args)?,
                            })
                        }
                    )+
                }
            }
        }

        pub static WORKSPACE_TOOL_DESCRIPTORS: &[WorkspaceToolDescriptor] = &[
            $(
                {
                    static META: ToolMeta = ToolMeta {
                        id: concat!("workspace.", $name),
                        name: $name,
                        aliases: &[$($alias),*],
                        summary: $summary,
                        input_schema: || {
                            static SCHEMA: OnceLock<Value> = OnceLock::new();
                            SCHEMA.get_or_init(mcp_input_schema::<$args>).clone()
                        },
                        output: OutputKind::$output,
                        access: AccessClass::$access,
                    };
                    const SURFACES: &[WorkspaceSurface] = &[$(WorkspaceSurface::$surface),*];
                    const RULE: Option<WorkerRule> = $worker_rule;
                    const PROJECT_REMOTE: bool = $project_remote;
                    const VALIDATE: fn(Value) -> Result<Value, Denied> = |raw| {
                        let args = decode::<$args>($name, raw)?;
                        $($validate(&args)?;)?
                        $(let args = $normalize(args);)?
                        encode($name, args)
                    };
                    WorkspaceToolDescriptor {
                        meta: &META,
                        surfaces: SURFACES,
                        group: ToolGroup::$group,
                        worker_rule: RULE,
                        project_remote: PROJECT_REMOTE,
                        bind_local: || $bind(&META, $executor $(, $binding_arg)*),
                        validate: VALIDATE,
                        remote_spec: match remote_rule(SURFACES, PROJECT_REMOTE, RULE, AccessClass::$access) {
                            Some(rule) => Some(RemoteSpec {
                                meta: &META,
                                proxy_name: concat!("worker_", $name),
                                rule,
                                validate: VALIDATE,
                            }),
                            None => None,
                        },
                    }
                },
            )+
        ];

        pub const CORE_WORKSPACE_TOOLS: &[&str] = &[$($name),+];
    };
}

// The acceptance fixture extends the production inventory with one extra row.
macro_rules! workspace_inventory {
    ($($extra:tt)*) => {
        workspace_tools! {
            Ls(LsArgs) => {
                name: "ls",
                aliases: [],
                about: "List directory contents",
                summary: "List files and directories inside the workspace in tree order (or inspect a single file, returning 1 entry), respecting .gitignore and skipping .git/target/node_modules/__pycache__ by default.",
                output: Text,
                access: Read,
                group: WorkspaceRead,
                surfaces: [Cli, LocalMcp, Acp, FleetWorker],
                worker_rule: Some(WorkerRule::Traverse),
                project_remote: true,
                bind: bind_ls(run_ls),
            },
            Read(ReadArgs) => {
                name: "read",
                aliases: [],
                about: "Read file lines",
                summary: "Read a UTF-8 text file with 1-based line numbers, CRLF/mixed line-ending header marker when applicable, hash=<hex> for edit.expected_hash, and per-line character truncation (max_line_chars).",
                output: Text,
                access: Read,
                group: WorkspaceRead,
                surfaces: [Cli, LocalMcp, Acp, FleetWorker],
                worker_rule: Some(WorkerRule::ReadPath),
                project_remote: true,
                bind: bind_read(run_read, |args: &ReadArgs| &args.path),
            },
            Edit(EditArgs, cli: EditCliArgs => EditCliArgs::into_args) => {
                name: "edit",
                aliases: [],
                about: "Edit a file via exact string replacement",
                summary: "Edit an existing file via single or atomic multi-edit replacements (edits[]), or overwrite/create a file atomically (overwrite/content). Supports expected_hash staleness checks, CRLF auto-normalization/preservation, rejects no-op edits (old_text == new_text), and returns byte delta, new hash=<hex>, and a two-column unified diff preview.",
                output: Text,
                access: Write,
                group: WorkspaceWrite,
                surfaces: [Cli, LocalMcp, Acp, FleetWorker],
                worker_rule: Some(WorkerRule::EditPath),
                project_remote: true,
                bind: bind_edit(run_edit),
                validate: validate_edit,
            },
            Shell(ShellArgs, cli: ShellCliArgs => ShellCliArgs::into_args) => {
                name: "shell",
                aliases: [],
                about: "Execute a shell command inside workspace",
                summary: "Run a shell command via `sh -c` with cwd inside the workspace, LC_ALL=C for predictable English errors, timeout (default 30s), and a 20 KiB per-stream head+tail line-aware output cap (configurable via max_output). When workspace confinement is enabled, sandbox defaults to true and passing sandbox=false is REJECTED unless started with --allow-outside-workspace. Under bwrap sandbox: read-only /usr, /bin, /sbin, /lib, /lib64, /etc/ssl, /etc/ca-certificates, /etc/resolv.conf, /etc/hosts, /etc/alternatives; /dev, /proc, /tmp; workspace bound read-write with .git/hooks and .git/config protected read-only; --unshare-net network isolation when supported; /home and /etc/passwd omitted. Do NOT invoke external agent CLIs via `-p` (e.g. `agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`) on your own; ONLY invoke them if explicitly requested by the user/prompt, and otherwise use the `subagent` tool.",
                output: Text,
                access: Execute,
                group: Exec,
                surfaces: [Cli, LocalMcp, Acp, FleetWorker],
                worker_rule: Some(WorkerRule::Shell),
                project_remote: true,
                bind: bind_shell(boxed_shell),
                validate: validate_shell,
            },
            Search(SearchArgs, cli: SearchCliArgs => SearchCliArgs::into_args) => {
                name: "search",
                aliases: [],
                about: "Search files in workspace (grep/glob)",
                summary: "Search workspace files by content (plain substring by default, or regular expression with regex=true) and/or relative file path glob, respecting .gitignore and default ignore rules. Supports context_lines and files_only modes.",
                output: Text,
                access: Read,
                group: WorkspaceRead,
                surfaces: [Cli, LocalMcp, Acp, FleetWorker],
                worker_rule: Some(WorkerRule::Traverse),
                project_remote: true,
                bind: bind_search(run_search),
                validate: validate_search,
            },
            $($extra)*
        }
    };
}

workspace_inventory!();

/// Concatenates the core workspace names and surface defaults in canonical order.
pub const fn workspace_with_defaults<const N: usize>(
    defaults: &[&'static str],
) -> [&'static str; N] {
    let workspace_len = CORE_WORKSPACE_TOOLS.len();
    assert!(N == workspace_len + defaults.len());

    let mut names = [""; N];
    let mut index = 0;
    while index < workspace_len {
        names[index] = CORE_WORKSPACE_TOOLS[index];
        index += 1;
    }

    let mut index = 0;
    while index < defaults.len() {
        names[workspace_len + index] = defaults[index];
        index += 1;
    }

    names
}

#[cfg(test)]
mod tests;

fn build_remote_specs(
    entries: impl IntoIterator<Item = &'static WorkspaceToolDescriptor>,
) -> Option<Vec<&'static RemoteSpec>> {
    let mut names: std::collections::HashSet<_> =
        RESERVED_WORKSPACE_NAMES.iter().copied().collect();
    let mut specs = Vec::new();
    for entry in entries {
        for name in [entry.meta.id, entry.meta.name]
            .into_iter()
            .chain(entry.meta.aliases.iter().copied())
        {
            if name.is_empty()
                || name.trim() != name
                || name.to_ascii_lowercase() != name
                || name.starts_with("worker_")
                || !names.insert(name)
            {
                return None;
            }
        }
        if let Some(spec) = &entry.remote_spec {
            if !names.insert(spec.proxy_name) {
                return None;
            }
            specs.push(spec);
        }
    }
    Some(specs)
}

/// Lists descriptor-backed tools that opt into authorized remote execution.
pub fn remote_workspace_tools() -> impl Iterator<Item = &'static RemoteSpec> {
    static REMOTE: OnceLock<Vec<&'static RemoteSpec>> = OnceLock::new();
    REMOTE
        .get_or_init(|| build_remote_specs(WORKSPACE_TOOL_DESCRIPTORS).unwrap_or_default())
        .iter()
        .copied()
}

/// Accepts the canonical inner name, a registered alias, or the `worker_`-prefixed proxy name.
pub fn remote_workspace_tool(name: &str) -> Option<&'static RemoteSpec> {
    remote_workspace_tools().find(|spec| {
        spec.meta.name == name || spec.meta.aliases.contains(&name) || spec.proxy_name == name
    })
}

/// Looks up an exact public name or registered alias for a migrated workspace tool.
pub fn workspace_tool_descriptor(name: &str) -> Option<&'static WorkspaceToolDescriptor> {
    WORKSPACE_TOOL_DESCRIPTORS
        .iter()
        .find(|entry| entry.meta.name == name || entry.meta.aliases.contains(&name))
}

/// Returns the exact canonical public name for a workspace tool name or alias.
pub fn canonical_workspace_tool_name(name: &str) -> Option<&'static str> {
    workspace_tool_descriptor(name).map(|entry| entry.meta.name)
}

pub(super) fn workspace_tool_group(name: &str) -> Option<ToolGroup> {
    workspace_tool_descriptor(name).map(|entry| entry.group)
}

/// Lists canonical names offered by a workspace adapter, in descriptor order.
pub fn workspace_tool_names(surface: WorkspaceSurface) -> impl Iterator<Item = &'static str> {
    WORKSPACE_TOOL_DESCRIPTORS
        .iter()
        .filter(move |entry| entry.supports(surface))
        .map(|entry| entry.meta.name)
}

pub(super) async fn dispatch(
    surface: WorkspaceSurface,
    guard: &WorkspaceGuard,
    name: &str,
    raw: Value,
) -> ToolResult {
    static REGISTRIES: [OnceLock<Result<Registry, RegistryError>>; 4] =
        [const { OnceLock::new() }; 4];

    let registry = REGISTRIES[surface as usize]
        .get_or_init(|| build_registry(WORKSPACE_TOOL_DESCRIPTORS, surface));
    match registry {
        Ok(registry) => {
            registry
                .dispatch(&CallCtx::with_workspace(guard), name, raw)
                .await
        }
        Err(err) => Denied::new(format!("workspace tool registry: {err}")).into_result(),
    }
}

fn build_registry(
    entries: &[WorkspaceToolDescriptor],
    surface: WorkspaceSurface,
) -> Result<Registry, RegistryError> {
    let mut registry = Registry::new(ExecutionPlane::Workspace, RESERVED_WORKSPACE_NAMES);
    for entry in entries.iter().filter(|entry| entry.supports(surface)) {
        registry.register((entry.bind_local)())?;
    }
    Ok(registry)
}

pub fn workspace_tool_schemas(surface: WorkspaceSurface) -> Vec<Value> {
    descriptor_schemas(WORKSPACE_TOOL_DESCRIPTORS, surface)
}

fn descriptor_schemas(
    entries: &[WorkspaceToolDescriptor],
    surface: WorkspaceSurface,
) -> Vec<Value> {
    entries
        .iter()
        .filter(|entry| entry.supports(surface))
        .map(|entry| {
            json!({
                "name": entry.meta.name,
                "description": entry.meta.summary,
                "inputSchema": (entry.meta.input_schema)(),
            })
        })
        .collect()
}
