use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::fleet::audit::{AuditActor, AuditOutcome, truncate_detail};
use anyhow::{Context, Result, anyhow, bail};
use harness_core::sync::lock_or_recover;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};

use crate::acp::types::{
    ModelInfo, PermissionOption, SessionModels, SessionUpdateEvent, agent_supports_load_session,
    initialize_params_for, load_session_params_with_meta, mcp_server_stdio,
    new_session_params_with_meta, parse_session_models, parse_session_update,
    set_config_option_params, set_model_params, strict_session_meta,
};
use crate::admin::auth::AdminPrincipal;
use crate::admin::tools::{
    ADMIN_BRIDGE_SECRET_ENV, ADMIN_MCP_PROFILE_ENV, ADMIN_MCP_SERVER_NAME, ADMIN_MCP_TELEGRAM_ENV,
    ASK_HUMAN_TOOL_NAME, AdminMcpOptions, TELEGRAM_TOOL_NAME, TG_SEND_TOOL_NAME,
    exec_telegram_tool, exec_tg_send, is_admin_mcp_tool, is_admin_tool_read_only,
    telegram_audit_detail, tg_send_audit_detail,
};
use crate::config::{BackendPreset, resolve_backend_command};
use crate::fleet::ctl::{
    FleetClientTarget, FleetListSnapshot, call_fleet_exec, call_fleet_prompt, call_fleet_tool,
    fetch_fleet_list, normalize_fleet_server_addr,
};
use crate::fleet::proto::{constant_time_eq, random_hex_secure, read_line_capped};
use crate::fleet::registry::{ConnEntry, ConnGuard, ConnKind};
use crate::fleet::server::AdminCore;
use crate::fleet::tokens::{
    AdminLevel, INTERNAL_ADMIN_AGENT_TOKEN_ID, INTERNAL_MAIN_AGENT_TOKEN_ID, Role,
};
use crate::main_agent::MainAgentHub;
use crate::ops::{ServerSurface, SurfaceOffers, profile_tool_names};
use crate::rpc::{IncomingNotification, IncomingRequest, RpcClient};
use crate::tls::TlsClientOptions;

mod bridge;
mod guards;
mod helpers;
mod models;
mod recovery;
mod session;
mod tools;
mod types;

pub use types::{
    AdminAgent, AdminAgentConfig, AdminAgentEvent, AdminAgentStatus, AdminToolPolicy,
    ApproveOutcome, PendingApprovalView,
};

use bridge::loopback_dial_addr;
use helpers::{
    allow_permission_response, cleanup_failed_spawn, format_fleet_list,
    format_untrusted_worker_report, is_token_mutation, normalized_action, now_ms,
    optional_nonempty_str, push_ring_event, reject_permission_response, require_nonempty_str,
    startup_timeout, summarize_admin_call, truncate_utf8_bytes,
};
use models::merge_available_for_backend;
use recovery::{RecoveryBreaker, TurnInput};
use types::{ActiveAdminSession, ApprovalDecision, PendingApprovalEntry, StatusState};

const EVENT_RING_CAPACITY: usize = 1000;
const EVENT_BROADCAST_CAPACITY: usize = 256;
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
/// G11: max worker-sourced output bytes fed to the admin agent LLM (exec + tool alike).
const ADMIN_AGENT_WORKER_OUTPUT_MAX_BYTES: usize = 32 * 1024;

/// Refusal for the retired agent-driven `admin_tokens` create/rotate actions: agents never mint
/// or rotate credentials; a human admin creates tokens through the bearer Admin API.
const TOKEN_CREATE_RETIRED_MSG: &str = "agents cannot create or rotate tokens (the action is retired); a human admin creates tokens through the Admin API.";

fn render_admin_system_directive(opts: AdminMcpOptions, with_telegram: bool) -> String {
    let tools = profile_tool_names(
        ServerSurface::AdminMcp,
        SurfaceOffers::admin(opts, with_telegram),
    );
    format!(
        "You are the mini_harness Server Main Agent (reachable only through authenticated Admin API clients such as Neovim, and Telegram admins). Use ONLY your {ADMIN_MCP_SERVER_NAME} MCP tools ({}). Never attempt built-in tools.\n\n",
        tools.join(", "),
    )
}

#[cfg(test)]
mod audit_tests;

#[cfg(test)]
mod directive_tests {
    use super::*;

    #[test]
    fn admin_directive_lists_exactly_the_active_mcp_profile_tools() {
        for with_ask_human in [false, true] {
            for with_telegram in [false, true] {
                let opts = AdminMcpOptions {
                    with_ask_human,
                    ..AdminMcpOptions::default()
                };
                let directive = render_admin_system_directive(opts, with_telegram);
                let (_, after_label) = directive.split_once(" MCP tools (").unwrap();
                let (tools, _) = after_label.split_once(").").unwrap();
                let listed: Vec<_> = tools.split(", ").collect();

                let schemas = crate::ops::admin_mcp_schemas(false, opts, with_telegram);
                let offered: Vec<_> = schemas
                    .iter()
                    .map(|schema| schema["name"].as_str().unwrap())
                    .collect();
                assert_eq!(listed, offered);
            }
        }
    }

    #[test]
    fn admin_directive_rendering_is_deterministic() {
        let opts = AdminMcpOptions {
            with_ask_human: true,
            ..AdminMcpOptions::default()
        };
        assert_eq!(
            render_admin_system_directive(opts, true),
            render_admin_system_directive(opts, true)
        );
    }
}
