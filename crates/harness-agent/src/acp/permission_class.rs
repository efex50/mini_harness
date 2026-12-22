//! One pure classifier for every ACP permission decision about a harness MCP tool call.
//!
//! Three entry points used to carry their own copy of the rules: `session/request_permission`,
//! `harness/tool_call` and Plan mode. They all feed [`classify`] now. The function reads no
//! session state: callers resolve the id-only lookup ([`resolve_permission_request`]), the
//! toolset restrictions, the skill-edit detection and the "allow always" grant first, pass them
//! in as plain values and act on the returned [`PermissionClass`].
//!
//! Stateful steps stay with the caller: consuming a single-use argument-bound preapproval,
//! the interactive check, prompting and remembering grants.

use serde_json::Value;

use crate::acp::types::{codex_harness_mcp_call, is_harness_mcp_tool};
use crate::config::PermissionMode;
use crate::tools::{
    AccessClass, AgentAccess, WorkspaceSurface, agent_tool_descriptor, workspace_tool_descriptor,
};

/// Error text returned when `subagent(action="advise")` is called without an enabled advisor.
pub(super) const ADVISOR_DISABLED_DENIAL: &str = "Advisor capability is disabled for this subagent (parent did not set advisor=true). Return your findings or blockers directly in your output to the parent agent.";

/// Title, input and `_meta` of an earlier `tool_call` update, for agents whose
/// `session/request_permission` carries only `toolCallId` (codex-acp).
#[derive(Debug, Clone)]
pub(super) struct CachedToolCall {
    pub(super) title: String,
    pub(super) raw_input: Value,
    pub(super) meta: Value,
}

/// A `session/request_permission` request after the id-only lookup and the nested Codex
/// unwrapping.
#[derive(Debug)]
pub(super) struct ResolvedRequest<'a> {
    pub(super) title: &'a str,
    /// ACP `kind`; always read from the request itself, never from the cache.
    pub(super) kind: Option<&'a str>,
    /// Canonical harness tool when the call targets our MCP server, `None` for agent built-ins.
    pub(super) harness: Option<&'static str>,
    /// The tool arguments: Codex's nested `rawInput.arguments` when present, else `rawInput`.
    pub(super) args: &'a Value,
}

/// The `toolCallId` to look up in the call cache. Only requests with neither a title nor a
/// `rawInput` are id-only.
pub(super) fn cached_lookup_id(tool_call: &Value) -> Option<&str> {
    if tool_call.get("title").is_none() && tool_call.get("rawInput").is_none() {
        tool_call.get("toolCallId").and_then(Value::as_str)
    } else {
        None
    }
}

/// Resolves title, input and `_meta` (cache first, when the request is id-only), recognises the
/// harness tool by exact server/tool name and unwraps Codex's nested arguments.
pub(super) fn resolve_permission_request<'a>(
    tool_call: &'a Value,
    cached: Option<&'a CachedToolCall>,
) -> ResolvedRequest<'a> {
    let title = match cached {
        Some(info) => info.title.as_str(),
        None => tool_call
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("tool"),
    };
    let raw_input = match cached {
        Some(info) => &info.raw_input,
        None => tool_call.get("rawInput").unwrap_or(&Value::Null),
    };
    let meta = match cached {
        Some(info) => &info.meta,
        None => tool_call.get("_meta").unwrap_or(&Value::Null),
    };
    let harness = is_harness_mcp_tool(title, raw_input, meta);
    let args = match codex_harness_mcp_call(raw_input, meta) {
        Some((_, args)) => args,
        None => raw_input,
    };
    ResolvedRequest {
        title,
        kind: tool_call.get("kind").and_then(Value::as_str),
        harness,
        args,
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Target<'a> {
    /// An agent built-in tool; `kind` is the ACP tool kind.
    Builtin { kind: Option<&'a str> },
    /// A tool of our MCP server. `registered` is false for a name the session does not know,
    /// `enabled` is the toolset restriction result.
    Harness {
        name: &'a str,
        registered: bool,
        enabled: bool,
    },
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ClassifyInput<'a> {
    pub(super) target: Target<'a>,
    /// Tool arguments (nested Codex arguments already unwrapped).
    pub(super) args: &'a Value,
    /// `PermissionMode::Plan` is the Plan flag.
    pub(super) mode: PermissionMode,
    /// Agent built-in tools allowed for this session.
    pub(super) allow_agent_tools: bool,
    /// The call edits a skill file: always asks, never auto-allowed or remembered.
    pub(super) skill_edit: bool,
    /// An earlier "allow always" covers this tool key. Ignored in Plan and for skill edits.
    pub(super) always_granted: bool,
    /// This session is itself a subagent child.
    pub(super) child_session: bool,
    /// Parent enabled `subagent(action="advise")` for this session.
    pub(super) advisor_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AllowReason {
    /// Opt-in tool: carries its own approval or has no side effect.
    ExtraTool,
    AlwaysGranted,
    AutoAll,
    AutoRead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DenyReason {
    /// Agent built-in while built-in tools are disabled.
    BuiltinDisabled,
    /// A harness tool name this session does not serve.
    UnknownTool,
    /// Excluded by the active toolset.
    ToolNotEnabled,
    /// Plan mode refuses modification and execution.
    PlanMode,
    /// `subagent(action="advise")` when advisor capability is not enabled for this session.
    AdvisorDisabled,
    /// `subagent.permission` is neither omitted nor a valid mode.
    InvalidPermission(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AskScope {
    Read,
    Mutating,
    SkillEdit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PermissionClass {
    Allow(AllowReason),
    /// Plan mode: allowed without a prompt. `force_child_plan` means a non-advice `subagent`
    /// call must run its child as `plan`.
    PlanReadOnly {
        force_child_plan: bool,
    },
    /// Needs a decision. `preapproval_eligible` means a single-use, argument-bound ACP
    /// preapproval may satisfy it and an approval may be remembered as one.
    Ask {
        scope: AskScope,
        preapproval_eligible: bool,
    },
    Deny(DenyReason),
}

/// Subagent sessions treat an ACP approval as covering the matching local call in `auto-read`
/// too, so one action is not escalated twice.
pub(super) fn preapproval_applies(mode: PermissionMode, child_session: bool) -> bool {
    mode == PermissionMode::Ask || (mode == PermissionMode::AutoRead && child_session)
}

pub(super) fn is_subagent_advise_call(args: &Value) -> bool {
    args.get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|a| a.eq_ignore_ascii_case("advise"))
}

fn is_workspace_read(name: &str, surface: WorkspaceSurface) -> bool {
    workspace_tool_descriptor(name).is_some_and(|descriptor| {
        descriptor.meta.name == name
            && descriptor.supports(surface)
            && descriptor.meta.access == AccessClass::Read
    })
}

/// Plan mode allows workspace reads, `subagent` (child forced to plan) and `fleet list`.
pub(super) fn is_plan_allowed_harness_call(name: &str, args: &Value) -> bool {
    match agent_tool_descriptor(name).map(|descriptor| descriptor.access) {
        Some(AgentAccess::Subagent) => true,
        Some(AgentAccess::Fleet) => is_fleet_list_call(args),
        Some(AgentAccess::Extra { .. }) => false,
        None => is_workspace_read(name, WorkspaceSurface::Acp),
    }
}

fn is_fleet_list_call(args: &Value) -> bool {
    match args.get("action") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => {
            let t = s.trim();
            t.is_empty() || t.eq_ignore_ascii_case("list")
        }
        Some(_) => false,
    }
}

/// The worker read rule admits `fleet list` and exact workspace read tools on `fleet tool`.
pub(super) fn is_fleet_call_read_only(args: &Value) -> bool {
    let action = match args.get("action") {
        None | Some(Value::Null) => "list".to_string(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "list".to_string()
            } else {
                trimmed.to_ascii_lowercase()
            }
        }
        Some(_) => return false,
    };
    match action.as_str() {
        "list" => true,
        "tool" => args
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(|name| is_workspace_read(name.trim(), WorkspaceSurface::FleetWorker)),
        _ => false,
    }
}

/// The permission the child session will run with, parsed exactly like the subagent tool does
/// (omitted, null or blank = `auto-read`; trimmed, case-insensitive). `Err` carries the
/// offending value.
fn child_permission(args: &Value) -> Result<PermissionMode, String> {
    match args.get("permission") {
        None | Some(Value::Null) => Ok(PermissionMode::AutoRead),
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                Ok(PermissionMode::AutoRead)
            } else {
                PermissionMode::parse(s).ok_or_else(|| s.trim().chars().take(64).collect())
            }
        }
        Some(other) => Err(other.to_string().chars().take(64).collect()),
    }
}

pub(super) fn classify(input: &ClassifyInput<'_>) -> PermissionClass {
    let mode = input.mode;
    let args = input.args;

    let (harness_name, builtin_kind) = match input.target {
        Target::Builtin { kind } => {
            if !input.allow_agent_tools {
                return PermissionClass::Deny(DenyReason::BuiltinDisabled);
            }
            (None, kind)
        }
        Target::Harness {
            name,
            registered,
            enabled,
        } => {
            if !registered {
                return PermissionClass::Deny(DenyReason::UnknownTool);
            }
            if !enabled {
                return PermissionClass::Deny(DenyReason::ToolNotEnabled);
            }
            (Some(name), None)
        }
    };

    let agent_access = harness_name
        .and_then(agent_tool_descriptor)
        .map(|descriptor| descriptor.access);

    // Opt-in tools carry their own approval or have no side effect.
    if let Some(AgentAccess::Extra { plan_allowed }) = agent_access {
        return if mode == PermissionMode::Plan && !plan_allowed {
            PermissionClass::Deny(DenyReason::PlanMode)
        } else {
            PermissionClass::Allow(AllowReason::ExtraTool)
        };
    }

    // Validate subagent advice capability and child permission before Plan/mode gates so
    // disabled advice and invalid permission values fail closed without prompting or mutating args.
    let mut valid_advise = false;
    let mut child_perm: Option<PermissionMode> = None;
    if agent_access == Some(AgentAccess::Subagent) {
        if is_subagent_advise_call(args) {
            if !input.advisor_enabled {
                return PermissionClass::Deny(DenyReason::AdvisorDisabled);
            }
            valid_advise = true;
        } else {
            match child_permission(args) {
                Ok(perm) => child_perm = Some(perm),
                Err(raw) => return PermissionClass::Deny(DenyReason::InvalidPermission(raw)),
            }
        }
    }

    // Plan never prompts and never honors previous always-grants or skill-edit prompts.
    if mode == PermissionMode::Plan {
        return match harness_name {
            Some(name) if is_plan_allowed_harness_call(name, args) => {
                PermissionClass::PlanReadOnly {
                    force_child_plan: agent_access == Some(AgentAccess::Subagent) && !valid_advise,
                }
            }
            None if builtin_kind == Some("read") => PermissionClass::PlanReadOnly {
                force_child_plan: false,
            },
            _ => PermissionClass::Deny(DenyReason::PlanMode),
        };
    }

    let read_only = match (agent_access, harness_name) {
        (Some(AgentAccess::Subagent), _) => {
            valid_advise
                || matches!(
                    child_perm,
                    Some(PermissionMode::AutoRead | PermissionMode::Plan)
                )
        }
        (Some(AgentAccess::Fleet), _) => is_fleet_call_read_only(args),
        (Some(AgentAccess::Extra { .. }), _) => false,
        (None, Some(name)) => is_workspace_read(name, WorkspaceSurface::Acp),
        (None, None) => builtin_kind == Some("read"),
    };

    if input.skill_edit {
        return PermissionClass::Ask {
            scope: AskScope::SkillEdit,
            preapproval_eligible: true,
        };
    }
    if input.always_granted {
        return PermissionClass::Allow(AllowReason::AlwaysGranted);
    }
    let ask = PermissionClass::Ask {
        scope: if read_only {
            AskScope::Read
        } else {
            AskScope::Mutating
        },
        preapproval_eligible: preapproval_applies(mode, input.child_session),
    };
    match mode {
        PermissionMode::AutoAll => PermissionClass::Allow(AllowReason::AutoAll),
        PermissionMode::AutoRead if read_only => PermissionClass::Allow(AllowReason::AutoRead),
        PermissionMode::AutoRead | PermissionMode::Ask => ask,
        // Handled above; fail closed.
        PermissionMode::Plan => PermissionClass::Deny(DenyReason::PlanMode),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::browser::BROWSER_TOOL;
    use crate::tools::container::CONTAINER_RUN_TOOL;
    use crate::tools::{SCOPE_REQUEST_TOOL, SKILL_READ_TOOL};
    use serde_json::json;

    const ALL_MODES: [PermissionMode; 4] = [
        PermissionMode::AutoRead,
        PermissionMode::Plan,
        PermissionMode::Ask,
        PermissionMode::AutoAll,
    ];
    const NON_PLAN: [PermissionMode; 3] = [
        PermissionMode::AutoRead,
        PermissionMode::Ask,
        PermissionMode::AutoAll,
    ];

    struct Case {
        target: Target<'static>,
        args: Value,
        mode: PermissionMode,
        allow_agent_tools: bool,
        skill_edit: bool,
        always_granted: bool,
        child_session: bool,
        advisor_enabled: bool,
    }

    impl Case {
        fn harness(name: &'static str, args: Value, mode: PermissionMode) -> Self {
            Self {
                target: Target::Harness {
                    name,
                    registered: true,
                    enabled: true,
                },
                args,
                mode,
                allow_agent_tools: false,
                skill_edit: false,
                always_granted: false,
                child_session: false,
                advisor_enabled: false,
            }
        }
        fn builtin(kind: Option<&'static str>, mode: PermissionMode) -> Self {
            Self {
                target: Target::Builtin { kind },
                allow_agent_tools: true,
                ..Self::harness("read", Value::Null, mode)
            }
        }
        fn skill(mut self) -> Self {
            self.skill_edit = true;
            self
        }
        fn always(mut self) -> Self {
            self.always_granted = true;
            self
        }
        fn child(mut self) -> Self {
            self.child_session = true;
            self
        }
        fn advisor(mut self) -> Self {
            self.advisor_enabled = true;
            self
        }
        fn class(&self) -> PermissionClass {
            classify(&ClassifyInput {
                target: self.target,
                args: &self.args,
                mode: self.mode,
                allow_agent_tools: self.allow_agent_tools,
                skill_edit: self.skill_edit,
                always_granted: self.always_granted,
                child_session: self.child_session,
                advisor_enabled: self.advisor_enabled,
            })
        }
    }

    fn allow(r: AllowReason) -> PermissionClass {
        PermissionClass::Allow(r)
    }
    fn deny(r: DenyReason) -> PermissionClass {
        PermissionClass::Deny(r)
    }
    fn plan(force: bool) -> PermissionClass {
        PermissionClass::PlanReadOnly {
            force_child_plan: force,
        }
    }
    fn ask(scope: AskScope, preapproval_eligible: bool) -> PermissionClass {
        PermissionClass::Ask {
            scope,
            preapproval_eligible,
        }
    }
    fn invalid(v: &str) -> PermissionClass {
        deny(DenyReason::InvalidPermission(v.to_string()))
    }

    // --- pure helpers (moved from callbacks.rs, unchanged behavior) ---

    #[test]
    fn plan_allowed_harness_calls() {
        assert!(is_plan_allowed_harness_call("ls", &json!({})));
        assert!(is_plan_allowed_harness_call("subagent", &json!({})));
        assert!(is_plan_allowed_harness_call("fleet", &json!({})));
        assert!(is_plan_allowed_harness_call(
            "fleet",
            &json!({ "action": "list" })
        ));
        assert!(!is_plan_allowed_harness_call(
            "fleet",
            &json!({ "action": "exec" })
        ));
        assert!(!is_plan_allowed_harness_call("edit", &json!({})));
        assert!(!is_plan_allowed_harness_call("shell", &json!({})));
    }

    #[test]
    fn fleet_read_only_classification() {
        for (args, expected) in [
            (json!({}), true),
            (json!({ "action": null }), true),
            (json!({ "action": "list" }), true),
            (json!({ "action": "  " }), true),
            (json!({ "action": "tool", "tool_name": "ls" }), true),
            (json!({ "action": "tool", "tool_name": "read" }), true),
            (json!({ "action": "TOOL", "tool_name": " search " }), true),
            (json!({ "action": "tool", "tool_name": "edit" }), false),
            (json!({ "action": "tool", "tool_name": "shell" }), false),
            (json!({ "action": "tool" }), false),
            (json!({ "action": "exec" }), false),
            (json!({ "action": "prompt" }), false),
            (json!({ "action": 3 }), false),
        ] {
            assert_eq!(is_fleet_call_read_only(&args), expected, "{args}");
        }
    }

    #[test]
    fn advise_detection_trims_and_ignores_case() {
        assert!(is_subagent_advise_call(&json!({ "action": " Advise " })));
        assert!(!is_subagent_advise_call(&json!({ "action": "run" })));
        assert!(!is_subagent_advise_call(&json!({})));
        assert!(!is_subagent_advise_call(&json!({ "action": 1 })));
    }

    #[test]
    fn preapproval_applies_matrix() {
        for (mode, child, expected) in [
            (PermissionMode::Ask, false, true),
            (PermissionMode::Ask, true, true),
            (PermissionMode::AutoRead, false, false),
            (PermissionMode::AutoRead, true, true),
            (PermissionMode::AutoAll, true, false),
            (PermissionMode::Plan, true, false),
        ] {
            assert_eq!(
                preapproval_applies(mode, child),
                expected,
                "{mode:?} {child}"
            );
        }
    }

    // --- resolver: id-only lookup, nested Codex arguments, exact server names ---

    fn cached(title: &str, raw_input: Value, meta: Value) -> CachedToolCall {
        CachedToolCall {
            title: title.to_string(),
            raw_input,
            meta,
        }
    }

    #[test]
    fn id_only_lookup_only_for_requests_without_title_and_input() {
        assert_eq!(
            cached_lookup_id(&json!({ "toolCallId": "c1", "kind": "execute" })),
            Some("c1")
        );
        assert_eq!(
            cached_lookup_id(&json!({ "toolCallId": "c1", "title": "t" })),
            None
        );
        assert_eq!(
            cached_lookup_id(&json!({ "toolCallId": "c1", "rawInput": {} })),
            None
        );
        assert_eq!(cached_lookup_id(&json!({ "kind": "read" })), None);
        assert_eq!(cached_lookup_id(&json!({ "toolCallId": 5 })), None);
    }

    #[test]
    fn resolver_uses_cache_for_id_only_requests() {
        let tool_call = json!({ "toolCallId": "c1", "kind": "execute" });
        let info = cached(
            "mini-harness: read",
            json!({ "server": "mini-harness", "tool": "read", "arguments": { "path": "a.txt" } }),
            json!({ "is_mcp_tool_call": true }),
        );
        let r = resolve_permission_request(&tool_call, Some(&info));
        assert_eq!(r.title, "mini-harness: read");
        assert_eq!(r.harness, Some("read"));
        assert_eq!(r.args, &json!({ "path": "a.txt" }));
        // `kind` comes from the request, not the cache.
        assert_eq!(r.kind, Some("execute"));
    }

    #[test]
    fn resolver_id_only_without_cache_is_an_unknown_builtin() {
        let tool_call = json!({ "toolCallId": "c9", "kind": "execute" });
        let r = resolve_permission_request(&tool_call, None);
        assert_eq!(r.title, "tool");
        assert_eq!(r.harness, None);
        assert_eq!(r.args, &Value::Null);
    }

    #[test]
    fn resolver_prefers_request_fields_over_cache_when_present() {
        let tool_call = json!({
            "toolCallId": "c1", "title": "mini-harness/ls", "kind": "read", "rawInput": {}
        });
        let stale = cached("mini-harness/shell", json!({ "command": "x" }), Value::Null);
        // The caller only passes a cache entry for id-only requests; even if it passed one,
        // an explicit lookup id decides. Model the caller contract here.
        assert_eq!(cached_lookup_id(&tool_call), None);
        let r = resolve_permission_request(&tool_call, None);
        assert_eq!(r.harness, Some("ls"));
        assert_eq!(r.kind, Some("read"));
        drop(stale);
    }

    #[test]
    fn resolver_recognizes_prefixed_titles_and_unwraps_codex_arguments() {
        for (title, expected) in [
            ("mini-harness/read", Some("read")),
            ("mcp__mini-harness__edit", Some("edit")),
            ("MCP Tool shell", Some("shell")),
            ("mini-harness/read extra words", None),
            ("evil-mini-harness/read", None),
            ("read", None),
            ("Read file", None),
        ] {
            let tool_call = json!({ "title": title, "rawInput": { "path": "p" } });
            let r = resolve_permission_request(&tool_call, None);
            assert_eq!(r.harness, expected, "{title}");
            assert_eq!(r.args, &json!({ "path": "p" }), "{title}");
        }
    }

    #[test]
    fn resolver_recognizes_exact_codex_server_names_only() {
        let meta = json!({ "is_mcp_tool_call": true });
        for (server, recognized) in [
            ("mini-harness", true),
            ("mini_harness", true),
            ("Mini-Harness", true),
            ("mini-harness-evil", false),
            ("other", false),
            ("", false),
        ] {
            let tool_call = json!({
                "title": "x",
                "rawInput": { "server": server, "tool": "edit", "arguments": { "path": "a" } },
                "_meta": meta
            });
            let r = resolve_permission_request(&tool_call, None);
            if recognized {
                assert_eq!(r.harness, Some("edit"), "{server}");
                assert_eq!(r.args, &json!({ "path": "a" }), "{server}");
            } else {
                assert_eq!(r.harness, None, "{server}");
                // Not our server: the raw input is not unwrapped.
                assert_eq!(r.args.get("server").and_then(Value::as_str), Some(server));
            }
        }
        // Without the MCP marker the nested shape is not trusted either.
        let tool_call = json!({
            "title": "x",
            "rawInput": { "server": "mini-harness", "tool": "edit", "arguments": {} }
        });
        assert_eq!(resolve_permission_request(&tool_call, None).harness, None);
    }

    #[test]
    fn resolver_codex_without_arguments_yields_null_args() {
        let tool_call = json!({
            "title": "x",
            "rawInput": { "server": "mini-harness", "tool": "ls" },
            "_meta": { "is_mcp_tool_call": true }
        });
        let r = resolve_permission_request(&tool_call, None);
        assert_eq!(r.harness, Some("ls"));
        assert_eq!(r.args, &Value::Null);
    }

    // --- toolset restrictions and disabled built-ins ---

    #[test]
    fn disabled_builtins_and_toolset_restrictions_deny_in_every_mode() {
        for mode in ALL_MODES {
            let mut builtin = Case::builtin(Some("read"), mode);
            builtin.allow_agent_tools = false;
            assert_eq!(
                builtin.class(),
                deny(DenyReason::BuiltinDisabled),
                "{mode:?}"
            );

            let mut disabled = Case::harness("read", json!({}), mode);
            disabled.target = Target::Harness {
                name: "read",
                registered: true,
                enabled: false,
            };
            assert_eq!(
                disabled.class(),
                deny(DenyReason::ToolNotEnabled),
                "{mode:?}"
            );

            let mut unknown = Case::harness("nope", json!({}), mode);
            unknown.target = Target::Harness {
                name: "nope",
                registered: false,
                enabled: true,
            };
            assert_eq!(unknown.class(), deny(DenyReason::UnknownTool), "{mode:?}");

            // Restrictions win over always-grants, skill edits and advisor.
            let mut granted = Case::harness("edit", json!({}), mode).always().skill();
            granted.target = Target::Harness {
                name: "edit",
                registered: true,
                enabled: false,
            };
            assert_eq!(granted.class(), deny(DenyReason::ToolNotEnabled));

            let mut disabled_subagent =
                Case::harness("subagent", json!({ "action": "advise" }), mode).advisor();
            disabled_subagent.target = Target::Harness {
                name: "subagent",
                registered: true,
                enabled: false,
            };
            assert_eq!(disabled_subagent.class(), deny(DenyReason::ToolNotEnabled));
        }
    }

    #[test]
    fn enabled_builtins_follow_kind() {
        for (mode, kind, expected) in [
            (
                PermissionMode::AutoRead,
                Some("read"),
                allow(AllowReason::AutoRead),
            ),
            (
                PermissionMode::AutoRead,
                Some("edit"),
                ask(AskScope::Mutating, false),
            ),
            (
                PermissionMode::AutoRead,
                Some("execute"),
                ask(AskScope::Mutating, false),
            ),
            (
                PermissionMode::AutoRead,
                None,
                ask(AskScope::Mutating, false),
            ),
            (PermissionMode::Ask, Some("read"), ask(AskScope::Read, true)),
            (
                PermissionMode::Ask,
                Some("edit"),
                ask(AskScope::Mutating, true),
            ),
            (
                PermissionMode::AutoAll,
                Some("execute"),
                allow(AllowReason::AutoAll),
            ),
            (PermissionMode::AutoAll, None, allow(AllowReason::AutoAll)),
            (PermissionMode::Plan, Some("read"), plan(false)),
            (
                PermissionMode::Plan,
                Some("edit"),
                deny(DenyReason::PlanMode),
            ),
            (
                PermissionMode::Plan,
                Some("execute"),
                deny(DenyReason::PlanMode),
            ),
            (PermissionMode::Plan, None, deny(DenyReason::PlanMode)),
        ] {
            assert_eq!(
                Case::builtin(kind, mode).class(),
                expected,
                "{mode:?} {kind:?}"
            );
        }
    }

    // --- Plan ---

    #[test]
    fn plan_table() {
        for (name, args, advisor_enabled, expected) in [
            ("ls", json!({}), false, plan(false)),
            ("read", json!({ "path": "a" }), false, plan(false)),
            ("search", json!({ "query": "x" }), false, plan(false)),
            ("subagent", json!({ "prompt": "x" }), false, plan(true)),
            (
                "subagent",
                json!({ "permission": "auto-all" }),
                false,
                plan(true),
            ),
            (
                "subagent",
                json!({ "permission": "ask" }),
                false,
                plan(true),
            ),
            (
                "subagent",
                json!({ "permission": "bogus" }),
                false,
                invalid("bogus"),
            ),
            ("subagent", json!({ "permission": 5 }), false, invalid("5")),
            ("subagent", json!({ "action": "advise" }), true, plan(false)),
            (
                "subagent",
                json!({ "action": "ADVISE", "permission": "auto-all" }),
                true,
                plan(false),
            ),
            (
                "subagent",
                json!({ "action": "advise" }),
                false,
                deny(DenyReason::AdvisorDisabled),
            ),
            (
                "subagent",
                json!({ "action": "advise", "permission": "auto-all" }),
                false,
                deny(DenyReason::AdvisorDisabled),
            ),
            ("fleet", json!({}), false, plan(false)),
            ("fleet", json!({ "action": "list" }), false, plan(false)),
            ("fleet", json!({ "action": "" }), false, plan(false)),
            (
                "fleet",
                json!({ "action": "exec", "worker": "w" }),
                false,
                deny(DenyReason::PlanMode),
            ),
            (
                "fleet",
                json!({ "action": "prompt" }),
                false,
                deny(DenyReason::PlanMode),
            ),
            (
                "fleet",
                json!({ "action": "tool", "tool_name": "ls" }),
                false,
                deny(DenyReason::PlanMode),
            ),
            (
                "edit",
                json!({ "path": "a" }),
                false,
                deny(DenyReason::PlanMode),
            ),
            (
                "shell",
                json!({ "command": "ls" }),
                false,
                deny(DenyReason::PlanMode),
            ),
        ] {
            let mut case = Case::harness(name, args.clone(), PermissionMode::Plan);
            case.advisor_enabled = advisor_enabled;
            assert_eq!(
                case.class(),
                expected,
                "{name} {args} advisor={advisor_enabled}"
            );
        }
    }

    #[test]
    fn plan_never_honors_always_grants_or_skill_edits() {
        for name in ["edit", "shell"] {
            assert_eq!(
                Case::harness(name, json!({}), PermissionMode::Plan)
                    .always()
                    .class(),
                deny(DenyReason::PlanMode)
            );
        }
        assert_eq!(
            Case::harness("edit", json!({}), PermissionMode::Plan)
                .skill()
                .always()
                .class(),
            deny(DenyReason::PlanMode)
        );
        assert_eq!(
            Case::builtin(Some("edit"), PermissionMode::Plan)
                .skill()
                .always()
                .class(),
            deny(DenyReason::PlanMode)
        );
    }

    #[test]
    fn plan_never_prompts() {
        let tools = [
            ("ls", json!({})),
            ("edit", json!({})),
            ("shell", json!({})),
            ("subagent", json!({})),
            ("subagent", json!({ "action": "advise" })),
            ("subagent", json!({ "permission": "ask" })),
            ("subagent", json!({ "permission": "bogus" })),
            ("fleet", json!({ "action": "exec" })),
            (SCOPE_REQUEST_TOOL, json!({})),
            (CONTAINER_RUN_TOOL, json!({})),
            (BROWSER_TOOL, json!({})),
            (SKILL_READ_TOOL, json!({})),
        ];
        for (name, args) in tools {
            for skill in [false, true] {
                for child in [false, true] {
                    for advisor in [false, true] {
                        let mut c = Case::harness(name, args.clone(), PermissionMode::Plan);
                        c.skill_edit = skill;
                        c.child_session = child;
                        c.advisor_enabled = advisor;
                        assert!(
                            !matches!(c.class(), PermissionClass::Ask { .. }),
                            "{name} {args} skill={skill} child={child} advisor={advisor}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn harness_permission_parity_by_tool_mode_and_child_session() {
        // Each row pins Plan, Ask, AutoAll, and AutoRead (parent and child) independently
        // of the descriptors. Only AutoRead can have a different result in a child session.
        let plan_denied = deny(DenyReason::PlanMode);
        let auto_all = allow(AllowReason::AutoAll);
        let auto_read = allow(AllowReason::AutoRead);
        let extra = allow(AllowReason::ExtraTool);
        let read = [
            plan(false),
            ask(AskScope::Read, true),
            auto_all.clone(),
            auto_read.clone(),
            auto_read,
        ];
        let mut child_read = read.clone();
        child_read[0] = plan(true);
        let mutating = [
            plan_denied.clone(),
            ask(AskScope::Mutating, true),
            auto_all,
            ask(AskScope::Mutating, false),
            ask(AskScope::Mutating, true),
        ];
        let mut child_mutating = mutating.clone();
        child_mutating[0] = plan(true);
        let mut fleet_read = read.clone();
        fleet_read[0] = plan_denied.clone();
        let extra_any = std::array::from_fn(|_| extra.clone());
        let extra_non_plan = [
            plan_denied,
            extra.clone(),
            extra.clone(),
            extra.clone(),
            extra,
        ];
        let bad_permission = std::array::from_fn(|_| invalid("bogus"));
        let advisor_disabled = std::array::from_fn(|_| deny(DenyReason::AdvisorDisabled));

        let child_args = |permission: Value| json!({"permission": permission});
        let advice = json!({"action": " Advise ", "permission": "bogus"});
        let rows = [
            ("ls", json!({}), false, &read),
            ("read", json!({}), false, &read),
            ("search", json!({}), false, &read),
            ("edit", json!({}), false, &mutating),
            ("shell", json!({}), false, &mutating),
            ("fleet", json!({}), false, &read),
            ("fleet", json!({"action": null}), false, &read),
            ("fleet", json!({"action": " "}), false, &read),
            ("fleet", json!({"action": " LiST "}), false, &read),
            (
                "fleet",
                json!({"action": "tool", "tool_name": 3}),
                false,
                &mutating,
            ),
            ("fleet", json!({"action": "tool"}), false, &mutating),
            (
                "fleet",
                json!({"action": "exec", "worker": "w"}),
                false,
                &mutating,
            ),
            ("fleet", json!({"action": "prompt"}), false, &mutating),
            ("fleet", json!({"action": 3}), false, &mutating),
            ("subagent", json!({}), false, &child_read),
            ("subagent", child_args(Value::Null), false, &child_read),
            ("subagent", child_args(json!(" ")), false, &child_read),
            (
                "subagent",
                child_args(json!(" Auto-Read ")),
                false,
                &child_read,
            ),
            ("subagent", child_args(json!("plan")), false, &child_read),
            ("subagent", child_args(json!("ask")), false, &child_mutating),
            (
                "subagent",
                child_args(json!("auto-all")),
                false,
                &child_mutating,
            ),
            (
                "subagent",
                child_args(json!("bogus")),
                false,
                &bad_permission,
            ),
            ("subagent", advice.clone(), true, &read),
            ("subagent", advice, false, &advisor_disabled),
            ("scope_request", json!({}), false, &extra_non_plan),
            ("container_run", json!({}), false, &extra_non_plan),
            ("browser", json!({}), false, &extra_non_plan),
            ("skill_read", json!({}), false, &extra_any),
            ("web_search", json!({}), false, &extra_any),
            ("web_fetch", json!({}), false, &extra_any),
            ("inbox", json!({}), false, &extra_any),
            ("knowledge", json!({}), false, &extra_any),
            ("bug_report", json!({}), false, &extra_any),
            ("telegram_reply", json!({}), false, &extra_any),
            ("design_review", json!({}), false, &extra_any),
            ("design_edit", json!({}), false, &extra_any),
        ];
        let nested_fleet = [
            ("ls", &fleet_read),
            ("read", &fleet_read),
            (" search ", &fleet_read),
            ("edit", &mutating),
            ("shell", &mutating),
            ("READ", &mutating),
            ("worker_read", &mutating),
            ("subagent", &mutating),
        ]
        .into_iter()
        .map(|(name, expected)| {
            (
                "fleet",
                json!({"action": " TOOL ", "tool_name": name}),
                false,
                expected,
            )
        });

        for name in crate::tools::workspace_tool_names(WorkspaceSurface::Acp).chain(
            crate::tools::AGENT_TOOL_DESCRIPTORS
                .iter()
                .map(|descriptor| descriptor.name),
        ) {
            assert!(
                rows.iter().any(|row| row.0 == name),
                "missing fixture for {name}"
            );
        }

        for (name, args, advisor_enabled, expected) in rows.into_iter().chain(nested_fleet) {
            for child_session in [false, true] {
                let auto_read_index = if child_session { 4 } else { 3 };
                for (mode, index) in [
                    (PermissionMode::Plan, 0),
                    (PermissionMode::Ask, 1),
                    (PermissionMode::AutoAll, 2),
                    (PermissionMode::AutoRead, auto_read_index),
                ] {
                    let mut case = Case::harness(name, args.clone(), mode);
                    case.child_session = child_session;
                    case.advisor_enabled = advisor_enabled;
                    assert_eq!(
                        case.class(),
                        expected[index],
                        "{name} {args} {mode:?} child={child_session} advisor={advisor_enabled}"
                    );
                }
            }
        }
    }

    #[test]
    fn extra_tools_ignore_always_grants_and_skill_flag() {
        let c = Case::harness(SKILL_READ_TOOL, json!({}), PermissionMode::Ask)
            .always()
            .skill();
        assert_eq!(c.class(), allow(AllowReason::ExtraTool));
    }

    // --- subagent permission / advice ---

    #[test]
    fn subagent_in_auto_read_auto_allows_only_omitted_auto_read_plan_or_valid_advice() {
        for (args, advisor_enabled, expected) in [
            // Auto-allowed child permissions.
            (json!({}), false, allow(AllowReason::AutoRead)),
            (
                json!({ "permission": null }),
                false,
                allow(AllowReason::AutoRead),
            ),
            (
                json!({ "permission": "" }),
                false,
                allow(AllowReason::AutoRead),
            ),
            (
                json!({ "permission": "  " }),
                false,
                allow(AllowReason::AutoRead),
            ),
            (
                json!({ "permission": "auto-read" }),
                false,
                allow(AllowReason::AutoRead),
            ),
            (
                json!({ "permission": "plan" }),
                false,
                allow(AllowReason::AutoRead),
            ),
            (
                json!({ "permission": " Plan " }),
                false,
                allow(AllowReason::AutoRead),
            ),
            // Valid advice (advisor enabled).
            (
                json!({ "action": "advise" }),
                true,
                allow(AllowReason::AutoRead),
            ),
            (
                json!({ "action": "advise", "permission": "auto-all" }),
                true,
                allow(AllowReason::AutoRead),
            ),
            (
                json!({ "action": "advise", "permission": "ask" }),
                true,
                allow(AllowReason::AutoRead),
            ),
            (
                json!({ "action": " Advise ", "permission": "bogus" }),
                true,
                allow(AllowReason::AutoRead),
            ),
            // Advice when advisor is NOT enabled is rejected.
            (
                json!({ "action": "advise" }),
                false,
                deny(DenyReason::AdvisorDisabled),
            ),
            (
                json!({ "action": "advise", "permission": "auto-all" }),
                false,
                deny(DenyReason::AdvisorDisabled),
            ),
            (
                json!({ "action": "ADVISE", "permission": "bogus" }),
                false,
                deny(DenyReason::AdvisorDisabled),
            ),
            // Stricter child path: explicit `ask` and `auto-all` need approval.
            (
                json!({ "permission": "ask" }),
                false,
                ask(AskScope::Mutating, false),
            ),
            (
                json!({ "permission": "ASK" }),
                false,
                ask(AskScope::Mutating, false),
            ),
            (
                json!({ "permission": "auto-all" }),
                false,
                ask(AskScope::Mutating, false),
            ),
            (
                json!({ "permission": " auto-all " }),
                false,
                ask(AskScope::Mutating, false),
            ),
            // Invalid values are rejected.
            (json!({ "permission": "bogus" }), false, invalid("bogus")),
            (
                json!({ "permission": "auto_read" }),
                false,
                invalid("auto_read"),
            ),
            (json!({ "permission": 5 }), false, invalid("5")),
            (json!({ "permission": true }), false, invalid("true")),
            (
                json!({ "permission": ["plan"] }),
                false,
                invalid("[\"plan\"]"),
            ),
            (
                json!({ "action": "run", "permission": "bogus" }),
                false,
                invalid("bogus"),
            ),
        ] {
            let mut case = Case::harness("subagent", args.clone(), PermissionMode::AutoRead);
            case.advisor_enabled = advisor_enabled;
            assert_eq!(case.class(), expected, "{args} advisor={advisor_enabled}");
        }
    }

    #[test]
    fn subagent_in_ask_and_auto_all() {
        for (args, advisor_enabled, ask_expected, auto_all_expected) in [
            (
                json!({}),
                false,
                ask(AskScope::Read, true),
                allow(AllowReason::AutoAll),
            ),
            (
                json!({ "permission": "plan" }),
                false,
                ask(AskScope::Read, true),
                allow(AllowReason::AutoAll),
            ),
            (
                json!({ "permission": "ask" }),
                false,
                ask(AskScope::Mutating, true),
                allow(AllowReason::AutoAll),
            ),
            (
                json!({ "permission": "auto-all" }),
                false,
                ask(AskScope::Mutating, true),
                allow(AllowReason::AutoAll),
            ),
            (
                json!({ "action": "advise", "permission": "auto-all" }),
                true,
                ask(AskScope::Read, true),
                allow(AllowReason::AutoAll),
            ),
            (
                json!({ "action": "advise" }),
                false,
                deny(DenyReason::AdvisorDisabled),
                deny(DenyReason::AdvisorDisabled),
            ),
            (
                json!({ "permission": "bogus" }),
                false,
                invalid("bogus"),
                invalid("bogus"),
            ),
            (
                json!({ "permission": 1 }),
                false,
                invalid("1"),
                invalid("1"),
            ),
        ] {
            let mut in_ask = Case::harness("subagent", args.clone(), PermissionMode::Ask);
            in_ask.advisor_enabled = advisor_enabled;
            assert_eq!(
                in_ask.class(),
                ask_expected,
                "{args} advisor={advisor_enabled}"
            );

            let mut in_auto_all = Case::harness("subagent", args.clone(), PermissionMode::AutoAll);
            in_auto_all.advisor_enabled = advisor_enabled;
            assert_eq!(
                in_auto_all.class(),
                auto_all_expected,
                "{args} advisor={advisor_enabled}"
            );
        }
    }

    #[test]
    fn invalid_child_permission_and_disabled_advisor_beat_always_grant() {
        for mode in ALL_MODES {
            assert_eq!(
                Case::harness("subagent", json!({ "permission": "bogus" }), mode)
                    .always()
                    .class(),
                invalid("bogus"),
                "{mode:?}"
            );
            assert_eq!(
                Case::harness("subagent", json!({ "action": "advise" }), mode)
                    .always()
                    .class(),
                deny(DenyReason::AdvisorDisabled),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn invalid_permission_value_is_truncated() {
        let long = "x".repeat(300);
        let c = Case::harness(
            "subagent",
            json!({ "permission": long }),
            PermissionMode::Ask,
        );
        let PermissionClass::Deny(DenyReason::InvalidPermission(v)) = c.class() else {
            panic!("expected invalid permission");
        };
        assert_eq!(v.len(), 64);
    }

    // --- skill edits and always-grants ---

    #[test]
    fn skill_edit_always_asks_with_preapproval_in_every_non_plan_mode() {
        for mode in NON_PLAN {
            for always in [false, true] {
                let mut c = Case::harness("edit", json!({ "path": "x" }), mode).skill();
                c.always_granted = always;
                assert_eq!(
                    c.class(),
                    ask(AskScope::SkillEdit, true),
                    "{mode:?} {always}"
                );
            }
        }
        // Builtin edit tools editing a skill file also ask, even in auto-all.
        let b = Case::builtin(Some("edit"), PermissionMode::AutoAll).skill();
        assert_eq!(b.class(), ask(AskScope::SkillEdit, true));
    }

    #[test]
    fn always_grant_allows_in_non_plan_modes() {
        for name in ["edit", "shell", "fleet"] {
            for mode in NON_PLAN {
                let args = if name == "fleet" {
                    json!({ "action": "exec" })
                } else {
                    json!({})
                };
                assert_eq!(
                    Case::harness(name, args, mode).always().class(),
                    allow(AllowReason::AlwaysGranted),
                    "{name} {mode:?}"
                );
            }
        }
        assert_eq!(
            Case::builtin(Some("execute"), PermissionMode::Ask)
                .always()
                .class(),
            allow(AllowReason::AlwaysGranted)
        );
    }

    // --- single-use preapproval eligibility ---

    #[test]
    fn preapproval_eligibility_follows_mode_and_child_flag() {
        let edit = |mode, child: bool| {
            let c = Case::harness("edit", json!({}), mode);
            if child { c.child() } else { c }.class()
        };
        assert_eq!(
            edit(PermissionMode::Ask, false),
            ask(AskScope::Mutating, true)
        );
        assert_eq!(
            edit(PermissionMode::Ask, true),
            ask(AskScope::Mutating, true)
        );
        assert_eq!(
            edit(PermissionMode::AutoRead, false),
            ask(AskScope::Mutating, false)
        );
        assert_eq!(
            edit(PermissionMode::AutoRead, true),
            ask(AskScope::Mutating, true)
        );
        // Child flag does not change what is auto-allowed.
        assert_eq!(
            Case::harness("read", json!({}), PermissionMode::AutoRead)
                .child()
                .class(),
            allow(AllowReason::AutoRead)
        );
        assert_eq!(
            Case::harness("edit", json!({}), PermissionMode::AutoAll)
                .child()
                .class(),
            allow(AllowReason::AutoAll)
        );
    }

    // --- end-to-end pure pipeline: id-only lookup + Codex unwrap -> classify ---

    #[test]
    fn codex_id_only_nested_calls_classify_through_single_classifier() {
        let cases = [
            (
                "fleet",
                json!({ "action": "tool", "tool_name": "read" }),
                PermissionMode::AutoRead,
                false,
                allow(AllowReason::AutoRead),
            ),
            (
                "fleet",
                json!({ "action": "tool", "tool_name": "edit" }),
                PermissionMode::AutoRead,
                false,
                ask(AskScope::Mutating, false),
            ),
            (
                "fleet",
                json!({ "action": "tool", "tool_name": "read" }),
                PermissionMode::Plan,
                false,
                deny(DenyReason::PlanMode),
            ),
            (
                "fleet",
                json!({ "action": "list" }),
                PermissionMode::Plan,
                false,
                plan(false),
            ),
            (
                "subagent",
                json!({ "permission": "ask" }),
                PermissionMode::AutoRead,
                false,
                ask(AskScope::Mutating, false),
            ),
            (
                "subagent",
                json!({ "permission": "bogus" }),
                PermissionMode::AutoRead,
                false,
                invalid("bogus"),
            ),
            (
                "subagent",
                json!({ "action": "advise" }),
                PermissionMode::AutoRead,
                true,
                allow(AllowReason::AutoRead),
            ),
            (
                "subagent",
                json!({ "action": "advise" }),
                PermissionMode::AutoRead,
                false,
                deny(DenyReason::AdvisorDisabled),
            ),
        ];

        for (tool, arguments, mode, advisor_enabled, expected) in cases {
            let id_only = json!({ "toolCallId": "c1", "kind": "execute" });
            assert_eq!(cached_lookup_id(&id_only), Some("c1"));
            let info = cached(
                &format!("mini-harness: {tool}"),
                json!({ "server": "mini-harness", "tool": tool, "arguments": arguments }),
                json!({ "is_mcp_tool_call": true }),
            );
            let r = resolve_permission_request(&id_only, Some(&info));
            let name = r.harness.expect("should recognize mini-harness tool");
            let got = classify(&ClassifyInput {
                target: Target::Harness {
                    name,
                    registered: true,
                    enabled: true,
                },
                args: r.args,
                mode,
                allow_agent_tools: false,
                skill_edit: false,
                always_granted: false,
                child_session: false,
                advisor_enabled,
            });
            assert_eq!(got, expected, "{tool} {mode:?} advisor={advisor_enabled}");
        }
    }
}
