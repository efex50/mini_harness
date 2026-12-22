//! Dynamic Telegram ACL (`<data>/telegram/acl.json`) and one-time channel tokens.
//!
//! Security contract:
//! - Static `serve.toml` users and chats ALWAYS win; the file can neither demote nor delete them.
//! - Effective level is `min(chat cap, user role)`; a DM has an `Admin` chat cap.
//! - Fail closed: a file that is corrupt, a symlink, group/world accessible, foreign owned or of
//!   an unknown version is ignored (static configuration only) and never overwritten.
//! - Authority follows the numeric `user_id`; a `@username` is only used to find the account
//!   that then has to be confirmed by an admin.
//! - Channel tokens live in memory only, as SHA-256 hashes.
//! - User tokens survive restarts: an [`Binding::Invite`] entry in the ACL holds only the SHA-256
//!   hash. It authorizes nothing; consuming it atomically yields a `Viewer`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harness_core::sync::lock_or_recover;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::fleet::proto::constant_time_eq;
use crate::fleet::tokens::AdminLevel;
use crate::telegram::config::{ChatRole, TelegramChatRule, TelegramConfig};

pub const ACL_VERSION: u32 = 1;
pub const ACL_DIR: &str = "telegram";
pub const ACL_FILE_NAME: &str = "acl.json";
pub(crate) const ACL_MAX_BYTES: u64 = 1024 * 1024;

pub const PENDING_TTL_SECS: u64 = 24 * 60 * 60;
pub const CLAIM_TTL_SECS: u64 = 15 * 60;

pub const CHANNEL_TOKEN_PREFIX: &str = "mhc_";
pub const CHANNEL_TOKEN_TTL: Duration = Duration::from_secs(10 * 60);
pub const MAX_TOKENS_PER_ADMIN: usize = 3;
pub const MAX_TOKENS_TOTAL: usize = 16;

pub const USER_TOKEN_PREFIX: &str = "mhu_";
pub const USER_TOKEN_TTL_SECS: u64 = 24 * 60 * 60;
pub const MAX_USER_TOKENS_PER_ADMIN: usize = 10;
pub const MAX_USER_TOKENS_TOTAL: usize = 32;

/// Upper bound of what a dynamically registered chat may do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatCap {
    Admin,
    #[default]
    Operator,
    /// Outbound alerts only.
    Notify,
}

impl ChatCap {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Operator => "operator",
            Self::Notify => "notify",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "admin" => Some(Self::Admin),
            "operator" => Some(Self::Operator),
            "notify" => Some(Self::Notify),
            _ => None,
        }
    }

    /// `None`: the chat accepts no inbound commands.
    pub fn level(self) -> Option<AdminLevel> {
        match self {
            Self::Admin => Some(AdminLevel::Admin),
            Self::Operator => Some(AdminLevel::Operator),
            Self::Notify => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatEntry {
    #[serde(default)]
    pub cap: ChatCap,
    /// Display only.
    #[serde(default)]
    pub title: String,
    pub registered_by: i64,
    pub registered_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    Viewer,
    Operator,
    Admin,
}

impl UserRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "viewer" => Some(Self::Viewer),
            "operator" => Some(Self::Operator),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub fn level(self) -> AdminLevel {
        match self {
            Self::Viewer => AdminLevel::Viewer,
            Self::Operator => AdminLevel::Operator,
            Self::Admin => AdminLevel::Admin,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Binding {
    /// Waiting for the owner of the username to write to the bot.
    Pending {
        username_lc: String,
        expires_at: u64,
    },
    /// Waiting for the adding admin's confirmation.
    Claimed {
        username_lc: String,
        user_id: i64,
        expires_at: u64,
    },
    Bound {
        user_id: i64,
        bound_at: u64,
    },
    /// An unused single-use user token. The entry's `added_by` is the issuer and its
    /// `display_name` the label.
    Invite {
        /// Public handle for listing and revoking; unrelated to the token.
        invite_id: String,
        /// Lowercase hex SHA-256 of the token.
        token_sha256: String,
        expires_at: u64,
    },
}

impl Binding {
    pub(crate) fn user_id(&self) -> Option<i64> {
        match self {
            Self::Pending { .. } | Self::Invite { .. } => None,
            Self::Claimed { user_id, .. } | Self::Bound { user_id, .. } => Some(*user_id),
        }
    }

    fn waiting_username(&self) -> Option<&str> {
        match self {
            Self::Pending { username_lc, .. } | Self::Claimed { username_lc, .. } => {
                Some(username_lc)
            }
            Self::Bound { .. } | Self::Invite { .. } => None,
        }
    }

    fn expired(&self, now: u64) -> bool {
        match self {
            Self::Pending { expires_at, .. }
            | Self::Claimed { expires_at, .. }
            | Self::Invite { expires_at, .. } => *expires_at <= now,
            Self::Bound { .. } => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserEntry {
    pub binding: Binding,
    pub role: UserRole,
    pub added_by: i64,
    pub added_at: u64,
    /// Never used to authorize anything.
    #[serde(default)]
    pub display_username: Option<String>,
    /// Sanitized display name (`first_name` + optional `last_name`). Never used to authorize anything.
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclFile {
    pub version: u32,
    #[serde(default)]
    pub chats: BTreeMap<i64, ChatEntry>,
    #[serde(default)]
    pub users: Vec<UserEntry>,
}

impl Default for AclFile {
    fn default() -> Self {
        Self {
            version: ACL_VERSION,
            chats: BTreeMap::new(),
            users: Vec::new(),
        }
    }
}

impl AclFile {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.version != ACL_VERSION {
            return Err(format!("unsupported acl version {}", self.version));
        }
        if self.chats.keys().any(|id| *id >= 0) {
            return Err("chat entries must be groups (negative id)".to_string());
        }
        let mut ids = std::collections::HashSet::new();
        for user in &self.users {
            if !matches!(user.binding, Binding::Bound { .. }) && user.role == UserRole::Admin {
                return Err("an unbound entry cannot have the admin role".to_string());
            }
            if let Some(id) = user.binding.user_id()
                && (id <= 0 || !ids.insert(id))
            {
                return Err("invalid or duplicate user id".to_string());
            }
            if let Some(name) = user.binding.waiting_username()
                && (!valid_username(name) || name.bytes().any(|b| b.is_ascii_uppercase()))
            {
                return Err("invalid pending username".to_string());
            }
            if let Binding::Invite {
                invite_id,
                token_sha256,
                ..
            } = &user.binding
                && (user.role != UserRole::Viewer
                    || invite_id.is_empty()
                    || token_sha256.len() != 64
                    || !token_sha256.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err("invalid user token entry".to_string());
            }
        }
        Ok(())
    }

    fn purge_expired(&mut self, now: u64) {
        self.users.retain(|u| !u.binding.expired(now));
    }
}

pub fn valid_username(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Who an `/allow-user` or `/revoke-user` command names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserTarget {
    Id(i64),
    /// Lowercase, without `@`.
    Username(String),
}

impl UserTarget {
    pub fn parse(raw: &str) -> Result<Self, String> {
        if let Some(name) = raw.strip_prefix('@') {
            return valid_username(name)
                .then(|| Self::Username(name.to_ascii_lowercase()))
                .ok_or_else(|| "Invalid username.".to_string());
        }
        raw.parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .map(Self::Id)
            .ok_or_else(|| "Expected @username or a positive numeric user id.".to_string())
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Id(id) => id.to_string(),
            Self::Username(name) => format!("@{name}"),
        }
    }
}

/// Outcome metadata from revoking dynamic user entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokedUserInfo {
    pub count: usize,
    pub target_id: Option<i64>,
    pub role: UserRole,
}

/// A username that matched a pending entry and now needs the admin's confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub added_by: i64,
    pub username_lc: String,
    pub role: UserRole,
}

/// A freshly issued user token. `token` is shown once and never stored; no `Debug` on purpose.
pub struct IssuedUserToken {
    pub token: String,
    pub id: String,
    pub label: Option<String>,
    pub expires_at: u64,
}

/// An outstanding user token, without any secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserTokenInfo {
    pub id: String,
    pub label: Option<String>,
    pub created_by: i64,
    pub expires_at: u64,
}

impl UserTokenInfo {
    fn from_entry(entry: &UserEntry) -> Option<Self> {
        match &entry.binding {
            Binding::Invite {
                invite_id,
                expires_at,
                ..
            } => Some(Self {
                id: invite_id.clone(),
                label: entry.display_name.clone(),
                created_by: entry.added_by,
                expires_at: *expires_at,
            }),
            _ => None,
        }
    }
}

/// A consumed user token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activation {
    pub token_id: String,
    pub label: Option<String>,
    pub issued_by: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivateError {
    /// Unknown, expired, used or revoked, or its issuer is no longer an admin.
    Invalid,
    AlreadyActive,
    /// Nothing was granted and the token is still usable.
    Persist(String),
}

struct ChannelToken {
    hash: [u8; 32],
    cap: ChatCap,
    creator_user_id: i64,
    expires_at: Instant,
}

/// Outcome of presenting a channel token. A matching token is consumed in every case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOutcome {
    Accepted { cap: ChatCap },
    BurnedByUnauthorized { creator_user_id: i64 },
    Invalid,
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, data).as_ref());
    out
}

fn sha256_hex(token: &str) -> String {
    sha256(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "system random generator failed".to_string())?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// One-time `mhc_` tokens. Memory only: a restart invalidates all of them.
#[derive(Default)]
pub struct ChannelTokenStore {
    inner: Mutex<Vec<ChannelToken>>,
}

impl ChannelTokenStore {
    pub fn issue(&self, cap: ChatCap, creator: i64, now: Instant) -> Result<String, String> {
        let token = format!("{CHANNEL_TOKEN_PREFIX}{}", random_hex(16)?);
        let mut inner = lock_or_recover(&self.inner, "telegram channel tokens");
        inner.retain(|t| t.expires_at > now);
        let own = inner
            .iter()
            .filter(|t| t.creator_user_id == creator)
            .count();
        if own >= MAX_TOKENS_PER_ADMIN || inner.len() >= MAX_TOKENS_TOTAL {
            return Err("Too many unused channel tokens; wait for one to expire.".to_string());
        }
        inner.push(ChannelToken {
            hash: sha256(token.as_bytes()),
            cap,
            creator_user_id: creator,
            expires_at: now + CHANNEL_TOKEN_TTL,
        });
        Ok(token)
    }

    pub fn consume(&self, token: &str, user_id: i64, now: Instant) -> TokenOutcome {
        let hash = sha256(token.as_bytes());
        let mut inner = lock_or_recover(&self.inner, "telegram channel tokens");
        inner.retain(|t| t.expires_at > now);
        let mut found = None;
        // No early exit: every entry is compared.
        for (idx, entry) in inner.iter().enumerate() {
            if constant_time_eq(&entry.hash, &hash) {
                found = Some(idx);
            }
        }
        let Some(idx) = found else {
            return TokenOutcome::Invalid;
        };
        let entry = inner.remove(idx);
        if entry.creator_user_id == user_id {
            TokenOutcome::Accepted { cap: entry.cap }
        } else {
            TokenOutcome::BurnedByUnauthorized {
                creator_user_id: entry.creator_user_id,
            }
        }
    }
}

/// The dynamic ACL. Every authority query also takes the live static [`TelegramConfig`].
#[derive(Default)]
pub struct TelegramAcl {
    file: Mutex<AclFile>,
    pub tokens: ChannelTokenStore,
    path: Option<PathBuf>,
    db: Option<Arc<crate::db::ServerDb>>,
    load_error: Option<String>,
}

impl TelegramAcl {
    pub fn load(data_dir: Option<&Path>) -> Self {
        if let Some(dir) = data_dir {
            match crate::db::ServerDb::existing_for_data_dir(dir) {
                Ok(Some(db)) => return Self::load_with_db(data_dir, db),
                Ok(None) => {}
                Err(err) => {
                    return Self {
                        file: Mutex::new(AclFile::default()),
                        tokens: ChannelTokenStore::default(),
                        path: Some(dir.join(ACL_DIR).join(ACL_FILE_NAME)),
                        db: None,
                        load_error: Some(format!("{err:#}")),
                    };
                }
            }
        }
        let path = data_dir.map(|d| d.join(ACL_DIR).join(ACL_FILE_NAME));
        let (file, load_error) = match path.as_deref().map(read_acl) {
            None | Some(Ok(None)) => (AclFile::default(), None),
            Some(Ok(Some(file))) => (file, None),
            Some(Err(err)) => (AclFile::default(), Some(err)),
        };
        Self {
            file: Mutex::new(file),
            tokens: ChannelTokenStore::default(),
            path,
            db: None,
            load_error,
        }
    }

    pub fn load_with_db(data_dir: Option<&Path>, db: Arc<crate::db::ServerDb>) -> Self {
        let path = data_dir.map(|d| d.join(ACL_DIR).join(ACL_FILE_NAME));
        let (file, load_error) = match db.load_telegram_acl() {
            Ok(file) => (file, None),
            Err(err) => (AclFile::default(), Some(format!("{err:#}"))),
        };
        Self {
            file: Mutex::new(file),
            tokens: ChannelTokenStore::default(),
            path,
            db: Some(db),
            load_error,
        }
    }

    /// Why the file was ignored, if it was.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AclFile> {
        lock_or_recover(&self.file, "telegram acl")
    }

    pub fn snapshot(&self, now: u64) -> AclFile {
        let mut file = self.lock().clone();
        file.purge_expired(now);
        file
    }

    pub fn is_static_chat(cfg: &TelegramConfig, chat_id: i64) -> bool {
        cfg.chats.iter().any(|c| c.id == chat_id)
    }

    pub fn dynamic_chat_cap(&self, cfg: &TelegramConfig, chat_id: i64) -> Option<ChatCap> {
        if Self::is_static_chat(cfg, chat_id) {
            return None;
        }
        self.lock().chats.get(&chat_id).map(|c| c.cap)
    }

    pub fn is_registered_chat(&self, cfg: &TelegramConfig, chat_id: i64) -> bool {
        Self::is_static_chat(cfg, chat_id) || self.dynamic_chat_cap(cfg, chat_id).is_some()
    }

    /// Role and display name of a bound, non-static user.
    pub fn dynamic_user(&self, cfg: &TelegramConfig, user_id: i64) -> Option<(UserRole, String)> {
        if cfg.find_user(user_id).is_some() {
            return None;
        }
        self.lock().users.iter().find_map(|u| match u.binding {
            Binding::Bound { user_id: id, .. } if id == user_id => Some((
                u.role,
                u.display_username
                    .clone()
                    .or_else(|| u.display_name.clone())
                    .unwrap_or_else(|| format!("tg:{user_id}")),
            )),
            _ => None,
        })
    }

    pub fn user_role(&self, cfg: &TelegramConfig, user_id: i64) -> Option<UserRole> {
        if cfg.find_user(user_id).is_some() {
            return Some(UserRole::Admin);
        }
        self.dynamic_user(cfg, user_id).map(|(role, _)| role)
    }

    /// Dynamic users (operator or higher) who may tap buttons posted to `chat_id`, in addition
    /// to the static ones. In dynamically registered groups static users are included too.
    pub fn extra_button_users(&self, cfg: &TelegramConfig, chat_id: i64) -> Vec<i64> {
        let bound: Vec<i64> = self
            .lock()
            .users
            .iter()
            .filter(|u| u.role >= UserRole::Operator)
            .filter_map(|u| match u.binding {
                Binding::Bound { user_id, .. } if cfg.find_user(user_id).is_none() => Some(user_id),
                _ => None,
            })
            .collect();
        if chat_id > 0 {
            return bound.into_iter().filter(|id| *id == chat_id).collect();
        }
        if Self::is_static_chat(cfg, chat_id) {
            let listed = |id: &i64| {
                cfg.chats
                    .iter()
                    .any(|c| c.id == chat_id && c.role == ChatRole::Admin && c.users.contains(id))
            };
            return bound.into_iter().filter(listed).collect();
        }
        match self.dynamic_chat_cap(cfg, chat_id) {
            Some(cap) if cap.level().is_some() => {
                cfg.users.iter().map(|u| u.id).chain(bound).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Dynamically registered `notify` chats, shaped like static outbound-only rules.
    pub fn notify_chats(&self, cfg: &TelegramConfig) -> Vec<TelegramChatRule> {
        self.lock()
            .chats
            .iter()
            .filter(|(id, c)| c.cap == ChatCap::Notify && !Self::is_static_chat(cfg, **id))
            .map(|(id, _)| TelegramChatRule {
                id: *id,
                thread_id: None,
                role: ChatRole::Notify,
                users: Vec::new(),
                events: Vec::new(),
                approvals: false,
            })
            .collect()
    }

    fn require_admin(&self, cfg: &TelegramConfig, by: i64) -> Result<(), String> {
        match self.user_role(cfg, by) {
            Some(UserRole::Admin) => Ok(()),
            _ => Err("Only an admin may change the access list.".to_string()),
        }
    }

    fn ensure_writable(&self) -> Result<(), String> {
        if self.load_error.is_some() {
            return Err(
                "The ACL file could not be trusted; fix or remove it and restart.".to_string(),
            );
        }
        Ok(())
    }

    fn persist(&self, file: &AclFile) -> Result<(), String> {
        if let Some(ref db) = self.db {
            return db
                .save_telegram_acl(file)
                .map_err(|e| format!("Could not save the access list: {e:#}"));
        }
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| "No data directory: the access list cannot be saved.".to_string())?;
        write_acl(path, file).map_err(|e| format!("Could not save the access list: {e}"))
    }

    /// Applies a change that is committed only once it is on disk (grants).
    fn mutate<T>(
        &self,
        now: u64,
        change: impl FnOnce(&mut AclFile) -> Result<T, String>,
    ) -> Result<T, String> {
        self.ensure_writable()?;
        let mut guard = self.lock();
        let mut next = guard.clone();
        next.purge_expired(now);
        let out = change(&mut next)?;
        self.persist(&next)?;
        *guard = next;
        Ok(out)
    }

    /// Applies a removal in memory even when saving it fails.
    fn restrict<T>(
        &self,
        now: u64,
        change: impl FnOnce(&mut AclFile) -> Result<T, String>,
    ) -> Result<T, String> {
        self.ensure_writable()?;
        let mut guard = self.lock();
        let mut next = guard.clone();
        next.purge_expired(now);
        let out = change(&mut next)?;
        *guard = next;
        self.persist(&guard)
            .map_err(|e| format!("Removed until restart only. {e}"))?;
        Ok(out)
    }

    pub fn register_chat(
        &self,
        cfg: &TelegramConfig,
        chat_id: i64,
        title: &str,
        cap: ChatCap,
        by: i64,
        now: u64,
    ) -> Result<(), String> {
        self.require_admin(cfg, by)?;
        if chat_id >= 0 {
            return Err("Only groups can be registered.".to_string());
        }
        if Self::is_static_chat(cfg, chat_id) {
            return Err("This chat is configured in serve.toml.".to_string());
        }
        self.mutate(now, |file| {
            file.chats.insert(
                chat_id,
                ChatEntry {
                    cap,
                    title: title.chars().take(128).collect(),
                    registered_by: by,
                    registered_at: now,
                },
            );
            Ok(())
        })
    }

    pub fn revoke_chat(
        &self,
        cfg: &TelegramConfig,
        chat_id: i64,
        by: i64,
        now: u64,
    ) -> Result<(), String> {
        self.require_admin(cfg, by)?;
        if Self::is_static_chat(cfg, chat_id) {
            return Err("This chat is configured in serve.toml and cannot be revoked.".to_string());
        }
        self.restrict(now, |file| {
            file.chats
                .remove(&chat_id)
                .map(|_| ())
                .ok_or_else(|| "No such registered chat.".to_string())
        })
    }

    /// Allows a user by numeric ID, storing optional sanitized `display_name` and `username`.
    #[allow(clippy::too_many_arguments)]
    pub fn allow_user_by_id(
        &self,
        cfg: &TelegramConfig,
        id: i64,
        role: UserRole,
        by: i64,
        now: u64,
        display_name: Option<&str>,
        username: Option<&str>,
    ) -> Result<(), String> {
        self.require_admin(cfg, by)?;
        let by_static = cfg.find_user(by).is_some();
        if id <= 0 {
            return Err("User ids are positive.".to_string());
        }
        if cfg.find_user(id).is_some() {
            return Err("This user is configured in serve.toml.".to_string());
        }
        let clean_name = display_name
            .and_then(|raw| crate::telegram::acl_target::sanitize_display_name(raw, None));
        let clean_username = username
            .map(str::trim)
            .map(|s| s.strip_prefix('@').unwrap_or(s))
            .filter(|u| valid_username(u))
            .map(|u| u.to_ascii_lowercase());
        self.mutate(now, |file| {
            let was_admin = file
                .users
                .iter()
                .any(|u| u.binding.user_id() == Some(id) && u.role == UserRole::Admin);
            if (role == UserRole::Admin || was_admin) && !by_static {
                return Err(
                    "Only a serve.toml admin may grant or change the admin role.".to_string(),
                );
            }
            let existing = file.users.iter().find(|u| u.binding.user_id() == Some(id));
            let final_username = clean_username
                .clone()
                .or_else(|| existing.and_then(|u| u.display_username.clone()));
            let final_name = clean_name
                .clone()
                .or_else(|| existing.and_then(|u| u.display_name.clone()));
            file.users.retain(|u| u.binding.user_id() != Some(id));
            file.users.push(UserEntry {
                binding: Binding::Bound {
                    user_id: id,
                    bound_at: now,
                },
                role,
                added_by: by,
                added_at: now,
                display_username: final_username,
                display_name: final_name,
            });
            Ok(())
        })
    }

    /// A numeric id is bound at once; a username starts as `Pending`.
    pub fn allow_user(
        &self,
        cfg: &TelegramConfig,
        target: &UserTarget,
        role: UserRole,
        by: i64,
        now: u64,
    ) -> Result<(), String> {
        match target {
            UserTarget::Id(id) => self.allow_user_by_id(cfg, *id, role, by, now, None, None),
            UserTarget::Username(name) => {
                self.require_admin(cfg, by)?;
                if role == UserRole::Admin {
                    return Err(
                        "A @username can be at most operator; use the numeric id for admin."
                            .to_string(),
                    );
                }
                self.mutate(now, |file| {
                    file.users
                        .retain(|u| u.binding.waiting_username() != Some(name.as_str()));
                    file.users.push(UserEntry {
                        binding: Binding::Pending {
                            username_lc: name.clone(),
                            expires_at: now.saturating_add(PENDING_TTL_SECS),
                        },
                        role,
                        added_by: by,
                        added_at: now,
                        display_username: Some(name.clone()),
                        display_name: None,
                    });
                    Ok(())
                })
            }
        }
    }

    /// Returns how many entries were removed.
    pub fn revoke_user(
        &self,
        cfg: &TelegramConfig,
        target: &UserTarget,
        by: i64,
        now: u64,
    ) -> Result<usize, String> {
        self.revoke_user_with_info(cfg, target, by, now)
            .map(|info| info.count)
    }

    /// Removes matching dynamic user entries and returns metadata for auditing.
    pub fn revoke_user_with_info(
        &self,
        cfg: &TelegramConfig,
        target: &UserTarget,
        by: i64,
        now: u64,
    ) -> Result<RevokedUserInfo, String> {
        self.require_admin(cfg, by)?;
        if let UserTarget::Id(id) = target {
            if *id == by {
                return Err("You cannot revoke your own access.".to_string());
            }
            if cfg.find_user(*id).is_some() {
                return Err("serve.toml users cannot be revoked here.".to_string());
            }
        }
        let by_static = cfg.find_user(by).is_some();
        self.restrict(now, |file| {
            let matches = |u: &UserEntry| match target {
                UserTarget::Id(id) => u.binding.user_id() == Some(*id),
                UserTarget::Username(name) => {
                    u.binding.waiting_username() == Some(name.as_str())
                        || u.display_username
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case(name))
                }
            };
            let count = file.users.iter().filter(|u| matches(u)).count();
            if count == 0 {
                return Err("No such user in the access list.".to_string());
            }
            if file
                .users
                .iter()
                .any(|u| matches(u) && u.binding.user_id() == Some(by))
            {
                return Err("You cannot revoke your own access.".to_string());
            }
            if !by_static
                && file
                    .users
                    .iter()
                    .any(|u| matches(u) && u.role == UserRole::Admin)
            {
                return Err("Only a serve.toml admin may revoke an admin.".to_string());
            }
            let first = file.users.iter().find(|u| matches(u));
            let target_id = first.and_then(|u| u.binding.user_id()).or(match target {
                UserTarget::Id(id) => Some(*id),
                UserTarget::Username(_) => None,
            });
            let role = first.map_or(UserRole::Viewer, |u| u.role);
            file.users.retain(|u| !matches(u));
            Ok(RevokedUserInfo {
                count,
                target_id,
                role,
            })
        })
    }

    /// Issues a single-use token that binds its first presenter as a `Viewer`.
    pub fn issue_user_token(
        &self,
        cfg: &TelegramConfig,
        label: Option<&str>,
        by: i64,
        now: u64,
    ) -> Result<IssuedUserToken, String> {
        self.require_admin(cfg, by)?;
        let token = format!("{USER_TOKEN_PREFIX}{}", random_hex(16)?);
        let id = random_hex(4)?;
        let label =
            label.and_then(|raw| crate::telegram::acl_target::sanitize_display_name(raw, None));
        let expires_at = now.saturating_add(USER_TOKEN_TTL_SECS);
        let entry = UserEntry {
            binding: Binding::Invite {
                invite_id: id.clone(),
                token_sha256: sha256_hex(&token),
                expires_at,
            },
            role: UserRole::Viewer,
            added_by: by,
            added_at: now,
            display_username: None,
            display_name: label.clone(),
        };
        self.mutate(now, |file| {
            let invites = || {
                file.users
                    .iter()
                    .filter(|u| matches!(u.binding, Binding::Invite { .. }))
            };
            if invites().count() >= MAX_USER_TOKENS_TOTAL
                || invites().filter(|u| u.added_by == by).count() >= MAX_USER_TOKENS_PER_ADMIN
            {
                return Err("Too many unused user tokens; revoke one first.".to_string());
            }
            file.users.push(entry);
            Ok(())
        })?;
        Ok(IssuedUserToken {
            token,
            id,
            label,
            expires_at,
        })
    }

    /// Outstanding (unused, unexpired) user tokens.
    pub fn user_tokens(&self, now: u64) -> Vec<UserTokenInfo> {
        self.snapshot(now)
            .users
            .iter()
            .filter_map(UserTokenInfo::from_entry)
            .collect()
    }

    pub fn revoke_user_token(
        &self,
        cfg: &TelegramConfig,
        id: &str,
        by: i64,
        now: u64,
    ) -> Result<UserTokenInfo, String> {
        self.require_admin(cfg, by)?;
        self.restrict(now, |file| {
            let (idx, info) = file
                .users
                .iter()
                .enumerate()
                .find_map(|(idx, u)| {
                    UserTokenInfo::from_entry(u)
                        .filter(|t| t.id == id)
                        .map(|t| (idx, t))
                })
                .ok_or_else(|| "No such outstanding token.".to_string())?;
            file.users.remove(idx);
            Ok(info)
        })
    }

    /// Consumes `token` and binds `user_id` as a `Viewer`. Check, bind and removal happen under
    /// one lock and are committed only once saved, so a token works at most once and a failed
    /// save neither grants access nor uses it up.
    pub fn activate_user(
        &self,
        cfg: &TelegramConfig,
        token: &str,
        user_id: i64,
        telegram_name: Option<&str>,
        username: Option<&str>,
        now: u64,
    ) -> Result<Activation, ActivateError> {
        if user_id <= 0 || !token.starts_with(USER_TOKEN_PREFIX) {
            return Err(ActivateError::Invalid);
        }
        if cfg.find_user(user_id).is_some() {
            return Err(ActivateError::AlreadyActive);
        }
        let hash = sha256_hex(token);
        let username = username
            .filter(|u| valid_username(u))
            .map(str::to_ascii_lowercase);
        let mut refused = None;
        let result =
            self.mutate(now, |file| {
                let mut refuse = |why: ActivateError| {
                    refused = Some(why);
                    String::new()
                };
                if file.users.iter().any(
                    |u| matches!(u.binding, Binding::Bound { user_id: id, .. } if id == user_id),
                ) {
                    return Err(refuse(ActivateError::AlreadyActive));
                }
                let mut found = None;
                // No early exit: every entry is compared.
                for (idx, u) in file.users.iter().enumerate() {
                    if let Binding::Invite { token_sha256, .. } = &u.binding
                        && constant_time_eq(token_sha256.as_bytes(), hash.as_bytes())
                    {
                        found = Some(idx);
                    }
                }
                let Some(idx) = found else {
                    return Err(refuse(ActivateError::Invalid));
                };
                let issuer = file.users[idx].added_by;
                let issuer_is_admin = cfg.find_user(issuer).is_some()
                || file.users.iter().any(|u| {
                    u.role == UserRole::Admin
                        && matches!(u.binding, Binding::Bound { user_id: id, .. } if id == issuer)
                });
                if !issuer_is_admin {
                    return Err(refuse(ActivateError::Invalid));
                }
                let invite = file.users.remove(idx);
                let Binding::Invite { invite_id, .. } = invite.binding else {
                    return Err(refuse(ActivateError::Invalid));
                };
                // Drops an unconfirmed @username claim of the same account.
                file.users.retain(|u| u.binding.user_id() != Some(user_id));
                file.users.push(UserEntry {
                    binding: Binding::Bound {
                        user_id,
                        bound_at: now,
                    },
                    role: UserRole::Viewer,
                    added_by: issuer,
                    added_at: now,
                    display_username: username,
                    display_name: invite
                        .display_name
                        .clone()
                        .or_else(|| telegram_name.map(str::to_string)),
                });
                Ok(Activation {
                    token_id: invite_id,
                    label: invite.display_name,
                    issued_by: issuer,
                })
            });
        result.map_err(|e| refused.unwrap_or(ActivateError::Persist(e)))
    }

    /// `Pending` -> `Claimed` for the account currently holding `username`.
    pub fn claim(
        &self,
        cfg: &TelegramConfig,
        username: &str,
        user_id: i64,
        now: u64,
    ) -> Option<Claim> {
        if user_id <= 0 || cfg.find_user(user_id).is_some() {
            return None;
        }
        let name = username.to_ascii_lowercase();
        let pending = |u: &UserEntry| {
            matches!(&u.binding, Binding::Pending { username_lc, expires_at }
                if *username_lc == name && *expires_at > now)
        };
        // Cheap check first: most messages from strangers match nothing.
        if !self.lock().users.iter().any(pending) {
            return None;
        }
        self.mutate(now, |file| {
            if file
                .users
                .iter()
                .any(|u| u.binding.user_id() == Some(user_id))
            {
                return Err("account already listed".to_string());
            }
            let entry = file
                .users
                .iter_mut()
                .find(|u| pending(u))
                .ok_or_else(|| "no pending entry".to_string())?;
            entry.binding = Binding::Claimed {
                username_lc: name.clone(),
                user_id,
                expires_at: now.saturating_add(CLAIM_TTL_SECS),
            };
            Ok(Claim {
                added_by: entry.added_by,
                username_lc: name.clone(),
                role: entry.role,
            })
        })
        .ok()
    }

    /// `Claimed` -> `Bound`, only by the admin who added the entry.
    pub fn confirm_binding(
        &self,
        cfg: &TelegramConfig,
        user_id: i64,
        username_lc: &str,
        by: i64,
        now: u64,
    ) -> Result<UserRole, String> {
        self.require_admin(cfg, by)?;
        self.mutate(now, |file| {
            let entry = file
                .users
                .iter_mut()
                .find(|u| {
                    u.added_by == by
                        && matches!(&u.binding, Binding::Claimed { username_lc: n, user_id: id, .. }
                            if n == username_lc && *id == user_id)
                })
                .ok_or_else(|| "This request expired or was withdrawn.".to_string())?;
            entry.binding = Binding::Bound {
                user_id,
                bound_at: now,
            };
            Ok(entry.role)
        })
    }

    pub fn reject_binding(
        &self,
        user_id: i64,
        username_lc: &str,
        by: i64,
        now: u64,
    ) -> Result<(), String> {
        self.restrict(now, |file| {
            file.users.retain(|u| {
                !(u.added_by == by
                    && matches!(&u.binding, Binding::Claimed { username_lc: n, user_id: id, .. }
                        if n == username_lc && *id == user_id))
            });
            Ok(())
        })
    }
}

/// `Ok(None)`: no file yet.
fn read_acl(path: &Path) -> Result<Option<AclFile>, String> {
    if let Some(dir) = path.parent()
        && dir
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err("acl directory is a symlink".to_string());
    }
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot stat acl file: {err}")),
    };
    if !meta.file_type().is_file() {
        return Err("acl path is not a regular file".to_string());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("cannot open acl file: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat acl file: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if meta.mode() & 0o077 != 0 || meta.uid() != uid {
            return Err("acl file must be owned by the server user with mode 0600".to_string());
        }
    }
    if !meta.is_file() || meta.len() > ACL_MAX_BYTES {
        return Err("acl file is not a regular file of acceptable size".to_string());
    }
    let mut raw = Vec::new();
    file.take(ACL_MAX_BYTES)
        .read_to_end(&mut raw)
        .map_err(|e| format!("cannot read acl file: {e}"))?;
    let acl: AclFile =
        serde_json::from_slice(&raw).map_err(|e| format!("invalid acl JSON: {e}"))?;
    acl.validate()?;
    Ok(Some(acl))
}

/// `0600` tmp file + fsync + rename + directory fsync.
fn write_acl(path: &Path, acl: &AclFile) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "acl path has no parent".to_string())?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|e| e.to_string())?;
    if dir
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err("acl directory is a symlink".to_string());
    }
    let bytes = serde_json::to_vec_pretty(acl).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!("{ACL_FILE_NAME}.tmp-{}", random_hex(8)?));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::config::TelegramUserRule;

    const ADMIN: i64 = 1111;
    const NOW: u64 = 1_700_000_000;

    fn cfg() -> TelegramConfig {
        TelegramConfig {
            users: vec![TelegramUserRule {
                id: ADMIN,
                name: "alice".to_string(),
            }],
            chats: vec![TelegramChatRule {
                id: ADMIN,
                thread_id: None,
                role: ChatRole::Admin,
                users: vec![],
                events: vec![],
                approvals: true,
            }],
            ..TelegramConfig::default()
        }
    }

    fn name(n: &str) -> UserTarget {
        UserTarget::Username(n.to_string())
    }

    #[test]
    fn token_is_single_use_and_creator_bound() {
        let store = ChannelTokenStore::default();
        let t0 = Instant::now();
        let token = store.issue(ChatCap::Operator, ADMIN, t0).unwrap();
        assert!(token.starts_with("mhc_") && token.len() == 36);
        assert_eq!(
            store.consume(&token, ADMIN, t0),
            TokenOutcome::Accepted {
                cap: ChatCap::Operator
            }
        );
        assert_eq!(store.consume(&token, ADMIN, t0), TokenOutcome::Invalid);

        // A stranger burns it: the creator cannot use it afterwards.
        let token = store.issue(ChatCap::Admin, ADMIN, t0).unwrap();
        assert_eq!(
            store.consume(&token, 9999, t0),
            TokenOutcome::BurnedByUnauthorized {
                creator_user_id: ADMIN
            }
        );
        assert_eq!(store.consume(&token, ADMIN, t0), TokenOutcome::Invalid);
    }

    #[test]
    fn token_expires_and_is_capped() {
        let store = ChannelTokenStore::default();
        let t0 = Instant::now();
        let token = store.issue(ChatCap::Notify, ADMIN, t0).unwrap();
        assert_eq!(
            store.consume(&token, ADMIN, t0 + CHANNEL_TOKEN_TTL),
            TokenOutcome::Invalid
        );
        for _ in 0..MAX_TOKENS_PER_ADMIN {
            store.issue(ChatCap::Operator, ADMIN, t0).unwrap();
        }
        assert!(store.issue(ChatCap::Operator, ADMIN, t0).is_err());
        let mut issued = MAX_TOKENS_PER_ADMIN;
        for creator in 1..20 {
            if store.issue(ChatCap::Operator, creator, t0).is_ok() {
                issued += 1;
            }
        }
        assert_eq!(issued, MAX_TOKENS_TOTAL);
        assert!(
            store
                .issue(ChatCap::Operator, ADMIN, t0 + CHANNEL_TOKEN_TTL)
                .is_ok()
        );
    }

    #[test]
    fn pending_claimed_bound_follows_user_id_not_username() {
        let dir = tempfile::tempdir().unwrap();
        let acl = TelegramAcl::load(Some(dir.path()));
        let cfg = cfg();
        assert!(
            acl.allow_user(&cfg, &name("x"), UserRole::Admin, ADMIN, NOW)
                .is_err()
        );
        acl.allow_user(&cfg, &name("x"), UserRole::Operator, ADMIN, NOW)
            .unwrap();
        // A static user holding the name cannot claim it.
        assert!(acl.claim(&cfg, "x", ADMIN, NOW).is_none());

        let claim = acl.claim(&cfg, "X", 50, NOW).unwrap();
        assert_eq!(claim.added_by, ADMIN);
        assert_eq!(acl.user_role(&cfg, 50), None, "claimed is not authorized");
        assert!(acl.claim(&cfg, "x", 51, NOW).is_none());
        assert!(acl.confirm_binding(&cfg, 51, "x", ADMIN, NOW).is_err());
        assert!(acl.confirm_binding(&cfg, 50, "x", 50, NOW).is_err());
        acl.confirm_binding(&cfg, 50, "x", ADMIN, NOW).unwrap();

        // Survives a reload; authority does not depend on the username any more.
        let acl = TelegramAcl::load(Some(dir.path()));
        assert!(acl.load_error().is_none());
        assert_eq!(acl.user_role(&cfg, 50), Some(UserRole::Operator));
        // Whoever takes the old username gets nothing.
        assert!(acl.claim(&cfg, "x", 51, NOW).is_none());
        assert_eq!(acl.user_role(&cfg, 51), None);

        acl.revoke_user(&cfg, &UserTarget::Id(50), ADMIN, NOW)
            .unwrap();
        assert_eq!(acl.user_role(&cfg, 50), None);
    }

    #[test]
    fn claim_and_pending_expire() {
        let dir = tempfile::tempdir().unwrap();
        let acl = TelegramAcl::load(Some(dir.path()));
        let cfg = cfg();
        acl.allow_user(&cfg, &name("y"), UserRole::Viewer, ADMIN, NOW)
            .unwrap();
        assert!(acl.claim(&cfg, "y", 60, NOW + PENDING_TTL_SECS).is_none());
        acl.claim(&cfg, "y", 60, NOW).unwrap();
        assert!(
            acl.confirm_binding(&cfg, 60, "y", ADMIN, NOW + CLAIM_TTL_SECS)
                .is_err()
        );
    }

    #[test]
    fn static_users_and_chats_are_protected() {
        let dir = tempfile::tempdir().unwrap();
        let acl = TelegramAcl::load(Some(dir.path()));
        let cfg = cfg();
        let me = UserTarget::Id(ADMIN);
        assert!(
            acl.allow_user(&cfg, &me, UserRole::Viewer, ADMIN, NOW)
                .is_err()
        );
        assert!(acl.revoke_user(&cfg, &me, ADMIN, NOW).is_err());
        assert!(acl.revoke_chat(&cfg, ADMIN, ADMIN, NOW).is_err());
        assert_eq!(acl.user_role(&cfg, ADMIN), Some(UserRole::Admin));

        // A dynamic admin can neither create nor remove admins.
        acl.allow_user(&cfg, &UserTarget::Id(70), UserRole::Admin, ADMIN, NOW)
            .unwrap();
        acl.allow_user(&cfg, &UserTarget::Id(71), UserRole::Admin, ADMIN, NOW)
            .unwrap();
        assert!(
            acl.allow_user(&cfg, &UserTarget::Id(72), UserRole::Admin, 70, NOW)
                .is_err()
        );
        assert!(
            acl.allow_user(&cfg, &UserTarget::Id(71), UserRole::Viewer, 70, NOW)
                .is_err()
        );
        assert!(acl.revoke_user(&cfg, &UserTarget::Id(71), 70, NOW).is_err());
        assert!(
            acl.allow_user(&cfg, &UserTarget::Id(73), UserRole::Operator, 70, NOW)
                .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_files_fail_closed_and_are_not_overwritten() {
        use std::os::unix::fs::PermissionsExt as _;
        let good = r#"{"version":1,"chats":{},"users":[{"binding":{"state":"bound","user_id":50,"bound_at":1},"role":"admin","added_by":1111,"added_at":1}]}"#;
        let pending_admin = r#"{"version":1,"users":[{"binding":{"state":"pending","username_lc":"x","expires_at":99999999999},"role":"admin","added_by":1111,"added_at":1}]}"#;
        let cfg = cfg();
        let cases: [(&str, u32); 4] = [
            ("{not json", 0o600),
            (good, 0o644),
            (r#"{"version":99}"#, 0o600),
            (pending_admin, 0o600),
        ];
        for (content, mode) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(ACL_DIR).join(ACL_FILE_NAME);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let acl = TelegramAcl::load(Some(dir.path()));
            assert!(acl.load_error().is_some(), "{content} {mode:o}");
            assert_eq!(acl.user_role(&cfg, 50), None);
            assert_eq!(acl.user_role(&cfg, ADMIN), Some(UserRole::Admin));
            assert!(
                acl.allow_user(&cfg, &UserTarget::Id(80), UserRole::Viewer, ADMIN, NOW)
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }

        // A symlink to an otherwise valid file is refused too.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        std::fs::write(&real, good).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::create_dir_all(dir.path().join(ACL_DIR)).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join(ACL_DIR).join(ACL_FILE_NAME)).unwrap();
        assert!(TelegramAcl::load(Some(dir.path())).load_error().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let acl = TelegramAcl::load(Some(dir.path()));
        acl.register_chat(&cfg(), -5, "ops", ChatCap::Operator, ADMIN, NOW)
            .unwrap();
        let path = dir.path().join(ACL_DIR).join(ACL_FILE_NAME);
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let reloaded = TelegramAcl::load(Some(dir.path()));
        assert_eq!(
            reloaded.dynamic_chat_cap(&cfg(), -5),
            Some(ChatCap::Operator)
        );
    }

    #[cfg(unix)]
    #[test]
    fn legacy_acl_without_display_name_deserializes_and_new_fields_round_trip() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ACL_DIR).join(ACL_FILE_NAME);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = r#"{"version":1,"chats":{},"users":[{"binding":{"state":"bound","user_id":50,"bound_at":1},"role":"operator","added_by":1111,"added_at":1,"display_username":"bob"}]}"#;
        std::fs::write(&path, legacy).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let acl = TelegramAcl::load(Some(dir.path()));
        assert!(acl.load_error().is_none(), "{:?}", acl.load_error());
        assert_eq!(
            acl.dynamic_user(&cfg(), 50),
            Some((UserRole::Operator, "bob".to_string()))
        );

        // Now add a username-less user with display_name and verify reload.
        acl.allow_user_by_id(
            &cfg(),
            60,
            UserRole::Viewer,
            ADMIN,
            NOW,
            Some("Alice\u{202E} Smith"),
            None,
        )
        .unwrap();
        let reloaded = TelegramAcl::load(Some(dir.path()));
        assert_eq!(
            reloaded.dynamic_user(&cfg(), 60),
            Some((UserRole::Viewer, "Alice Smith".to_string()))
        );
    }
}
