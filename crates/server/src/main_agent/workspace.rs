//! Main Agent adapter for descriptor-backed remote workspace tools (S5 slice C).
//!
//! Two entry points converge on one strict admission path ([`prepare_worker`]):
//!
//! * direct `worker_<tool>` proxies (`{project_id | worker_id, arguments}`), and
//! * Main's nested `fleet(action="tool" | "exec")`.
//!
//! Nothing here executes a workspace tool on the server. Targets, project confinement, leases
//! and grants all come from slice B's resolver ([`crate::fleet::server`]); this module only
//! decodes model input, rejects injected authority, and drives the bound dispatch. Trusted
//! invocation state ([`InvocationAuthority`]) is always supplied by the server, never by the
//! model's arguments.

use std::sync::{Arc, Mutex, PoisonError};

use harness_core::fleet::redact::redact_secrets;
use harness_core::tools::{
    AccessClass, ApprovalPolicy, BoxCall, CallCtx, Decision, Denied, ExecutionPlane, Gate, Guarded,
    OutputKind, RemoteSpec, Tool, ToolMeta, ToolResult, remote_workspace_tools,
};
use serde_json::{Map, Value, json};

use crate::fleet::ctl::{FleetClientTarget, call_fleet_tool_bound};
use crate::fleet::server::{
    AdmittedTool, FleetState, InvocationAuthority, PreparedWorkerCall, TargetSelector,
    admit_ctl_tool, create_bound_dispatch, discard_bound_dispatch, prepare_admitted_worker_call,
    prepare_worker_call, recheck_prepared_call,
};
use crate::fleet::tokens::AdminLevel;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_PARALLEL: u64 = 64;

/// Server-only keys that model arguments must never carry (mirrors slice B's legacy list).
const RESERVED_ARG_KEYS: &[&str] = &[
    "exec_id",
    "project_root",
    "lease",
    "dispatch_id",
    "authority",
    "principal",
    "pre_approved",
];

/// Model-facing input of a worker call, borrowed from the raw tool arguments.
pub(crate) enum WorkerCall<'a> {
    /// Direct `worker_<tool>` proxy call.
    Proxy {
        spec: &'static RemoteSpec,
        args: &'a Value,
    },
    /// Main's nested `fleet(action="tool", selector, tool_name, tool_args)`.
    FleetTool { args: &'a Value },
    /// Main's nested `fleet(action="exec", selector, command, ...)`, admitted as `shell`.
    FleetExec { args: &'a Value },
}

/// Resolves a top-level Main tool name to its proxy spec. Only the exact, canonical
/// `worker_`-prefixed name matches (never the inner name or an alias).
pub(crate) fn worker_proxy_spec(name: &str) -> Option<&'static RemoteSpec> {
    remote_workspace_tools().find(|spec| spec.proxy_name == name)
}

/// True when `name` is the canonical name of a registered worker proxy.
#[cfg(test)]
pub(crate) fn is_worker_proxy(name: &str) -> bool {
    worker_proxy_spec(name).is_some()
}

/// Admin level a human needs to approve this call, or `None` when admitted reads run
/// autonomously. Worker policy and leases stay independently mandatory on the worker.
pub(crate) fn approval_level(prepared: &PreparedWorkerCall) -> Option<AdminLevel> {
    if prepared.admitted().is_read_only() {
        None
    } else {
        Some(prepared.required_admin_level())
    }
}

/// Strictly decodes, admits, authorizes and pins a worker call. Pure admission: no prompt, no
/// worker round-trip. Every error is returned before any approval can exist.
pub(crate) fn prepare_worker(
    state: &FleetState,
    authority: &InvocationAuthority,
    call: WorkerCall<'_>,
) -> Result<PreparedWorkerCall, Denied> {
    match call {
        WorkerCall::Proxy { spec, args } => {
            let (selector, inner) = parse_proxy_input(args)?;
            reject_reserved_keys(&inner)?;
            prepare_worker_call(state, authority, spec, selector, inner)
        }
        WorkerCall::FleetTool { args } => {
            let parsed = parse_fleet_tool(args)?;
            admit_ctl_tool(&parsed.tool_name)?;
            reject_reserved_keys(&parsed.tool_args)?;
            let prepared = prepare_admitted_worker_call(
                state,
                authority,
                &parsed.tool_name,
                TargetSelector::Fanout(parsed.selector),
                parsed.tool_args,
            )?;
            Ok(prepared
                .with_timeout_ms(parsed.timeout_ms)
                .with_parallel(parsed.parallel))
        }
        WorkerCall::FleetExec { args } => {
            let parsed = parse_fleet_exec(args)?;
            let mut shell_args = json!({
                "command": parsed.command,
                "timeout_ms": parsed.timeout_ms,
            });
            if let Some(cwd) = parsed.cwd {
                shell_args["cwd"] = Value::String(cwd);
            }
            let prepared = prepare_admitted_worker_call(
                state,
                authority,
                "shell",
                TargetSelector::Fanout(parsed.selector),
                shell_args,
            )?;
            Ok(prepared
                .with_timeout_ms(parsed.timeout_ms)
                .with_parallel(parsed.parallel))
        }
    }
}

/// Approval requirement of one admitted call: the level a human (or an eligible auto mode) must
/// grant, or `None` for admitted reads.
pub(crate) struct WorkerRequirement {
    level: Option<AdminLevel>,
}

/// Classifies a prepared call from its admitted tool, never from model-supplied text.
struct WorkerPolicy;

impl ApprovalPolicy<PreparedWorkerCall, WorkerRequirement> for WorkerPolicy {
    fn classify(
        &self,
        _ctx: &CallCtx<'_>,
        call: &PreparedWorkerCall,
    ) -> Result<WorkerRequirement, Denied> {
        Ok(WorkerRequirement {
            level: approval_level(call),
        })
    }
}

fn receipt_for(need: &WorkerRequirement, call: &PreparedWorkerCall) -> Result<(), Denied> {
    if need.level.is_none() {
        return Ok(());
    }
    let receipt = call.authority().approval_receipt.as_deref().unwrap_or("");
    if receipt.starts_with("approval:") || receipt.starts_with("auto:") {
        Ok(())
    } else {
        Err(Denied::new(
            "operator-gated worker call lacks an approval receipt",
        ))
    }
}

/// One-shot gate owning a single admitted call. `prepare` consumes it only when the raw input
/// equals the admitted, normalized arguments; `resolve` demands the server-issued approval
/// receipt for operator calls; `recheck` re-verifies every live grant and pin.
struct WorkerGate {
    state: Arc<FleetState>,
    slot: Mutex<Option<PreparedWorkerCall>>,
}

impl Gate<PreparedWorkerCall, WorkerRequirement> for WorkerGate {
    fn prepare<'a>(
        &'a self,
        _ctx: &'a CallCtx<'_>,
        raw: Value,
    ) -> BoxCall<'a, Result<PreparedWorkerCall, Denied>> {
        Box::pin(async move {
            let prepared = self
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or_else(|| Denied::new("worker call was already consumed"))?;
            if raw != *prepared.arguments() {
                return Err(Denied::new(
                    "call arguments do not match the admitted arguments",
                ));
            }
            Ok(prepared)
        })
    }

    fn resolve<'a>(
        &'a self,
        _ctx: &'a CallCtx<'_>,
        call: &'a PreparedWorkerCall,
        need: &'a WorkerRequirement,
    ) -> BoxCall<'a, Result<Decision, Denied>> {
        Box::pin(async move {
            receipt_for(need, call)?;
            Ok(Decision::approved())
        })
    }

    fn recheck<'a>(
        &'a self,
        _ctx: &'a CallCtx<'_>,
        call: &'a PreparedWorkerCall,
        need: &'a WorkerRequirement,
        _decision: &'a Decision,
    ) -> BoxCall<'a, Result<(), Denied>> {
        Box::pin(async move {
            receipt_for(need, call)?;
            recheck_prepared_call(&self.state, call).map(|_| ())
        })
    }
}

/// Server-plane tool that performs the bound dispatch. It never touches a workspace: it holds
/// no `WorkspaceGuard` and runs under [`CallCtx::without_workspace`].
struct WorkerDispatchTool {
    meta: ToolMeta,
    state: Arc<FleetState>,
    target: FleetClientTarget,
}

impl Tool<PreparedWorkerCall> for WorkerDispatchTool {
    fn meta(&self) -> &ToolMeta {
        &self.meta
    }

    fn plane(&self) -> ExecutionPlane {
        ExecutionPlane::Server
    }

    fn call<'a>(
        &'a self,
        _ctx: &'a CallCtx<'_>,
        call: PreparedWorkerCall,
    ) -> BoxCall<'a, ToolResult> {
        Box::pin(async move {
            match dispatch_worker(&self.state, &self.target, call).await {
                Ok((report, any_failed)) => ToolResult {
                    output: report,
                    is_error: any_failed,
                },
                Err(denied) => denied.into_result(),
            }
        })
    }
}

fn legacy_schema() -> Value {
    json!({ "type": "object" })
}

fn dispatch_meta(admitted: AdmittedTool) -> ToolMeta {
    match admitted {
        AdmittedTool::Remote(spec) => ToolMeta {
            id: spec.meta.id,
            name: spec.proxy_name,
            aliases: &[],
            summary: spec.meta.summary,
            input_schema: spec.meta.input_schema,
            output: spec.meta.output,
            access: spec.meta.access,
        },
        // Only `subagent` is still legacy (until S6 part 2); every workspace tool is `Remote`.
        AdmittedTool::Legacy { canonical_name, .. } => ToolMeta {
            id: "main.fleet.subagent",
            name: canonical_name,
            aliases: &[],
            summary: "Legacy worker tool dispatched through authorized fleet fanout",
            input_schema: legacy_schema,
            output: OutputKind::Text,
            access: AccessClass::Execute,
        },
    }
}

/// Runs an admitted, approved call through `Guarded<PreparedWorkerCall, WorkerRequirement>` on
/// the server plane with no workspace context. Denials and `any_failed` both come back as an
/// error `ToolResult`; the caller envelopes the output as untrusted worker text.
pub(crate) async fn dispatch_guarded(
    state: Arc<FleetState>,
    target: FleetClientTarget,
    prepared: PreparedWorkerCall,
) -> ToolResult {
    let meta = dispatch_meta(prepared.admitted());
    let raw = prepared.arguments().clone();
    let gate = Arc::new(WorkerGate {
        state: Arc::clone(&state),
        slot: Mutex::new(Some(prepared)),
    });
    let tool = Arc::new(WorkerDispatchTool {
        meta,
        state,
        target,
    });
    let guarded = Guarded::new(tool, Arc::new(WorkerPolicy), gate, meta);
    Tool::call(&guarded, &CallCtx::without_workspace(), raw).await
}

fn selector_label(selector: &TargetSelector) -> String {
    match selector {
        TargetSelector::Project(id) => format!("project:{id}"),
        TargetSelector::Worker(id) => format!("worker:{id}"),
        TargetSelector::Fanout(sel) => format!("selector:{sel}"),
    }
}

/// Redacted view of what is being approved: the admitted tool and action, the pinned targets
/// (worker, connection, project confinement) and the normalized arguments with their digest.
pub(crate) fn approval_view(prepared: &PreparedWorkerCall) -> Value {
    let targets: Vec<Value> = prepared
        .targets()
        .iter()
        .map(|target| {
            let worker = target.as_worker();
            json!({
                "worker_id": worker.worker_id(),
                "conn_id": worker.conn_id(),
                "action": worker.action(),
                "project": worker.project().map(|p| json!({
                    "project_id": p.project_id(),
                    "subdir": p.subdir(),
                })),
            })
        })
        .collect();
    redact_args(&json!({
        "tool": prepared.tool_name(),
        "action": prepared.required_action(),
        "selector": selector_label(prepared.selector()),
        "targets": targets,
        "args_digest": prepared.args_digest(),
        "arguments": prepared.arguments(),
    }))
}

/// Releases a bound dispatch record when the dispatch future ends or is dropped, so a cancelled
/// turn never leaves a usable capability behind (consumed records make this a no-op).
struct DispatchGuard<'a> {
    state: &'a FleetState,
    dispatch_id: String,
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        let _ = discard_bound_dispatch(self.state, &self.dispatch_id);
    }
}

/// Re-verifies every pinned invariant, stores a single-use bound dispatch record, and executes it
/// through the authenticated internal Main controller. Returns `(report, any_failed)`; failures
/// of any kind (denial, busy, timeout, remote error) surface as an error or `any_failed`.
async fn dispatch_worker(
    state: &FleetState,
    target: &FleetClientTarget,
    prepared: PreparedWorkerCall,
) -> Result<(String, bool), Denied> {
    recheck_prepared_call(state, &prepared)?;
    let dispatch_id = create_bound_dispatch(state, prepared)?;
    let _guard = DispatchGuard {
        state,
        dispatch_id: dispatch_id.clone(),
    };
    call_fleet_tool_bound(target, &dispatch_id)
        .await
        .map_err(|err| Denied::new(format!("{err:#}")))
}

/// Compares the security-relevant fields of two authorities (the approval receipt is excluded).
/// Used after an approval wait to prove the same principal and grants still own the turn.
pub(crate) fn same_authority(a: &InvocationAuthority, b: &InvocationAuthority) -> bool {
    a.principal == b.principal
        && a.ctl_scope == b.ctl_scope
        && a.bound_project_id == b.bound_project_id
        && a.allow_worker_wide == b.allow_worker_wide
        && a.lease_task_id == b.lease_task_id
        && a.lease_id == b.lease_id
        && a.main_origin == b.main_origin
}

/// One-line, redacted, control-free summary of a prepared call for approvals and events.
pub(crate) fn summarize_prepared(display_name: &str, prepared: &PreparedWorkerCall) -> String {
    let target = selector_label(prepared.selector());
    let args = redact_args(prepared.arguments());
    sanitize_event_text(
        &format!("{display_name} [{}] {target} {args}", prepared.tool_name()),
        180,
    )
}

/// Redacts secrets, replaces control characters and caps the text at `max_chars` characters.
pub(crate) fn sanitize_event_text(raw: &str, max_chars: usize) -> String {
    let redacted = redact_secrets(raw);
    let mut chars = redacted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c });
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push_str("...");
    }
    out
}

/// Recursively redacts every string and object key in a JSON value (approval event args,
/// audit details).
pub(crate) fn redact_args(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(redact_secrets(s)),
        Value::Array(items) => Value::Array(items.iter().map(redact_args).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (redact_secrets(k), redact_args(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// Input decoding
// ---------------------------------------------------------------------------

fn clip(s: &str) -> String {
    sanitize_event_text(s, 64)
}

fn id_field(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, Denied> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(Denied::new(format!("`{key}` must be a non-empty string"))),
    }
}

/// Decodes `{project_id | worker_id, arguments}` with unknown fields rejected.
fn parse_proxy_input(args: &Value) -> Result<(TargetSelector, Value), Denied> {
    let Some(obj) = args.as_object() else {
        return Err(Denied::new("worker tool input must be a JSON object"));
    };
    if let Some(key) = obj
        .keys()
        .find(|k| !matches!(k.as_str(), "project_id" | "worker_id" | "arguments"))
    {
        return Err(Denied::new(format!(
            "unknown field `{}`; expected `project_id` or `worker_id` plus `arguments`",
            clip(key)
        )));
    }
    let selector = match (id_field(obj, "project_id")?, id_field(obj, "worker_id")?) {
        (Some(project), None) => TargetSelector::Project(project),
        (None, Some(worker)) => TargetSelector::Worker(worker),
        _ => {
            return Err(Denied::new(
                "exactly one of `project_id` or `worker_id` is required",
            ));
        }
    };
    // The schema requires `arguments`; an omitted or null value is never defaulted.
    let inner = match obj.get("arguments") {
        Some(v @ Value::Object(_)) => v.clone(),
        _ => {
            return Err(Denied::new(
                "`arguments` is required and must be a JSON object",
            ));
        }
    };
    Ok((selector, inner))
}

fn reject_reserved_keys(args: &Value) -> Result<(), Denied> {
    if let Some(obj) = args.as_object() {
        for key in RESERVED_ARG_KEYS {
            if obj.contains_key(*key) {
                return Err(Denied::new(format!(
                    "argument `{key}` is server-reserved and cannot be supplied by the caller"
                )));
            }
        }
    }
    Ok(())
}

/// Rejects any top-level field outside `allowed` (injected authority such as `principal`,
/// `lease` or `dispatch_id` included).
fn reject_unknown_fields(
    obj: &Map<String, Value>,
    allowed: &[&str],
    ctx: &str,
) -> Result<(), Denied> {
    match obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(key) => Err(Denied::new(format!(
            "{ctx} does not accept field `{}`",
            clip(key)
        ))),
        None => Ok(()),
    }
}

fn required_str(obj: &Map<String, Value>, key: &str, ctx: &str) -> Result<String, Denied> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| Denied::new(format!("{ctx} requires non-empty '{key}'")))
}

fn optional_str(obj: &Map<String, Value>, key: &str, ctx: &str) -> Result<Option<String>, Denied> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(Denied::new(format!("{ctx} '{key}' must be a string"))),
    }
}

fn optional_u64(obj: &Map<String, Value>, key: &str, ctx: &str) -> Result<Option<u64>, Denied> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| Denied::new(format!("{ctx} '{key}' must be a non-negative integer"))),
    }
}

#[derive(Debug)]
struct FleetToolInput {
    selector: String,
    tool_name: String,
    tool_args: Value,
    timeout_ms: u64,
    parallel: usize,
}

fn timeout_and_parallel(obj: &Map<String, Value>, ctx: &str) -> Result<(u64, usize), Denied> {
    let timeout_ms = optional_u64(obj, "timeout_ms", ctx)?
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(100, 300_000);
    let parallel = optional_u64(obj, "parallel", ctx)?
        .unwrap_or(DEFAULT_PARALLEL)
        .clamp(1, 128) as usize;
    Ok((timeout_ms, parallel))
}

fn parse_fleet_tool(args: &Value) -> Result<FleetToolInput, Denied> {
    const CTX: &str = "fleet tool";
    let Some(obj) = args.as_object() else {
        return Err(Denied::new("fleet tool input must be a JSON object"));
    };
    reject_unknown_fields(
        obj,
        &[
            "action",
            "selector",
            "tool_name",
            "tool_args",
            "timeout_ms",
            "parallel",
        ],
        CTX,
    )?;
    let selector = required_str(obj, "selector", CTX)?;
    let tool_name = required_str(obj, "tool_name", CTX)?;
    let tool_args = match obj.get("tool_args") {
        None => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => return Err(Denied::new("fleet tool 'tool_args' must be a JSON object")),
    };
    let (timeout_ms, parallel) = timeout_and_parallel(obj, CTX)?;
    Ok(FleetToolInput {
        selector,
        tool_name,
        tool_args,
        timeout_ms,
        parallel,
    })
}

#[derive(Debug)]
struct FleetExecInput {
    selector: String,
    command: String,
    cwd: Option<String>,
    timeout_ms: u64,
    parallel: usize,
}

fn parse_fleet_exec(args: &Value) -> Result<FleetExecInput, Denied> {
    const CTX: &str = "fleet exec";
    let Some(obj) = args.as_object() else {
        return Err(Denied::new("fleet exec input must be a JSON object"));
    };
    reject_unknown_fields(
        obj,
        &[
            "action",
            "selector",
            "command",
            "cwd",
            "timeout_ms",
            "parallel",
        ],
        CTX,
    )?;
    let selector = required_str(obj, "selector", CTX)?;
    let command = required_str(obj, "command", CTX)?;
    let cwd = optional_str(obj, "cwd", CTX)?;
    let (timeout_ms, parallel) = timeout_and_parallel(obj, CTX)?;
    Ok(FleetExecInput {
        selector,
        command,
        cwd,
        timeout_ms,
        parallel,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::auth::AdminPrincipal;

    fn denied(res: Result<impl std::fmt::Debug, Denied>) -> String {
        res.expect_err("expected denial").to_string()
    }

    #[test]
    fn proxy_input_requires_exactly_one_target_and_rejects_unknown_fields() {
        let (sel, inner) =
            parse_proxy_input(&json!({ "project_id": "api", "arguments": { "path": "a" } }))
                .unwrap();
        assert_eq!(sel, TargetSelector::Project("api".into()));
        assert_eq!(inner, json!({ "path": "a" }));

        let (sel, inner) =
            parse_proxy_input(&json!({ "worker_id": "w-1", "arguments": {} })).unwrap();
        assert_eq!(sel, TargetSelector::Worker("w-1".into()));
        assert_eq!(inner, json!({}));

        // `arguments` is required: omitted and null are rejected, never defaulted.
        assert!(denied(parse_proxy_input(&json!({ "worker_id": "w-1" }))).contains("required"));
        assert!(
            denied(parse_proxy_input(
                &json!({ "worker_id": "w-1", "arguments": null })
            ))
            .contains("required")
        );

        assert!(denied(parse_proxy_input(&json!({ "arguments": {} }))).contains("exactly one"));
        assert!(
            denied(parse_proxy_input(
                &json!({ "project_id": "a", "worker_id": "w", "arguments": {} })
            ))
            .contains("exactly one")
        );
        assert!(
            denied(parse_proxy_input(
                &json!({ "worker_id": "", "arguments": {} })
            ))
            .contains("non-empty")
        );
        assert!(
            denied(parse_proxy_input(
                &json!({ "worker_id": 5, "arguments": {} })
            ))
            .contains("non-empty")
        );
        assert!(
            denied(parse_proxy_input(
                &json!({ "worker_id": "w", "principal": "admin" })
            ))
            .contains("unknown field `principal`")
        );
        assert!(
            denied(parse_proxy_input(
                &json!({ "worker_id": "w", "arguments": "x" })
            ))
            .contains("JSON object")
        );
        assert!(denied(parse_proxy_input(&json!("x"))).contains("JSON object"));
    }

    #[test]
    fn reserved_keys_are_rejected_in_nested_arguments() {
        for key in RESERVED_ARG_KEYS {
            let mut obj = Map::new();
            obj.insert((*key).to_string(), json!("x"));
            let args = Value::Object(obj);
            assert!(
                denied(reject_reserved_keys(&args).map(|_| 0)).contains("server-reserved"),
                "{key}"
            );
        }
        reject_reserved_keys(&json!({ "path": "a" })).unwrap();
    }

    #[test]
    fn fleet_tool_input_is_validated_strictly() {
        let ok = parse_fleet_tool(&json!({
            "selector": " w-1 ",
            "tool_name": "read",
            "tool_args": { "path": "a" },
            "timeout_ms": 5,
            "parallel": 1000
        }))
        .unwrap();
        assert_eq!(ok.selector, "w-1");
        assert_eq!(ok.timeout_ms, 100);
        assert_eq!(ok.parallel, 128);

        assert!(denied(parse_fleet_tool(&json!({ "tool_name": "read" }))).contains("'selector'"));
        assert!(denied(parse_fleet_tool(&json!({ "selector": "w" }))).contains("'tool_name'"));
        assert!(
            denied(parse_fleet_tool(
                &json!({ "selector": "w", "tool_name": "read", "tool_args": [] })
            ))
            .contains("tool_args")
        );
        assert!(
            denied(parse_fleet_tool(
                &json!({ "selector": "w", "tool_name": "read", "tool_args": null })
            ))
            .contains("tool_args")
        );
        // Injected authority / unknown top-level fields are rejected before admission.
        for key in [
            "principal",
            "lease",
            "dispatch_id",
            "authority",
            "exec_id",
            "pre_approved",
            "bogus",
        ] {
            let mut obj = Map::new();
            obj.insert("selector".into(), json!("w"));
            obj.insert("tool_name".into(), json!("read"));
            obj.insert(key.into(), json!("x"));
            assert!(
                denied(parse_fleet_tool(&Value::Object(obj))).contains("does not accept"),
                "{key}"
            );
        }
        assert!(
            denied(parse_fleet_tool(
                &json!({ "selector": "w", "tool_name": "read", "timeout_ms": "x" })
            ))
            .contains("timeout_ms")
        );
    }

    #[test]
    fn fleet_exec_input_is_validated_strictly() {
        let ok = parse_fleet_exec(&json!({
            "selector": "w", "command": "id", "cwd": " ", "timeout_ms": 1_000_000
        }))
        .unwrap();
        assert_eq!(ok.command, "id");
        assert_eq!(ok.cwd, None);
        assert_eq!(ok.timeout_ms, 300_000);
        assert_eq!(ok.parallel, 64);
        assert!(denied(parse_fleet_exec(&json!({ "selector": "w" }))).contains("'command'"));
        assert!(denied(parse_fleet_exec(&json!({ "command": "id" }))).contains("'selector'"));
        assert!(
            denied(parse_fleet_exec(
                &json!({ "selector": "w", "command": "id", "cwd": 3 })
            ))
            .contains("'cwd'")
        );
        for key in [
            "principal",
            "lease",
            "dispatch_id",
            "pre_approved",
            "sandbox",
            "bogus",
        ] {
            let mut obj = Map::new();
            obj.insert("selector".into(), json!("w"));
            obj.insert("command".into(), json!("id"));
            obj.insert(key.into(), json!(true));
            assert!(
                denied(parse_fleet_exec(&Value::Object(obj))).contains("does not accept"),
                "{key}"
            );
        }
    }

    #[test]
    fn only_subagent_stays_legacy_and_workspace_tools_validate_before_approval() {
        for name in ["ls", "read", "search", "edit", "shell"] {
            for candidate in [name.to_string(), format!("worker_{name}")] {
                let admitted = admit_ctl_tool(&candidate).unwrap();
                assert!(matches!(admitted, AdmittedTool::Remote(_)), "{candidate}");
                assert_eq!(admitted.canonical_name(), name, "{candidate}");
            }
        }
        let subagent = admit_ctl_tool("subagent").unwrap();
        assert!(matches!(subagent, AdmittedTool::Legacy { .. }));
        assert_eq!(subagent.canonical_name(), "subagent");
        // Legacy dispatch metadata only exists for `subagent`.
        assert_eq!(dispatch_meta(subagent).id, "main.fleet.subagent");
        assert!(admit_ctl_tool("worker_subagent").is_err());

        // Admission validates strictly through the descriptor, so malformed input never reaches
        // an approval prompt.
        let validate = |name: &str, args: Value| -> Result<Value, Denied> {
            let spec = admit_ctl_tool(name).unwrap().remote_spec().expect("remote");
            (spec.validate)(args)
        };
        validate("shell", json!({ "command": "id" })).unwrap();
        validate(
            "edit",
            json!({ "path": "a", "old_text": "x", "new_text": "y" }),
        )
        .unwrap();
        validate("ls", json!({})).unwrap();
        validate("search", json!({ "query": "x" })).unwrap();
        validate("read", json!({ "path": "a" })).unwrap();

        let bad_cases = [
            ("shell", json!({})),
            ("shell", json!({ "command": "  " })),
            ("shell", json!({ "command": 5 })),
            // Types are decoded, not merely checked for presence.
            ("shell", json!({ "command": "id", "timeout_ms": "x" })),
            ("edit", json!({ "old_text": "a" })),
            ("edit", json!({ "path": "   " })),
            ("edit", json!({ "path": "a", "replace_all": "y" })),
            ("ls", json!({ "depth": "deep" })),
            ("search", json!({})),
            ("read", json!({ "path": 5 })),
        ];
        for (name, args) in bad_cases {
            assert!(
                validate(name, args.clone()).is_err(),
                "{name} must reject {args}"
            );
        }

        // Unknown and server-reserved fields are rejected on all five tools.
        let base = [
            ("shell", json!({ "command": "id" })),
            (
                "edit",
                json!({ "path": "a", "old_text": "x", "new_text": "y" }),
            ),
            ("ls", json!({})),
            ("search", json!({ "query": "x" })),
            ("read", json!({ "path": "a" })),
        ];
        for (name, args) in base {
            for key in [
                "bogus",
                "project_root",
                "lease",
                "principal",
                "dispatch_id",
                "pre_approved",
            ] {
                let mut with_extra = args.clone();
                with_extra[key] = json!("x");
                assert!(
                    validate(name, with_extra).is_err(),
                    "{name} must reject unknown/reserved `{key}`"
                );
            }
        }
    }

    #[test]
    fn proxy_lookup_accepts_only_the_canonical_prefixed_name() {
        for spec in remote_workspace_tools() {
            assert!(is_worker_proxy(spec.proxy_name));
            assert!(!is_worker_proxy(spec.meta.name), "{}", spec.meta.name);
        }
        assert!(!is_worker_proxy("worker_"));
        assert!(!is_worker_proxy("fleet"));
    }

    #[test]
    fn sanitize_event_text_redacts_strips_controls_and_caps() {
        let out = sanitize_event_text("a\nb\x1b[31mc", 100);
        assert!(!out.chars().any(char::is_control), "{out:?}");
        let capped = sanitize_event_text(&"x".repeat(500), 10);
        assert_eq!(capped, format!("{}...", "x".repeat(10)));
        let multibyte = sanitize_event_text(&"é".repeat(50), 5);
        assert_eq!(multibyte, format!("{}...", "é".repeat(5)));
        let red = redact_args(&json!({ "k": ["mht_deadbeefcafe0123456789abcdef"] }));
        assert!(!red.to_string().contains("deadbeefcafe0123456789"), "{red}");
        let keyed = redact_args(&json!({ "mht_deadbeefcafe0123456789abcdef": 1 }));
        assert!(
            !keyed.to_string().contains("deadbeefcafe0123456789"),
            "{keyed}"
        );
    }

    #[test]
    fn same_authority_detects_principal_and_grant_changes() {
        let principal = |id: &str, level| AdminPrincipal {
            level,
            token_id: id.to_string(),
            token_name: id.to_string(),
        };
        let base = InvocationAuthority::new(principal("a", AdminLevel::Operator));
        assert!(same_authority(&base, &base.clone()));
        assert!(!same_authority(
            &base,
            &InvocationAuthority::new(principal("b", AdminLevel::Operator))
        ));
        assert!(!same_authority(
            &base,
            &InvocationAuthority::new(principal("a", AdminLevel::Viewer))
        ));
        assert!(!same_authority(
            &base,
            &base.clone().with_allow_worker_wide(true)
        ));
        assert!(!same_authority(
            &base,
            &base.clone().with_bound_project("p")
        ));
        assert!(same_authority(
            &base,
            &base.clone().with_approval_receipt("apr_1")
        ));
    }
}
