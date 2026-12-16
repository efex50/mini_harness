//! Public wire DTOs shared by the server, the Rust client and the Neovim bridge.
//!
//! This crate is deliberately tiny (`serde` + `serde_json` only) and must never be a dependency
//! of `harness-core`, `worker` or `worker-lite`: it carries the *public* JSON shape of server
//! views, not persistence types, auth logic or secret-bearing one-shot responses.

pub mod fleet_alert;
pub mod main_events;
pub mod tokens;
