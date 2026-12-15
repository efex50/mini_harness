use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

use crate::fleet::proto::{constant_time_eq, random_hex_secure};
pub use harness_wire::tokens::{AdminLevel, Role, TokenScope, TokenSource, TokenStatus, TokenView};

mod activation;
mod persist;
mod store;
mod types;
mod util;

pub use types::{
    AGENT_MAX_TOKEN_TTL_SECS, ActivationError, ActivationTokenInfo, ActivationTokenOpts,
    AuthIdentity, BindError, BindOutcome, CreateTokenOpts, CreatedToken, DEFAULT_ENROLL_TTL_SECS,
    EXPIRING_SOON_SECS, INTERNAL_ADMIN_AGENT_TOKEN_ID, INTERNAL_MAIN_AGENT_TOKEN_ID,
    LiveTokenGrant, MAX_ENROLL_TTL_SECS, MAX_TOKEN_TTL_SECS, MIN_ENROLL_TTL_SECS,
    MIN_TOKEN_TTL_SECS, READ_ONLY_TOOL_NAMES, SCOPE_ACTIONS, TokenRecord, TokenScopeExt,
    TokenStore, action_for_tool,
};
pub use util::{MIN_RECOMMENDED_SECRET_LEN, warn_if_weak_secret};

#[cfg(test)]
use persist::write_atomic_secure;
use persist::{resolve_token_store_path, verify_secure_file_permissions};
use types::{CliTokenEntry, PersistedStore, TokenStoreInner};
use util::{
    effective_status, now_secs, parse_managed_token, record_to_view, record_to_view_at, sha256_hex,
    validate_token_name,
};

#[cfg(test)]
mod tests;
