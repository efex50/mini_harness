use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Deserialize;
use serde_json::json;

use super::*;

static META: ToolMeta = ToolMeta {
    id: "server.fixture",
    name: "fixture",
    aliases: &["fixture-alias"],
    summary: "Test operation",
    input_schema: || json!({}),
    output: OutputKind::Text,
    access: AccessClass::Read,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: String,
}

struct FakeTool(Arc<AtomicUsize>);

impl Tool<Args> for FakeTool {
    fn meta(&self) -> &ToolMeta {
        &META
    }

    fn plane(&self) -> ExecutionPlane {
        ExecutionPlane::Server
    }

    fn call<'a>(&'a self, _: &'a CallCtx<'_>, _: Args) -> BoxCall<'a, ToolResult> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::Relaxed);
            ToolResult::ok("executed")
        })
    }
}

struct DenyByDefault;

impl ApprovalPolicy<Args, ()> for DenyByDefault {
    fn classify(&self, _: &CallCtx<'_>, call: &Args) -> Result<(), Denied> {
        match call.action.as_str() {
            "read" => Ok(()),
            _ => Err(Denied::new("unknown action")),
        }
    }
}

struct CountingGate {
    approvals: Arc<AtomicUsize>,
    revoked: bool,
}

impl Gate<Args, ()> for CountingGate {
    fn prepare<'a>(&'a self, _: &'a CallCtx<'_>, raw: Value) -> BoxCall<'a, Result<Args, Denied>> {
        Box::pin(
            async move { serde_json::from_value(raw).map_err(|err| Denied::new(err.to_string())) },
        )
    }

    fn resolve<'a>(
        &'a self,
        _: &'a CallCtx<'_>,
        _: &'a Args,
        _: &'a (),
    ) -> BoxCall<'a, Result<Decision, Denied>> {
        Box::pin(async move {
            self.approvals.fetch_add(1, Ordering::Relaxed);
            Ok(Decision::approved())
        })
    }

    fn recheck<'a>(
        &'a self,
        _: &'a CallCtx<'_>,
        _: &'a Args,
        _: &'a (),
        _: &'a Decision,
    ) -> BoxCall<'a, Result<(), Denied>> {
        Box::pin(async move {
            if self.revoked {
                return Err(Denied::new("approval revoked"));
            }
            Ok(())
        })
    }
}

fn fixture(
    executions: &Arc<AtomicUsize>,
    approvals: &Arc<AtomicUsize>,
    revoked: bool,
    meta: ToolMeta,
) -> GuardedTool {
    Guarded::new(
        Arc::new(FakeTool(executions.clone())),
        Arc::new(DenyByDefault),
        Arc::new(CountingGate {
            approvals: approvals.clone(),
            revoked,
        }),
        meta,
    )
    .into_entry()
}

#[tokio::test]
async fn rejects_unknown_action_before_requesting_approval() {
    let approvals = Arc::new(AtomicUsize::new(0));
    let executions = Arc::new(AtomicUsize::new(0));
    let mut registry = Registry::new(ExecutionPlane::Server, &[]);
    registry
        .register(fixture(&executions, &approvals, false, META))
        .unwrap();
    let ctx = CallCtx::without_workspace();

    let unknown = registry
        .dispatch(&ctx, "fixture-alias", json!({"action":"unknown"}))
        .await;
    assert!(unknown.is_error);
    assert_eq!(unknown.output, "unknown action");
    assert_eq!(approvals.load(Ordering::Relaxed), 0);
    assert_eq!(executions.load(Ordering::Relaxed), 0);

    let known = registry
        .dispatch(&ctx, "fixture", json!({"action":"read"}))
        .await;
    assert!(!known.is_error);
    assert_eq!(known.output, "executed");
    assert_eq!(approvals.load(Ordering::Relaxed), 1);
    assert_eq!(executions.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn failed_recheck_prevents_execution() {
    let approvals = Arc::new(AtomicUsize::new(0));
    let executions = Arc::new(AtomicUsize::new(0));
    let mut registry = Registry::new(ExecutionPlane::Server, &[]);
    registry
        .register(fixture(&executions, &approvals, true, META))
        .unwrap();

    let result = registry
        .dispatch(
            &CallCtx::without_workspace(),
            "fixture",
            json!({"action":"read"}),
        )
        .await;
    assert!(result.is_error);
    assert_eq!(result.output, "approval revoked");
    assert_eq!(approvals.load(Ordering::Relaxed), 1);
    assert_eq!(executions.load(Ordering::Relaxed), 0);
}

#[test]
fn registry_rejects_plane_and_alias_collisions() {
    let approvals = Arc::new(AtomicUsize::new(0));
    let executions = Arc::new(AtomicUsize::new(0));
    let mut workspace = Registry::new(ExecutionPlane::Workspace, &[]);
    assert_eq!(
        workspace.register(fixture(&executions, &approvals, false, META)),
        Err(RegistryError::WrongPlane {
            expected: ExecutionPlane::Workspace,
            actual: ExecutionPlane::Server,
        })
    );

    let mut server = Registry::new(ExecutionPlane::Server, &[" RESERVED "]);
    server
        .register(fixture(&executions, &approvals, false, META))
        .unwrap();
    const ALIASES: &[&[&str]] = &[
        &["fixture"],
        &["fixture-alias"],
        &["server.fixture"],
        &["reserved"],
    ];
    for &aliases in ALIASES {
        let meta = ToolMeta {
            id: "server.other",
            name: "other",
            aliases,
            ..META
        };
        assert_eq!(
            server.register(fixture(&executions, &approvals, false, meta)),
            Err(RegistryError::Collision(aliases[0]))
        );
    }
}
