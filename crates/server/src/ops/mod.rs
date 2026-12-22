//! Static catalog, policy classifiers, validation, and projections for server-side MCP ops.

pub mod catalog;
pub mod policy;
pub mod registry;

#[cfg(test)]
mod tests;

use harness_core::tools::remote_workspace_tools;
use serde_json::Value;

use crate::admin::tools::AdminMcpOptions;
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::MainApprovalMode;

pub use catalog::{
    ADMIN_TOOL_NAMES, INTENTIONAL_AGENT_TOOL_OVERLAPS, MAIN_TOOL_NAMES, SERVER_OPS,
    WORKER_PROXY_PREFIX,
};
pub use policy::{
    AutoModePolicy, OfferCondition, ServerSurface, SurfaceExposure, SurfaceOffers,
    surface_for_policy,
};
pub use registry::{
    OpRegistryError, ServerOpDescriptor, normalize_op_name, validate_catalog, validate_ops,
};

/// Looks up a static server operation by exact canonical name.
pub fn server_op(name: &str) -> Option<&'static ServerOpDescriptor> {
    SERVER_OPS.iter().find(|op| op.name == name)
}

/// Looks up a static server operation exposed on [`ServerSurface::Main`].
pub fn main_op(name: &str) -> Option<&'static ServerOpDescriptor> {
    server_op(name).filter(|op| op.is_main())
}

/// Resolves a trimmed, ASCII case-insensitive server op name, alias, or `worker_*` proxy name
/// to its canonical static name.
pub fn canonical_server_op_name(name: &str) -> Option<&'static str> {
    let lower = normalize_op_name(name);
    SERVER_OPS
        .iter()
        .find(|op| op.matches_normalized(&lower))
        .map(|op| op.name)
        .or_else(|| {
            remote_workspace_tools()
                .find(|spec| spec.proxy_name == lower)
                .map(|spec| spec.proxy_name)
        })
}

/// Every tool name exposed on [`ServerSurface::Main`]: static ops plus `worker_*` proxies.
pub fn main_tool_names() -> impl Iterator<Item = &'static str> {
    MAIN_TOOL_NAMES
        .iter()
        .copied()
        .chain(remote_workspace_tools().map(|spec| spec.proxy_name))
}

/// Exact (case- and whitespace-sensitive) membership test for [`main_tool_names`].
pub fn is_main_tool(name: &str) -> bool {
    main_tool_names().any(|tool| tool == name)
}

/// Returns `true` iff `name` is a Main Agent orchestration operation.
pub fn is_main_orchestration(name: &str) -> bool {
    main_op(name).is_some_and(|op| op.is_main_orchestration)
}

/// Returns `true` iff `name` is admitted on `surface` under `offers`.
pub fn is_tool_admitted(surface: ServerSurface, offers: SurfaceOffers, name: &str) -> bool {
    if surface == ServerSurface::Main
        && remote_workspace_tools().any(|spec| spec.proxy_name == name)
    {
        return true;
    }
    server_op(name).is_some_and(|op| op.is_offered(surface, offers))
}

/// Lists tool names offered on `surface` under `offers` in catalog order, plus `worker_*`
/// proxies on [`ServerSurface::Main`].
pub fn profile_tool_names(surface: ServerSurface, offers: SurfaceOffers) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = SERVER_OPS
        .iter()
        .filter(|op| op.is_offered(surface, offers))
        .map(|op| op.name)
        .collect();
    if surface == ServerSurface::Main {
        names.extend(remote_workspace_tools().map(|spec| spec.proxy_name));
    }
    names
}

/// Builds JSON tool schemas offered on `surface` under `offers` in catalog order, plus
/// `worker_*` proxy schemas on [`ServerSurface::Main`].
pub fn profile_schemas(surface: ServerSurface, offers: SurfaceOffers) -> Vec<Value> {
    let mut schemas: Vec<Value> = SERVER_OPS
        .iter()
        .filter_map(|op| {
            op.exposure(surface)
                .filter(|exp| offers.matches(exp.condition))
                .map(|exp| (exp.schema)())
        })
        .collect();
    if surface == ServerSurface::Main {
        schemas.extend(crate::main_agent::tools::worker_proxy_schemas());
    }
    schemas
}

/// Builds JSON schemas for the base Admin MCP surface (without Telegram bridge tools).
pub fn admin_tool_schemas_with_opts(opts: AdminMcpOptions) -> Vec<Value> {
    profile_schemas(ServerSurface::AdminMcp, SurfaceOffers::admin(opts, false))
}

/// Builds JSON schemas served by `admin-mcp` for either the `main` or standard admin profile.
pub fn admin_mcp_schemas(main_profile: bool, opts: AdminMcpOptions, telegram: bool) -> Vec<Value> {
    if main_profile {
        main_tool_schemas()
    } else {
        profile_schemas(
            ServerSurface::AdminMcp,
            SurfaceOffers::admin(opts, telegram),
        )
    }
}

/// Builds JSON schemas exposed on [`ServerSurface::Main`].
pub fn main_tool_schemas() -> Vec<Value> {
    profile_schemas(ServerSurface::Main, SurfaceOffers::main())
}

/// Returns `true` iff invoking `name` with `arguments` is strictly read-only.
pub fn is_admin_tool_read_only(name: &str, arguments: &Value) -> bool {
    if remote_workspace_tools().any(|spec| spec.proxy_name == name) {
        return crate::admin::tools::admitted_tool_is_read_only(name);
    }
    server_op(name).is_some_and(|op| (op.read_only)(arguments))
}

/// Returns the human approval level required for `name` on `surface`, if exposed there.
pub fn required_approval(surface: ServerSurface, name: &str, args: &Value) -> Option<AdminLevel> {
    server_op(name)
        .filter(|op| op.exposure(surface).is_some())
        .and_then(|op| (op.approval)(surface, args))
}

/// Returns the human approval level required for a Main Agent orchestration operation.
pub fn main_orchestration_required_approval(name: &str, args: &Value) -> Option<AdminLevel> {
    main_op(name)
        .filter(|op| op.is_main_orchestration)
        .and_then(|op| (op.approval)(ServerSurface::Main, args))
}

/// Returns whether `mode` permits invoking `tool_name` with `args` without human approval.
pub fn main_mode_allows(mode: MainApprovalMode, tool_name: &str, args: &Value) -> bool {
    if let Some(op) = main_op(tool_name) {
        match mode {
            MainApprovalMode::Ask => false,
            MainApprovalMode::AutoSafe => (op.auto_safe)(args),
            // Never stricter than `AutoSafe`.
            MainApprovalMode::AutoAll => {
                op.auto_mode == AutoModePolicy::Covered || (op.auto_safe)(args)
            }
            MainApprovalMode::FullAuto => true,
        }
    } else if remote_workspace_tools().any(|spec| spec.proxy_name == tool_name) {
        matches!(mode, MainApprovalMode::AutoAll | MainApprovalMode::FullAuto)
    } else {
        false
    }
}
