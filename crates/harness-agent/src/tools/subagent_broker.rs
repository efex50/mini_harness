//! C13: one concurrency pool and one budget for a whole subagent tree.
//!
//! * [`Broker`] is the accounting core of the root harness: the [`Budget`], the execution
//!   permits and the task tree. Every subagent run in the root process is admitted through it.
//! * [`BrokerServer`] exposes it on a private Unix socket on Unix or a loopback TCP socket
//!   on non-Unix platforms (NDJSON JSON-RPC, `broker/run`, `broker/progress`) so that nested
//!   mini-harness processes spawn through the root's warm pool.
//! * [`BrokerClient`] is the nested side.
//!
//! Deadlock rule: a task waiting on a child holds no execution permit.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::subagent::SubagentArgs;
use super::{GrantOrigin, SCOPE_GRANT_MAX_TTL_SECS, ScopeAccess, ScopeGrantSpec, WorkspaceGuard};
use crate::acp::TokenUsage;

mod client;
mod escalation;
mod server;
#[cfg(test)]
mod tests;
mod tree;
mod util;

use self::client::*;
pub use self::client::{
    BrokerClient, BrokerProgress, ForwardError, ForwardedRun, Runner, RunnerFuture,
};
use self::escalation::*;
pub use self::escalation::{
    ChannelEscalator, EscalationBinding, EscalationContext, EscalationDecider, EscalationDecision,
    EscalationEnvelope, EscalationFuture, EscalationKind, EscalationLedger, EscalationReceiver,
    EscalationReply, EscalationRequest, Escalator, ParentDecider, ParentNotify, PendingEscalation,
    ScopeLevel, classify_scope_level, current_escalation_context, with_escalation_context,
};
#[allow(unused_imports)]
use self::tree::*;
pub use self::tree::{Broker, Budget, TaskSnapshot, Ticket, broker};
use self::util::*;
pub(crate) use self::util::{new_id, random_hex, sha256_hex};

pub const SOCK_ENV: &str = "MINI_HARNESS_BROKER_SOCK";
pub const TOKEN_ENV: &str = "MINI_HARNESS_BROKER_TOKEN";
pub const PARENT_TASK_ENV: &str = "MINI_HARNESS_PARENT_TASK";
pub const BROKER_DEPTH_ENV: &str = "MINI_HARNESS_DEPTH";
/// Tree-wide limits of the root harness; `0` means unlimited.
pub const MAX_TASKS_ENV: &str = "MINI_HARNESS_BROKER_MAX_TASKS";
pub const MAX_TOKENS_ENV: &str = "MINI_HARNESS_BROKER_MAX_TOKENS";
pub const MAX_CONCURRENT_ENV: &str = "MINI_HARNESS_BROKER_MAX_CONCURRENT";
/// Set for child processes when the root harness has a decider behind `broker/escalate`.
pub const ESCALATE_ENV: &str = "MINI_HARNESS_BROKER_ESCALATE";

/// Escalations of one task that may await a decision at the same time.
pub const MAX_PENDING_ESCALATIONS: usize = 2;
/// Escalations one task may raise over its lifetime.
pub const MAX_TOTAL_ESCALATIONS: usize = 10;
/// How long a parent agent has to answer an L1 request before it is forwarded to the root.
pub const L1_DECISION_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REASON_BYTES: usize = 512;

const DEFAULT_MAX_CONCURRENT: usize = 8;
/// Finished task trees are pruned once the arena grows past this.
const MAX_NODES: usize = 512;

tokio::task_local! {
    /// Broker task whose session issued the tool call being executed.
    pub static CURRENT_TASK: Option<u64>;
}

pub fn current_task() -> Option<u64> {
    CURRENT_TASK.try_with(|t| *t).ok().flatten()
}

use server::root_server;
#[cfg(unix)]
use server::runtime_dir;
pub use server::{BrokerServer, shutdown_root_broker};

/// Environment for a child ACP/MCP process working in `workspace_root` as task `parent_task`.
/// A root harness starts its broker on first use; a nested one passes the root's on.
pub fn child_env(
    guard: &WorkspaceGuard,
    parent_task: Option<u64>,
    depth: usize,
) -> Vec<(String, String)> {
    let mut env = vec![(BROKER_DEPTH_ENV.to_string(), depth.to_string())];
    if current_escalation_context().is_some() {
        env.push((ESCALATE_ENV.to_string(), "1".to_string()));
    }
    let (sock, token, parent) = if let Some(c) = BrokerClient::from_env() {
        (
            c.sock.to_string_lossy().into_owned(),
            c.token,
            // Ids of a local fallback broker mean nothing to the root.
            c.parent_task,
        )
    } else {
        match root_server(guard) {
            Ok((sock, token)) => (sock, token, parent_task),
            Err(err) => {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    #[cfg(unix)]
                    eprintln!(
                        "[broker] unavailable, nested subagents run locally: {err:#} (check that {} is writable)",
                        runtime_dir().display()
                    );
                    #[cfg(not(unix))]
                    eprintln!("[broker] unavailable, nested subagents run locally: {err:#}");
                });
                return env;
            }
        }
    };
    env.push((SOCK_ENV.to_string(), sock));
    env.push((TOKEN_ENV.to_string(), token));
    if let Some(p) = parent {
        env.push((PARENT_TASK_ENV.to_string(), p.to_string()));
    }
    env
}
