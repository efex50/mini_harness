// worker-lite (no `acp`) intentionally leaves some shared plumbing unused.
#![cfg_attr(not(feature = "acp"), allow(dead_code))]

pub mod cli;
pub mod desktop_consent;
pub mod fleet;
pub mod install;
pub mod inventory;
pub mod platform;
pub mod policy_cli;
pub mod update;

#[cfg(feature = "acp")]
pub use harness_agent::{acp, config, history, tools};
#[cfg(not(feature = "acp"))]
pub use harness_core::tools;
pub use harness_core::{inventory_detail, kvkk, permission, rpc, tls};
