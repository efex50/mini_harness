//! Configuration, validation, and runtime settings for the Telegram Bot API bridge.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::server_settings::ensure_private_file;

pub const DEFAULT_API_BASE: &str = "https://api.telegram.org";
pub const DEFAULT_MAX_SESSIONS: usize = 2;
pub const MAX_ALLOWED_SESSIONS: usize = 16;
pub const DEFAULT_APPROVAL_TTL_SECS: u64 = 120;
pub const MIN_APPROVAL_TTL_SECS: u64 = 10;
pub const MAX_APPROVAL_TTL_SECS: u64 = 3600;
/// Delay before auto-deleting resolved Telegram approval cards (`0` disables auto-delete).
pub const DEFAULT_APPROVAL_DELETE_AFTER_SECS: u64 = 10;
pub const MAX_APPROVAL_DELETE_AFTER_SECS: u64 = 3600;
pub const DEFAULT_POLL_TIMEOUT_SECS: u64 = 25;
pub const DEFAULT_COALESCE_WINDOW_SECS: u64 = 60;

/// Known alert/event names selectable in `TelegramChatRule::events`.
pub const KNOWN_EVENTS: &[&str] = &[
    "worker.offline",
    "task.failed",
    "disk.high",
    "token.expiring",
    "task.interrupted",
    "approval.requested",
    "enrollment.pending",
];

/// Role of an allowlisted Telegram chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    /// Interactive admin DM or ops group (commands, approvals, agent access).
    Admin,
    /// Strictly outbound-only alert channel/group (zero inbound commands or buttons).
    Notify,
}

impl ChatRole {
    pub fn as_str(self) -> &'static str {
        match self {
            ChatRole::Admin => "admin",
            ChatRole::Notify => "notify",
        }
    }
}

/// Transport mode for receiving Telegram updates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TelegramMode {
    #[default]
    Poll,
    Webhook,
}

impl TelegramMode {
    pub fn as_str(self) -> &'static str {
        match self {
            TelegramMode::Poll => "poll",
            TelegramMode::Webhook => "webhook",
        }
    }
}

/// Where the Telegram bot token was loaded from (for `GET /api/telegram` metadata only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    #[default]
    None,
    Env,
    CliFile,
    ConfigFile,
    Direct,
}

impl TokenSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenSource::None => "none",
            TokenSource::Env => "env",
            TokenSource::CliFile => "cli_file",
            TokenSource::ConfigFile => "config_file",
            TokenSource::Direct => "direct",
        }
    }
}

/// An explicitly allowlisted Telegram admin user (`from.id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramUserRule {
    pub id: i64,
    pub name: String,
}

/// An explicitly allowlisted Telegram chat (DM, group, supergroup, or forum topic).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramChatRule {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<i64>,
    pub role: ChatRole,
    /// Required non-empty for `Admin` group/supergroup chats (`id < 0`).
    #[serde(default)]
    pub users: Vec<i64>,
    /// Empty = subscribe to all alert events.
    #[serde(default)]
    pub events: Vec<String>,
    /// Always forced `false` for `Notify` chats.
    #[serde(default)]
    pub approvals: bool,
}

/// Non-secret Telegram configuration persisted in `settings.json` (never holds secrets).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelegramRuntimeSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub users: Option<Vec<TelegramUserRule>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chats: Option<Vec<TelegramChatRule>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_delete_after_secs: Option<u64>,
}

impl TelegramRuntimeSettings {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.users.is_none()
            && self.chats.is_none()
            && self.max_sessions.is_none()
            && self.approval_ttl_secs.is_none()
            && self.approval_delete_after_secs.is_none()
    }

    pub fn merge(&mut self, newer: &Self) {
        if newer.enabled.is_some() {
            self.enabled = newer.enabled;
        }
        if newer.users.is_some() {
            self.users = newer.users.clone();
        }
        if newer.chats.is_some() {
            self.chats = newer.chats.clone();
        }
        if newer.max_sessions.is_some() {
            self.max_sessions = newer.max_sessions;
        }
        if newer.approval_ttl_secs.is_some() {
            self.approval_ttl_secs = newer.approval_ttl_secs;
        }
        if newer.approval_delete_after_secs.is_some() {
            self.approval_delete_after_secs = newer.approval_delete_after_secs;
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(users) = &self.users {
            validate_users(users)?;
        }
        if let Some(chats) = &self.chats {
            let mut normalized = chats.clone();
            validate_and_normalize_chats(&mut normalized)?;
        }
        if let Some(max_sessions) = self.max_sessions {
            validate_max_sessions(max_sessions)?;
        }
        if let Some(ttl) = self.approval_ttl_secs {
            validate_approval_ttl(ttl)?;
        }
        if let Some(secs) = self.approval_delete_after_secs {
            validate_approval_delete_after(secs)?;
        }
        Ok(())
    }
}

/// `[telegram]` section parsed from `serve.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelegramFileConfig {
    pub route: Option<TelegramRoute>,
    pub enabled: Option<bool>,
    pub mode: Option<TelegramMode>,
    pub bot_token_file: Option<PathBuf>,
    pub webhook_secret_file: Option<PathBuf>,
    pub webhook_path_id: Option<String>,
    pub max_sessions: Option<usize>,
    pub approval_ttl_secs: Option<u64>,
    pub approval_delete_after_secs: Option<u64>,
    pub users: Vec<TelegramUserRule>,
    pub chats: Vec<TelegramChatRule>,
}

/// Resolved runtime configuration for [`crate::telegram::TelegramHub`].
#[derive(Clone)]
pub struct TelegramConfig {
    pub enabled: bool,
    pub mode: TelegramMode,
    pub bot_token: Option<String>,
    pub token_source: TokenSource,
    pub webhook_secret: Option<String>,
    pub webhook_path_id: Option<String>,
    pub api_base: String,
    pub users: Vec<TelegramUserRule>,
    pub chats: Vec<TelegramChatRule>,
    pub max_sessions: usize,
    pub approval_ttl_secs: u64,
    /// Delay in seconds before auto-deleting resolved approval cards (`0` disables auto-delete).
    pub approval_delete_after_secs: u64,
    pub data_dir: Option<PathBuf>,
    pub poll_timeout_secs: u64,
    pub coalesce_window_secs: u64,
    pub route: TelegramRoute,
    pub media_reader: MediaReaderConfig,
}

/// Where natural-language messages go. `Main` needs a running Main Agent, otherwise the
/// isolated Telegram admin session is used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TelegramRoute {
    #[default]
    Main,
    Admin,
}

/// Operator-chosen multimodal readers for media the Main Agent cannot take natively.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaReaderConfig {
    pub vision: Option<harness_agent::settings::TargetSpec>,
    pub audio: Option<harness_agent::settings::TargetSpec>,
}

impl fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramConfig")
            .field("enabled", &self.enabled)
            .field("mode", &self.mode)
            .field("bot_token", &self.bot_token.as_ref().map(|_| "bot***"))
            .field("token_source", &self.token_source)
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "webhook_path_id",
                &self.webhook_path_id.as_ref().map(|_| "[SET]"),
            )
            .field("api_base", &self.api_base)
            .field("users", &self.users)
            .field("chats", &self.chats)
            .field("max_sessions", &self.max_sessions)
            .field("approval_ttl_secs", &self.approval_ttl_secs)
            .field(
                "approval_delete_after_secs",
                &self.approval_delete_after_secs,
            )
            .field("data_dir", &self.data_dir)
            .field("poll_timeout_secs", &self.poll_timeout_secs)
            .field("coalesce_window_secs", &self.coalesce_window_secs)
            .finish()
    }
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: TelegramMode::Poll,
            bot_token: None,
            token_source: TokenSource::None,
            webhook_secret: None,
            webhook_path_id: None,
            api_base: DEFAULT_API_BASE.to_string(),
            users: Vec::new(),
            chats: Vec::new(),
            max_sessions: DEFAULT_MAX_SESSIONS,
            approval_ttl_secs: DEFAULT_APPROVAL_TTL_SECS,
            approval_delete_after_secs: DEFAULT_APPROVAL_DELETE_AFTER_SECS,
            data_dir: None,
            poll_timeout_secs: DEFAULT_POLL_TIMEOUT_SECS,
            coalesce_window_secs: DEFAULT_COALESCE_WINDOW_SECS,
            route: TelegramRoute::default(),
            media_reader: MediaReaderConfig::default(),
        }
    }
}

impl TelegramConfig {
    /// Validates and normalizes `self` in place.
    ///
    /// Security invariants enforced:
    /// - Group/supergroup chats (`id < 0`) with `role == Admin` MUST have non-empty `users`.
    /// - `Notify` chats ALWAYS have `approvals = false`.
    /// - Webhook mode (when enabled) requires a non-empty `webhook_secret` and `webhook_path_id`.
    pub fn validate_and_normalize(&mut self) -> anyhow::Result<()> {
        validate_users(&self.users)?;
        validate_and_normalize_chats(&mut self.chats)?;
        validate_max_sessions(self.max_sessions)?;
        validate_approval_ttl(self.approval_ttl_secs)?;
        validate_approval_delete_after(self.approval_delete_after_secs)?;
        if self.api_base.trim().is_empty() {
            bail!("telegram api_base cannot be empty");
        }
        if self.enabled
            && self
                .bot_token
                .as_deref()
                .is_none_or(|t| t.trim().is_empty())
        {
            bail!("telegram is enabled but no bot token is configured");
        }
        if self.enabled && self.mode == TelegramMode::Webhook {
            if self
                .webhook_secret
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                bail!("telegram webhook mode requires a webhook secret");
            }
            if self
                .webhook_path_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                bail!("telegram webhook mode requires a webhook_path_id");
            }
        }
        Ok(())
    }

    /// Looks up a chat rule by `(chat_id, thread_id)`, falling back to `(chat_id, None)`.
    pub fn find_chat(&self, chat_id: i64, thread_id: Option<i64>) -> Option<&TelegramChatRule> {
        if let Some(tid) = thread_id
            && let Some(exact) = self
                .chats
                .iter()
                .find(|c| c.id == chat_id && c.thread_id == Some(tid))
        {
            return Some(exact);
        }
        self.chats
            .iter()
            .find(|c| c.id == chat_id && c.thread_id.is_none())
    }

    pub fn find_user(&self, user_id: i64) -> Option<&TelegramUserRule> {
        self.users.iter().find(|u| u.id == user_id)
    }
}

pub fn validate_users(users: &[TelegramUserRule]) -> anyhow::Result<()> {
    let mut seen = std::collections::HashSet::new();
    for u in users {
        if u.id <= 0 {
            bail!("telegram user id {} must be a positive integer", u.id);
        }
        if u.name.trim().is_empty() || u.name.chars().count() > 64 {
            bail!("telegram user {} name must be 1..=64 characters", u.id);
        }
        if !seen.insert(u.id) {
            bail!("duplicate telegram user id {}", u.id);
        }
    }
    Ok(())
}

pub fn validate_and_normalize_chats(chats: &mut [TelegramChatRule]) -> anyhow::Result<()> {
    let mut seen = std::collections::HashSet::new();
    for chat in chats.iter_mut() {
        if chat.id == 0 {
            bail!("telegram chat id cannot be 0");
        }
        if !seen.insert((chat.id, chat.thread_id)) {
            bail!(
                "duplicate telegram chat rule ({}, {:?})",
                chat.id,
                chat.thread_id
            );
        }
        match chat.role {
            ChatRole::Notify => {
                // Security invariant: Notify chats NEVER receive approval buttons or inbound commands.
                chat.approvals = false;
            }
            ChatRole::Admin => {
                if chat.id < 0 && chat.users.is_empty() {
                    bail!(
                        "telegram Admin group/supergroup chat {} must specify a non-empty `users` allowlist",
                        chat.id
                    );
                }
                for &uid in &chat.users {
                    if uid <= 0 {
                        bail!(
                            "telegram chat {} contains non-positive user id {}",
                            chat.id,
                            uid
                        );
                    }
                }
            }
        }
        for ev in &chat.events {
            if !KNOWN_EVENTS.contains(&ev.as_str()) {
                bail!(
                    "unknown telegram event `{ev}` for chat {} (known: {})",
                    chat.id,
                    KNOWN_EVENTS.join(", ")
                );
            }
        }
    }
    Ok(())
}

pub fn validate_max_sessions(max_sessions: usize) -> anyhow::Result<()> {
    if !(1..=MAX_ALLOWED_SESSIONS).contains(&max_sessions) {
        bail!("telegram max_sessions must be between 1 and {MAX_ALLOWED_SESSIONS}");
    }
    Ok(())
}

pub fn validate_approval_ttl(ttl: u64) -> anyhow::Result<()> {
    if !(MIN_APPROVAL_TTL_SECS..=MAX_APPROVAL_TTL_SECS).contains(&ttl) {
        bail!(
            "telegram approval_ttl_secs must be between {MIN_APPROVAL_TTL_SECS} and {MAX_APPROVAL_TTL_SECS}"
        );
    }
    Ok(())
}

pub fn validate_approval_delete_after(secs: u64) -> anyhow::Result<()> {
    if secs > MAX_APPROVAL_DELETE_AFTER_SECS {
        bail!(
            "telegram approval_delete_after_secs must be between 0 and {MAX_APPROVAL_DELETE_AFTER_SECS}"
        );
    }
    Ok(())
}

/// Reads a private secret file (bot token or webhook secret), rejecting symlinks and
/// group/world-readable permissions (`mode & 0o077 != 0`).
pub fn read_private_secret_file(path: &Path) -> anyhow::Result<String> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat secret file {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!(
            "refusing to read telegram secret from symlink {}",
            path.display()
        );
    }
    if !meta.file_type().is_file() {
        bail!(
            "telegram secret path {} must be a regular file",
            path.display()
        );
    }
    ensure_private_file(path)?;
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read secret file {}", path.display()))?;
    let secret = raw.trim().to_string();
    if secret.is_empty() {
        bail!("telegram secret file {} is empty", path.display());
    }
    Ok(secret)
}
