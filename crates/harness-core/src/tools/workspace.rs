use std::sync::{Arc, OnceLock};

use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::contract::{
    AccessClass, ApprovalPolicy, BoxCall, CallCtx, Decision, Denied, ExecutionPlane, Gate, Guarded,
    GuardedTool, OutputKind, Registry, RegistryError, Tool, ToolMeta,
};
use super::read::{ReadArgs, run_read};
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

fn schema_for<A: JsonSchema>() -> Value {
    let mut schema = json!(schemars::schema_for!(A));
    let root = schema
        .as_object_mut()
        .expect("workspace Args object schema");
    root.remove("$schema");
    root.remove("title");
    if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
        // MCP has historically advertised omittable, non-null scalar fields.
        for property in properties.values_mut().filter_map(Value::as_object_mut) {
            if let Some(types) = property.get_mut("type").and_then(Value::as_array_mut) {
                types.retain(|ty| ty.as_str() != Some("null"));
                if let [ty] = types.as_slice() {
                    let ty = ty.clone();
                    property.insert("type".into(), ty);
                }
            }
            if property.get("type").and_then(Value::as_str) == Some("integer") {
                property.remove("format");
            }
        }
    }
    schema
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

struct ReadBinding<A> {
    meta: &'static ToolMeta,
    execute: fn(&WorkspaceGuard, A) -> anyhow::Result<String>,
}

impl<A: Send + 'static> Tool<A> for ReadBinding<A> {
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

struct LocalRead;

impl<A> ApprovalPolicy<A, ()> for LocalRead {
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
        Arc::new(ReadBinding { meta, execute }),
        Arc::new(LocalRead),
        Arc::new(LocalReadGate {
            name: meta.name,
            path,
        }),
        *meta,
    )
    .into_entry()
}

macro_rules! workspace_tools {
    ($(
        $variant:ident($args:ty) => {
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
        }
    ),+ $(,)?) => {
        #[derive(Debug, clap::Subcommand)]
        pub enum WorkspaceCommand {
            $(
                #[command(name = $name, about = $about $(, alias = $alias)*)]
                $variant {
                    #[command(flatten)]
                    args: $args,
                },
            )+
        }

        impl WorkspaceCommand {
            pub fn into_request(self) -> Result<WorkspaceRequest, serde_json::Error> {
                match self {
                    $(
                        Self::$variant { args } => {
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
                            SCHEMA.get_or_init(schema_for::<$args>).clone()
                        },
                        output: OutputKind::$output,
                        access: AccessClass::$access,
                    };
                    const SURFACES: &[WorkspaceSurface] = &[$(WorkspaceSurface::$surface),*];
                    const RULE: Option<WorkerRule> = $worker_rule;
                    const PROJECT_REMOTE: bool = $project_remote;
                    const VALIDATE: fn(Value) -> Result<Value, Denied> = |raw| {
                        let args = decode::<$args>($name, raw)?;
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

        pub const CORE_WORKSPACE_TOOLS: &[&str] = &[
            LEGACY_LS, $($name,)+ LEGACY_EDIT, LEGACY_SHELL, LEGACY_SEARCH,
        ];
        pub const HARNESS_TOOL_NAMES: &[&str] = &[
            LEGACY_LS, $($name,)+ LEGACY_EDIT, LEGACY_SHELL, LEGACY_SEARCH, "subagent", "fleet",
        ];
    };
}

const LEGACY_LS: &str = "ls";
const LEGACY_EDIT: &str = "edit";
const LEGACY_SHELL: &str = "shell";
const LEGACY_SEARCH: &str = "search";
const LEGACY_WORKSPACE_TOOLS: &[&str] = &[LEGACY_LS, LEGACY_EDIT, LEGACY_SHELL, LEGACY_SEARCH];
const RESERVED_WORKSPACE_NAMES: &[&str] = &[
    LEGACY_LS,
    LEGACY_EDIT,
    LEGACY_SHELL,
    LEGACY_SEARCH,
    "subagent",
    "fleet",
];

// The acceptance fixture extends the production inventory with one extra row.
macro_rules! workspace_inventory {
    ($($extra:tt)*) => {
        workspace_tools! {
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
            $($extra)*
        }
    };
}

workspace_inventory!();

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

/// Returns the exact canonical public name for either a migrated or legacy workspace tool.
pub fn canonical_workspace_tool_name(name: &str) -> Option<&'static str> {
    workspace_tool_descriptor(name)
        .map(|entry| entry.meta.name)
        .or_else(|| {
            LEGACY_WORKSPACE_TOOLS
                .iter()
                .copied()
                .find(|legacy| *legacy == name)
        })
}

pub(super) fn workspace_tool_group(name: &str) -> Option<ToolGroup> {
    match name {
        LEGACY_LS | LEGACY_SEARCH => Some(ToolGroup::WorkspaceRead),
        LEGACY_EDIT => Some(ToolGroup::WorkspaceWrite),
        LEGACY_SHELL => Some(ToolGroup::Exec),
        _ => workspace_tool_descriptor(name).map(|entry| entry.group),
    }
}

/// Lists canonical names offered by a workspace adapter, including legacy entries.
pub fn workspace_tool_names(surface: WorkspaceSurface) -> impl Iterator<Item = &'static str> {
    CORE_WORKSPACE_TOOLS.iter().copied().filter(move |name| {
        workspace_tool_descriptor(name).is_none_or(|entry| entry.supports(surface))
    })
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
