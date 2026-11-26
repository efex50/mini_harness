#[cfg(feature = "server")]
pub mod audit;
pub mod ctl;
#[cfg(feature = "server")]
pub mod inventory;
pub mod proto;
#[cfg(feature = "server")]
pub mod registry;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "server")]
pub mod tokens;
#[cfg(feature = "worker")]
pub mod worker;

#[cfg(feature = "server")]
pub use server::AdminCore;
