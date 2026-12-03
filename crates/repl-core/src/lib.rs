//! Sans-IO core of the interactive REPL, shared by the terminal and Neovim frontends.
//!
//! [`ReplCore::handle`] takes a [`CoreInput`] and returns the [`Effect`]s a driver must carry out.
//! Nothing in this crate touches the terminal. The only file I/O lives in the explicit helpers
//! [`lock`], [`confiner`] and [`record`], which the core state machine never calls.
#![deny(clippy::print_stdout, clippy::print_stderr)]

pub mod api;
pub mod approval;
pub mod confiner;
pub mod core;
pub mod lock;
pub mod record;
pub mod reducer;
pub mod slash;

pub use self::core::{CoreSnapshot, CoreState, ReplCore};
pub use api::*;
pub use approval::{ApprovalError, ApprovalQueue, ApprovalView, sha256_hex};
pub use confiner::{ConfineError, ConfinedPath, PathConfiner};
pub use lock::{LockError, LockHolder, SessionLock};
pub use record::{EventRecorder, RecordedEvent, export_cast, read_recording};
pub use reducer::TranscriptReducer;
pub use slash::{
    Completion, CompletionItem, CompletionProvider, ParsedSlash, SLASH_COMMANDS, SlashCompleter,
    SlashSpec, parse_slash,
};
