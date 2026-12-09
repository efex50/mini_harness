use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tokio::sync::{Mutex, Notify, RwLock, mpsc};

use crate::acp::AcpSession;
use crate::acp::callbacks::HarnessEvent;
use crate::config::{
    BackendPreset, HarnessConfig, PermissionMode, parse_backend_name, resolve_backend_command,
};
use crate::primer::{self, Primer};
use crate::skills::SkillIndex;
use crate::usage;

use super::roles::{self, RoleSelection};
use super::subagent_broker::{
    self, BrokerClient, BrokerProgress, EscalationBinding, EscalationContext, EscalationDecision,
    EscalationKind, EscalationRequest, ForwardError, ForwardedRun, ParentDecider,
};
use super::subagent_pool::{self, GateGuard, PooledSession, StaggerGate, StaggerRole};
use super::{
    GrantOrigin, MCP_EXTRA_TOOLS_ENV, SCOPE_GRANT_MAX_TTL_SECS, SCOPE_REQUEST_TOOL, ScopeAccess,
    ScopeGrantSpec, WorkspaceGuard,
};
use crate::acp::callbacks::{PendingPermission, PermissionDecision};

mod advisor;
mod args;
mod collect;
mod exec;
mod format;
mod jobs;
mod prepare;
mod progress;
#[cfg(test)]
mod tests;

use self::advisor::*;
pub use self::advisor::{AdvisorRuntime, build_advisor_policy, build_advisor_policy_from_opts};
use self::args::*;
pub use self::args::{
    DEFAULT_MAX_DEPTH, DEPTH_ENV, MAX_DEPTH_ENV, MAX_TIMEOUT_ENV, RemoteSubagentTarget,
    SubagentArgs,
};
use self::collect::*;
pub(crate) use self::exec::run_forwarded;
use self::exec::*;
pub use self::exec::{
    current_depth_from_env, run_subagent, run_subagent_with_allowed, run_subagent_with_context,
    run_subagent_with_depth, run_subagent_with_full_context,
};
pub(crate) use self::format::is_program_installed;
use self::format::*;
use self::jobs::*;
use self::prepare::*;
pub use self::prepare::{effective_max_timeout_ms, resolve_remote_prompt};
use self::progress::*;
