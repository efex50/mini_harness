#[cfg(feature = "server")]
pub mod audit;
pub mod ctl;
pub mod health;
#[cfg(any(feature = "server", feature = "worker"))]
pub mod identity;
#[cfg(feature = "server")]
pub mod inventory;
pub mod proto;
#[cfg(all(unix, feature = "shell-pty"))]
pub mod pty;
pub mod redact;
#[cfg(feature = "server")]
pub mod registry;
#[cfg(feature = "server")]
pub mod runbooks;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "server")]
pub mod task_history;
#[cfg(feature = "server")]
pub mod tokens;
#[cfg(feature = "worker")]
pub mod worker;

#[cfg(feature = "server")]
pub use server::AdminCore;
