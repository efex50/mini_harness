use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

use super::{ToolResult, WorkspaceGuard};
use crate::fleet::redact::redact_secrets;

#[cfg(test)]
mod tests;

pub type BoxCall<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionPlane {
    Workspace,
    Agent,
    Server,
}

/// Describes an operation for discovery and routing. Enforcement lives in the gate and policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessClass {
    Read,
    Write,
    Execute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolMeta {
    pub id: &'static str,
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    pub input_schema: fn() -> Value,
    pub output: OutputKind,
    pub access: AccessClass,
}

/// Trusted invocation context constructed by the calling adapter.
pub struct CallCtx<'a> {
    workspace: Option<&'a WorkspaceGuard>,
}

impl<'a> CallCtx<'a> {
    pub fn with_workspace(guard: &'a WorkspaceGuard) -> Self {
        Self {
            workspace: Some(guard),
        }
    }

    pub fn without_workspace() -> Self {
        Self { workspace: None }
    }

    pub fn workspace(&self) -> Result<&'a WorkspaceGuard, Denied> {
        self.workspace
            .ok_or_else(|| Denied::new("workspace context required"))
    }
}

pub trait Tool<A = Value>: Send + Sync {
    fn meta(&self) -> &ToolMeta;
    fn plane(&self) -> ExecutionPlane;
    fn call<'a>(&'a self, ctx: &'a CallCtx<'_>, args: A) -> BoxCall<'a, ToolResult>;
}

#[derive(Debug)]
pub struct Denied(String);

impl Denied {
    pub fn new(reason: impl Into<String>) -> Self {
        Self(redact_secrets(&reason.into()))
    }

    pub fn into_result(self) -> ToolResult {
        ToolResult::err(self.0)
    }
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Denied {}

/// Approval receipt returned by a gate for a single invocation.
pub struct Decision(());

impl Decision {
    pub fn approved() -> Self {
        Self(())
    }
}

pub trait ApprovalPolicy<A, R>: Send + Sync {
    fn classify(&self, ctx: &CallCtx<'_>, call: &A) -> Result<R, Denied>;
}

pub trait Gate<A, R>: Send + Sync {
    fn prepare<'a>(&'a self, ctx: &'a CallCtx<'_>, raw: Value) -> BoxCall<'a, Result<A, Denied>>;

    fn resolve<'a>(
        &'a self,
        ctx: &'a CallCtx<'_>,
        call: &'a A,
        need: &'a R,
    ) -> BoxCall<'a, Result<Decision, Denied>>;

    fn recheck<'a>(
        &'a self,
        ctx: &'a CallCtx<'_>,
        call: &'a A,
        need: &'a R,
        decision: &'a Decision,
    ) -> BoxCall<'a, Result<(), Denied>>;
}

pub struct Guarded<A, R> {
    inner: Arc<dyn Tool<A>>,
    policy: Arc<dyn ApprovalPolicy<A, R>>,
    gate: Arc<dyn Gate<A, R>>,
    view: ToolMeta,
}

impl<A: Send + Sync + 'static, R: Send + Sync + 'static> Guarded<A, R> {
    pub fn new(
        inner: Arc<dyn Tool<A>>,
        policy: Arc<dyn ApprovalPolicy<A, R>>,
        gate: Arc<dyn Gate<A, R>>,
        view: ToolMeta,
    ) -> Self {
        Self {
            inner,
            policy,
            gate,
            view,
        }
    }

    async fn invoke(&self, ctx: &CallCtx<'_>, raw: Value) -> Result<ToolResult, Denied> {
        let call = self.gate.prepare(ctx, raw).await?;
        let need = self.policy.classify(ctx, &call)?;
        let decision = self.gate.resolve(ctx, &call, &need).await?;
        self.gate.recheck(ctx, &call, &need, &decision).await?;
        Ok(self.inner.call(ctx, call).await)
    }

    pub fn into_entry(self) -> GuardedTool {
        GuardedTool(Arc::new(self))
    }
}

impl<A: Send + Sync + 'static, R: Send + Sync + 'static> Tool for Guarded<A, R> {
    fn meta(&self) -> &ToolMeta {
        &self.view
    }

    fn plane(&self) -> ExecutionPlane {
        self.inner.plane()
    }

    fn call<'a>(&'a self, ctx: &'a CallCtx<'_>, raw: Value) -> BoxCall<'a, ToolResult> {
        Box::pin(async move {
            self.invoke(ctx, raw).await.unwrap_or_else(|denied| {
                tracing::debug!(tool = self.view.id, reason = %denied, "tool call denied");
                denied.into_result()
            })
        })
    }
}

/// Registration proof created from a complete `Guarded` binding.
pub struct GuardedTool(Arc<dyn Tool>);

#[derive(Debug, PartialEq, Eq)]
pub enum RegistryError {
    WrongPlane {
        expected: ExecutionPlane,
        actual: ExecutionPlane,
    },
    InvalidName(&'static str),
    Collision(&'static str),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongPlane { expected, actual } => {
                write!(f, "expected {expected:?} tool, got {actual:?}")
            }
            Self::InvalidName(name) => write!(f, "invalid registry name: {name:?}"),
            Self::Collision(name) => write!(f, "duplicate registry name: {name}"),
        }
    }
}

impl std::error::Error for RegistryError {}

/// A plane-specific registry for one adapter's bindings. Privileged domains own
/// their surface-specific construction proofs and install their own policies.
pub struct Registry {
    plane: ExecutionPlane,
    by_id: BTreeMap<&'static str, Arc<dyn Tool>>,
    by_name: BTreeMap<&'static str, &'static str>,
    reserved_names: Vec<String>,
}

impl Registry {
    pub fn new(plane: ExecutionPlane, reserved_names: &[&str]) -> Self {
        Self {
            plane,
            by_id: BTreeMap::new(),
            by_name: BTreeMap::new(),
            reserved_names: reserved_names
                .iter()
                .map(|name| name.trim().to_ascii_lowercase())
                .collect(),
        }
    }

    pub fn register(&mut self, entry: GuardedTool) -> Result<(), RegistryError> {
        let tool = entry.0;
        let actual = tool.plane();
        if actual != self.plane {
            return Err(RegistryError::WrongPlane {
                expected: self.plane,
                actual,
            });
        }

        let meta = *tool.meta();
        let mut seen = Vec::new();
        for name in [meta.id, meta.name]
            .into_iter()
            .chain(meta.aliases.iter().copied())
        {
            if name.is_empty() || name.trim() != name || name.to_ascii_lowercase() != name {
                return Err(RegistryError::InvalidName(name));
            }
            if seen.contains(&name)
                || self.by_id.contains_key(name)
                || self.by_name.contains_key(name)
                || self.reserved_names.iter().any(|reserved| reserved == name)
            {
                return Err(RegistryError::Collision(name));
            }
            seen.push(name);
        }

        for name in [meta.name].into_iter().chain(meta.aliases.iter().copied()) {
            self.by_name.insert(name, meta.id);
        }
        self.by_id.insert(meta.id, tool);
        Ok(())
    }

    pub fn dispatch<'a>(
        &'a self,
        ctx: &'a CallCtx<'_>,
        name: &str,
        raw: Value,
    ) -> BoxCall<'a, ToolResult> {
        match self.by_name.get(name).and_then(|id| self.by_id.get(id)) {
            Some(tool) => tool.call(ctx, raw),
            None => {
                let denied = Denied::new(format!("unknown tool: {name}"));
                Box::pin(async move { denied.into_result() })
            }
        }
    }
}
