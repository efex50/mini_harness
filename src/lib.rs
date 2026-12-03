//! Thin facade re-exporting the workspace crates under the historical `mini_harness::*` paths.

#[cfg(feature = "server")]
pub use server::{admin, profile, remote, serve_cli, serve_config, server_settings};

#[cfg(feature = "client")]
pub use client::{diag, nvim_bridge, nvim_launcher, repl, session};

pub use harness_agent::{acp, backends, config, history, mcp, primer, settings, tools, usage};
pub use harness_core::{permission, proxy_proto, rpc};

/// Signed self-update primitives (F8/R9).
pub mod update {
    pub use harness_core::update::*;
}


pub mod fleet {
    pub use harness_agent::fleet::*;

    #[cfg(feature = "server")]
    pub use ::server::fleet::{
        AdminCore, audit, inventory, registry, runbooks, server, task_history, tokens,
    };
    #[cfg(all(unix, feature = "shell-pty"))]
    pub use ::worker::fleet::pty;
    #[cfg(feature = "worker")]
    pub use ::worker::fleet::worker;
}

#[cfg(feature = "worker")]
pub use worker::{cli as worker_cli, install as worker_install, policy_cli as worker_policy_cli};

pub mod tls {
    pub use harness_core::tls::*;
    #[cfg(feature = "server")]
    pub use server::tls::generate_self_signed_cert;
}
