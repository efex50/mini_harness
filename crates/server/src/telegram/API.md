<!-- synced_at: 18a5c08 -->

### telegram

[Source](../../src/telegram/mod.rs)

Authorize the principal before dispatch. Polling and webhook share inbound processing. Notify chats receive no approval buttons. Sensitive Telegram Admin actions retain private-chat step-up. An Admin bearer client claims provisioning secrets after approval.

```rust
pub const MAX_NOTIFY_TEXT_BYTES: usize;
pub fn disabled_status_view(cfg: Option<&TelegramConfig>) -> Value;
```

#### Target

Target selector for `TelegramHub::notify` and `TelegramHub::ask`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Chat { chat_id: i64, thread_id: Option<i64>, },
    ApprovalAdmins,
    AllSubscribed,
}
```

#### TelegramMetricsSnapshot

Metrics counters exposed via `GET /api/telegram`.

```rust
#[derive(Debug, Clone, Default, Serialize)]
pub struct TelegramMetricsSnapshot {
    pub updates_received: u64,
    pub updates_denied: u64,
    pub messages_sent: u64,
    pub alerts_emitted: u64,
    pub alerts_coalesced: u64,
    pub conflicts_409: u64,
    pub rate_limits_429: u64,
    pub poll_errors: u64,
    pub webhook_accepted: u64,
    pub webhook_denied: u64,
    pub active_sessions: usize,
    pub pending_interactions: usize,
}
```

#### TelegramRuntimePatch

Non-secret update payload accepted by `PUT /api/telegram`.

```rust
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramRuntimePatch {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub users: Option<Vec<TelegramUserRule>>,
    #[serde(default)]
    pub chats: Option<Vec<TelegramChatRule>>,
    #[serde(default)]
    pub max_sessions: Option<usize>,
    #[serde(default)]
    pub approval_ttl_secs: Option<u64>,
    #[serde(default)]
    pub approval_delete_after_secs: Option<u64>,
}
```

#### WebhookIngestResult

Result of ingesting a `POST /telegram/webhook/<id>` request.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookIngestResult {
    Accepted,
    NotWebhookMode,
    Unauthorized,
    QueueFull,
    BadPayload,
}
```

#### TelegramHub

Live Telegram Bot API bridge attached to the server.

```rust
pub struct TelegramHub { /* opaque */ }
```

```rust
impl TelegramHub {
    pub fn spawn( mut cfg: TelegramConfig, core: AdminCore, agent_cfg: AdminAgentConfig, web_agent: Option<Arc<AdminAgent>>, ) -> anyhow::Result<Arc<Self>>;
    pub fn attach_web_agent(self: &Arc<Self>, web_agent: Arc<AdminAgent>);
    pub fn web_agent(&self) -> Option<Arc<AdminAgent>>;
    pub fn set_bot_identity(&self, id: i64, username: Option<String>);
    pub fn bot_id(&self) -> Option<i64>;
    pub fn bot_username(&self) -> Option<String>;
    pub fn config(&self) -> TelegramConfig;
    pub fn token_str(&self) -> Option<&str>;
    pub fn safe_html(&self, text: &str) -> String;
    pub fn approval_ttl_secs(&self) -> u64;
    pub fn approval_delete_after_secs(&self) -> u64;
    pub fn allowed_users_for_chat(&self, chat_id: i64, thread_id: Option<i64>) -> Vec<i64>;
    pub fn is_enabled(&self) -> bool;
    pub async fn shutdown(&self);
    pub async fn process_inbound_update(self: &Arc<Self>, update: Update);
    pub fn webhook_ingest( &self, path_id: &str, secret_header: Option<&str>, body: &[u8], peer_ip: IpAddr, ) -> WebhookIngestResult;
    pub async fn handle_fleet_event(&self, ev: FleetEvent);
    pub async fn notify(&self, target: Target, ev: &FleetEvent);
    pub async fn ask( &self, target: Target, question: &str, options: &[&str], ttl: Duration, ) -> Result<HumanAnswer, AskError>;
    pub async fn send_test(&self, chat_id: Option<i64>) -> Result<Vec<i64>, String>;
    pub async fn get_commands(&self) -> Result<Vec<BotCommand>, TelegramError>;
    pub async fn set_commands(&self, commands: &[BotCommand]) -> Result<(), TelegramError>;
    pub async fn force_sync_commands( &self, commands: Option<Vec<BotCommand>>, ) -> Result<Value, String>;
    pub async fn notify_text( &self, chat_id: Option<i64>, text: &str, admin_only: bool, ) -> Result<Vec<i64>, String>;
    pub async fn notify_document( &self, chat_id: Option<i64>, filename: &str, bytes: &[u8], caption: Option<&str>, admin_only: bool, ) -> Result<Vec<i64>, String>;
    pub async fn sync_external_resolution( &self, target: ExternalTarget<'_>, approved: bool, by: &str, source: &str, );
    pub async fn sweep_expired_interactions(&self);
    pub fn update_runtime_config(&self, patch: TelegramRuntimePatch) -> Result<Value, String>;
    pub fn runtime_settings_snapshot(&self) -> TelegramRuntimeSettings;
    pub fn metrics_snapshot(&self) -> TelegramMetricsSnapshot;
    pub fn status_view(&self) -> Value;
}
```

- `attach_web_agent` and `web_agent` — Attach and retrieve the Admin HTTP assistant for approval reconciliation under the existing Rust method names.
- `process_inbound_update` — Processes a single inbound update through the fail-closed auth gate and dispatcher.
- `notify` — Sends an event notification to `target` respecting coalescing, chat event filters, and strict Admin-only approval button rules.
- `notify_document` — Uploads a non-empty file (up to `client::MAX_DOCUMENT_BYTES`, 50 MiB) to one configured chat or every approval Admin chat, with an optional redacted, escaped caption capped at 1024 characters. The file content is not redacted.
- `update_runtime_config` — Updates non-secret runtime settings (`enabled`, `users`, `chats`, `max_sessions`, `approval_ttl_secs`) live and returns the updated `GET /api/telegram` view.

```rust
impl TelegramHub {
    pub fn attach_main_agent(self: &Arc<Self>, main: Arc<MainAgentHub>);
}
```

- `attach_main_agent` — Starts the always-on Main Agent approval forwarder (idempotent).  Subscribes ONLY to the Main Agent's redacted `events_tx` (never `admin_events_tx`).

Related server types — [`AdminAgent`](../admin/API.md#adminagent), [`AdminAgentConfig`](../admin/API.md#adminagentconfig), [`AdminCore`](../fleet/API.md#admincore), [`AskError`](#askerror), [`BotCommand`](#botcommand), [`Chat`](#chat), [`ExternalTarget`](#externaltarget), [`FleetEvent`](../fleet/API.md#fleetevent), [`HumanAnswer`](#humananswer), [`MainAgentHub`](../main_agent/API.md#mainagenthub), [`TelegramChatRule`](#telegramchatrule), [`TelegramConfig`](#telegramconfig), [`TelegramError`](#telegramerror), [`TelegramRuntimeSettings`](#telegramruntimesettings), [`TelegramUserRule`](#telegramuserrule), [`Update`](#update).

### telegram::acl module

[Source](../../src/telegram/acl.rs)

```rust
pub const ACL_VERSION: u32 = 1;
pub const ACL_DIR: &str;
pub const ACL_FILE_NAME: &str;
pub const PENDING_TTL_SECS: u64;
pub const CLAIM_TTL_SECS: u64;
pub const CHANNEL_TOKEN_PREFIX: &str;
pub const CHANNEL_TOKEN_TTL: Duration;
pub const MAX_TOKENS_PER_ADMIN: usize = 3;
pub const MAX_TOKENS_TOTAL: usize = 16;
pub fn valid_username(name: &str) -> bool;
```

#### ChatCap

Upper bound of what a dynamically registered chat may do.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatCap {
    Admin,
    Operator,
    Notify,
}
```

```rust
impl ChatCap {
    pub fn as_str(self) -> &'static str;
    pub fn parse(raw: &str) -> Option<Self>;
    pub fn level(self) -> Option<AdminLevel>;
}
```

#### ChatEntry

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatEntry {
    #[serde(default)]
    pub cap: ChatCap,
    #[serde(default)]
    pub title: String,
    pub registered_by: i64,
    pub registered_at: u64,
}
```

#### UserRole

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    Viewer,
    Operator,
    Admin,
}
```

```rust
impl UserRole {
    pub fn as_str(self) -> &'static str;
    pub fn parse(raw: &str) -> Option<Self>;
    pub fn level(self) -> AdminLevel;
}
```

#### Binding

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Binding {
    Pending { username_lc: String, expires_at: u64, },
    Claimed { username_lc: String, user_id: i64, expires_at: u64, },
    Bound { user_id: i64, bound_at: u64, },
    Invite { invite_id: String, token_sha256: String, expires_at: u64, },
}
```

`Invite` is an unused single-use user token (`added_by` is the issuer, `display_name` the label); it authorizes nothing until consumed.

#### UserEntry

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserEntry {
    pub binding: Binding,
    pub role: UserRole,
    pub added_by: i64,
    pub added_at: u64,
    #[serde(default)]
    pub display_username: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
}
```

#### AclFile

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclFile {
    pub version: u32,
    #[serde(default)]
    pub chats: BTreeMap<i64, ChatEntry>,
    #[serde(default)]
    pub users: Vec<UserEntry>,
}
```

```rust
impl Default for AclFile {
    fn default() -> Self;
}
```

#### UserTarget

Who an `/allow-user` or `/revoke-user` command names.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserTarget {
    Id(i64),
    Username(String),
}
```

```rust
impl UserTarget {
    pub fn parse(raw: &str) -> Result<Self, String>;
    pub fn describe(&self) -> String;
}
```

#### RevokedUserInfo

Outcome metadata from revoking dynamic user entries.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokedUserInfo {
    pub count: usize,
    pub target_id: Option<i64>,
    pub role: UserRole,
}
```

#### Claim

A username that matched a pending entry and now needs the admin's confirmation.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub added_by: i64,
    pub username_lc: String,
    pub role: UserRole,
}
```

#### TokenOutcome

Outcome of presenting a channel token. A matching token is consumed in every case.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOutcome {
    Accepted { cap: ChatCap },
    BurnedByUnauthorized { creator_user_id: i64 },
    Invalid,
}
```

#### ChannelTokenStore

One-time `mhc_` tokens. Memory only: a restart invalidates all of them.

```rust
#[derive(Default)]
pub struct ChannelTokenStore { /* opaque */ }
```

```rust
impl ChannelTokenStore {
    pub fn issue(&self, cap: ChatCap, creator: i64, now: Instant) -> Result<String, String>;
    pub fn consume(&self, token: &str, user_id: i64, now: Instant) -> TokenOutcome;
}
```

#### TelegramAcl

The dynamic ACL. Every authority query also takes the live static `TelegramConfig`.

```rust
#[derive(Default)]
pub struct TelegramAcl {
    pub tokens: ChannelTokenStore,
}
```

```rust
impl TelegramAcl {
    pub fn load(data_dir: Option<&Path>) -> Self;
    pub fn load_with_db(data_dir: Option<&Path>, db: Arc<crate::db::ServerDb>) -> Self;
    pub fn load_error(&self) -> Option<&str>;
    pub fn snapshot(&self, now: u64) -> AclFile;
    pub fn is_static_chat(cfg: &TelegramConfig, chat_id: i64) -> bool;
    pub fn dynamic_chat_cap(&self, cfg: &TelegramConfig, chat_id: i64) -> Option<ChatCap>;
    pub fn is_registered_chat(&self, cfg: &TelegramConfig, chat_id: i64) -> bool;
    pub fn dynamic_user(&self, cfg: &TelegramConfig, user_id: i64) -> Option<(UserRole, String)>;
    pub fn user_role(&self, cfg: &TelegramConfig, user_id: i64) -> Option<UserRole>;
    pub fn extra_button_users(&self, cfg: &TelegramConfig, chat_id: i64) -> Vec<i64>;
    pub fn notify_chats(&self, cfg: &TelegramConfig) -> Vec<TelegramChatRule>;
    pub fn register_chat( &self, cfg: &TelegramConfig, chat_id: i64, title: &str, cap: ChatCap, by: i64, now: u64, ) -> Result<(), String>;
    pub fn revoke_chat( &self, cfg: &TelegramConfig, chat_id: i64, by: i64, now: u64, ) -> Result<(), String>;
    pub fn allow_user_by_id( &self, cfg: &TelegramConfig, id: i64, role: UserRole, by: i64, now: u64, display_name: Option<&str>, username: Option<&str>, ) -> Result<(), String>;
    pub fn allow_user( &self, cfg: &TelegramConfig, target: &UserTarget, role: UserRole, by: i64, now: u64, ) -> Result<(), String>;
    pub fn revoke_user( &self, cfg: &TelegramConfig, target: &UserTarget, by: i64, now: u64, ) -> Result<usize, String>;
    pub fn revoke_user_with_info( &self, cfg: &TelegramConfig, target: &UserTarget, by: i64, now: u64, ) -> Result<RevokedUserInfo, String>;
    pub fn claim( &self, cfg: &TelegramConfig, username: &str, user_id: i64, now: u64, ) -> Option<Claim>;
    pub fn confirm_binding( &self, cfg: &TelegramConfig, user_id: i64, username_lc: &str, by: i64, now: u64, ) -> Result<UserRole, String>;
    pub fn reject_binding( &self, user_id: i64, username_lc: &str, by: i64, now: u64, ) -> Result<(), String>;
    pub fn issue_user_token( &self, cfg: &TelegramConfig, label: Option<&str>, by: i64, now: u64, ) -> Result<IssuedUserToken, String>;
    pub fn user_tokens(&self, now: u64) -> Vec<UserTokenInfo>;
    pub fn revoke_user_token( &self, cfg: &TelegramConfig, id: &str, by: i64, now: u64, ) -> Result<UserTokenInfo, String>;
    pub fn activate_user( &self, cfg: &TelegramConfig, token: &str, user_id: i64, telegram_name: Option<&str>, username: Option<&str>, now: u64, ) -> Result<Activation, ActivateError>;
}
```

- `notify_chats` — Dynamically registered `notify` chats, shaped like static outbound-only rules.
- `revoke_user` — Returns how many entries were removed.
- `revoke_user_with_info` — Removes matching dynamic user entries and returns metadata for auditing.
- `confirm_binding` — `Claimed` -> `Bound`, only by the admin who added the entry.
- `issue_user_token` — The returned token is shown once; only its SHA-256 is stored.
- `activate_user` — Consumes a token and binds the caller as `Viewer`, atomically with the save. A token whose issuer is no longer an admin is invalid.

User token constants and types:

```rust
pub const USER_TOKEN_PREFIX: &str = "mhu_";
pub const USER_TOKEN_TTL_SECS: u64 = 24 * 60 * 60;
pub const MAX_USER_TOKENS_PER_ADMIN: usize = 10;
pub const MAX_USER_TOKENS_TOTAL: usize = 32;
pub struct IssuedUserToken { pub token: String, pub id: String, pub label: Option<String>, pub expires_at: u64, }
pub struct UserTokenInfo { pub id: String, pub label: Option<String>, pub created_by: i64, pub expires_at: u64, }
pub struct Activation { pub token_id: String, pub label: Option<String>, pub issued_by: i64, }
pub enum ActivateError { Invalid, AlreadyActive, Persist(String), }
```

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel), [`ServerDb`](../db/API.md#serverdb), [`TelegramChatRule`](#telegramchatrule), [`TelegramConfig`](#telegramconfig).

### telegram::auth

[Source](../../src/telegram/auth.rs)

```rust
pub const INBOUND_RATE_LIMIT_MAX: usize = 10;
pub const INBOUND_RATE_LIMIT_WINDOW: Duration;
pub fn resolve_principal( update: &Update, bot_id: Option<i64>, config: &TelegramConfig, audit: &AuditLog, limiter: &InboundRateLimiter, ) -> Option<TgPrincipal>;
pub fn resolve_principal_with_acl( update: &Update, bot_id: Option<i64>, config: &TelegramConfig, acl: Option<&TelegramAcl>, audit: &AuditLog, limiter: &InboundRateLimiter, ) -> Option<TgPrincipal>;
```

- `resolve_principal` — Strictly resolves an inbound Telegram `Update` into an authorized `TgPrincipal`.  Returns `None` (silently dropping the update and writing a coalesced `tg.denied` audit record) on ANY failed check.

#### TgPrincipal

Verified Telegram principal.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TgPrincipal {
    pub user_id: i64,
    pub user_name: String,
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    pub level: AdminLevel,
    pub toolset: Toolset,
}
```

```rust
impl TgPrincipal {
    pub fn audit_actor(&self) -> AuditActor;
    pub fn admin_principal(&self) -> AdminPrincipal;
}
```

#### InboundRateLimiter

Per-user sliding-window inbound command rate limiter (default 10 commands / minute).

```rust
pub struct InboundRateLimiter { /* opaque */ }
```

```rust
impl Default for InboundRateLimiter {
    fn default() -> Self;
}
```

```rust
impl InboundRateLimiter {
    pub fn new(max_per_window: usize, window: Duration) -> Self;
    pub fn check_and_record(&self, user_id: i64) -> bool;
    pub fn check_and_record_at(&self, user_id: i64, now: Instant) -> bool;
    pub fn check_and_record_album_at( &self, user_id: i64, media_group_id: &str, now: Instant, ) -> bool;
}
```

The parts of one album (`media_group_id`) share a slot; one slot covers at most 10 parts.

Related server types — [`AdminLevel`](../fleet/API.md#adminlevel), [`AdminPrincipal`](../admin/API.md#adminprincipal), [`AuditActor`](../fleet/API.md#auditactor), [`AuditLog`](../fleet/API.md#auditlog), [`TelegramAcl`](#telegramacl), [`TelegramConfig`](#telegramconfig), [`Update`](#update).

Workspace types → [crates/harness-core/API.md#Toolset](../../../harness-core/API.md#toolset).

### telegram::client module

[Source](../../src/telegram/client.rs)

```rust
pub const POLL_RESPONSE_MAX_BYTES: usize;
pub const SEND_RESPONSE_MAX_BYTES: usize;
pub const SEND_TIMEOUT: Duration;
pub const MAX_DOCUMENT_BYTES: usize;
pub const MAX_DOWNLOAD_BYTES: usize;
pub fn sanitize_filename(raw: &str) -> String;
pub fn scrub_error(msg: &str, token: &str) -> String;
```

- `scrub_error` — Scrubs any occurrence of `token` (and general secret patterns) from error messages.

#### BotToken

Telegram bot token wrapper that never formats its secret and wipes memory on drop.

```rust
#[derive(Clone, PartialEq, Eq)]
pub struct BotToken { /* opaque */ }
```

```rust
impl BotToken {
    pub fn new(raw: impl Into<String>) -> Result<Self, TelegramError>;
    pub fn expose(&self) -> &str;
}
```

```rust
impl fmt::Debug for BotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl fmt::Display for BotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl Drop for BotToken {
    fn drop(&mut self);
}
```

#### TelegramError

Typed Telegram Bot API error; all variants are strictly scrubbed of the bot token and URL path.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramError {
    Conflict { description: String },
    RateLimited { retry_after_secs: u64, description: String, },
    Api { status: u16, error_code: Option<i64>, description: String, },
    Transport(String),
    InvalidInput(String),
}
```

```rust
impl TelegramError {
    pub fn is_parse_entities_error(&self) -> bool;
}
```

- `is_parse_entities_error` — Returns `true` when Telegram rejected a message due to HTML entity parsing failure (`HTTP 400` / `error_code == 400` with `"can't parse entities"`).

```rust
impl fmt::Display for TelegramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl std::error::Error for TelegramError {

}
```

#### TelegramClient

```rust
#[derive(Clone)]
pub struct TelegramClient { /* opaque */ }
```

```rust
impl fmt::Debug for TelegramClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl TelegramClient {
    pub fn new(token: BotToken, api_base: Option<String>) -> Result<Self, TelegramError>;
    pub fn token_str(&self) -> &str;
    pub async fn get_me(&self) -> Result<BotMe, TelegramError>;
    pub async fn get_updates( &self, offset: Option<i64>, timeout_secs: u64, ) -> Result<Vec<Update>, TelegramError>;
    pub async fn send_message( &self, chat_id: i64, thread_id: Option<i64>, reply_to: Option<i64>, html_text: String, reply_markup: Option<InlineKeyboardMarkup>, ) -> Result<Message, TelegramError>;
    pub async fn send_message_no_preview( &self, chat_id: i64, thread_id: Option<i64>, reply_to: Option<i64>, html_text: String, ) -> Result<Message, TelegramError>;
    pub async fn edit_message_text( &self, chat_id: i64, message_id: i64, html_text: String, reply_markup: Option<InlineKeyboardMarkup>, ) -> Result<Value, TelegramError>;
    pub async fn answer_callback_query( &self, callback_query_id: impl Into<String>, text: Option<String>, show_alert: bool, ) -> Result<bool, TelegramError>;
    pub async fn send_chat_action( &self, chat_id: i64, thread_id: Option<i64>, action: impl Into<String>, ) -> Result<bool, TelegramError>;
    pub async fn delete_message( &self, chat_id: i64, message_id: i64, ) -> Result<bool, TelegramError>;
    pub async fn delete_webhook(&self, drop_pending_updates: bool) -> Result<bool, TelegramError>;
    pub async fn get_my_commands(&self) -> Result<Vec<BotCommand>, TelegramError>;
    pub async fn set_my_commands(&self, commands: &[BotCommand]) -> Result<(), TelegramError>;
    pub async fn delete_my_commands(&self) -> Result<(), TelegramError>;
    pub async fn delete_my_commands_in_scope( &self, scope: Option<Value>, language_code: Option<&str>, ) -> Result<(), TelegramError>;
    pub async fn set_my_commands_in_scope( &self, commands: &[BotCommand], scope: Option<Value>, ) -> Result<(), TelegramError>;
    pub async fn set_chat_menu_button( &self, chat_id: Option<i64>, menu_type: &str, ) -> Result<(), TelegramError>;
    pub async fn get_file(&self, file_id: &str) -> Result<FileInfo, TelegramError>;
    pub async fn download_file( &self, file_path: &str, max_bytes: usize, ) -> Result<Vec<u8>, TelegramError>;
    pub async fn send_document( &self, chat_id: i64, thread_id: Option<i64>, reply_to: Option<i64>, caption_html: Option<&str>, filename: &str, bytes: &[u8], ) -> Result<Message, TelegramError>;
}
```

- `delete_my_commands_in_scope` — Deletes the command menu for one scope. `scope` and `language_code` are sent only when set.
- `set_my_commands_in_scope` — Sets the command menu for one scope. `scope` is sent only when set.

Related server types — [`BotCommand`](#botcommand), [`BotMe`](#botme), [`FileInfo`](#fileinfo), [`InlineKeyboardMarkup`](#inlinekeyboardmarkup), [`Message`](#message), [`Update`](#update).

### telegram::config module

[Source](../../src/telegram/config.rs)

```rust
pub const DEFAULT_API_BASE: &str;
pub const DEFAULT_MAX_SESSIONS: usize = 2;
pub const MAX_ALLOWED_SESSIONS: usize = 16;
pub const DEFAULT_APPROVAL_TTL_SECS: u64 = 120;
pub const MIN_APPROVAL_TTL_SECS: u64 = 10;
pub const MAX_APPROVAL_TTL_SECS: u64 = 3600;
pub const DEFAULT_APPROVAL_DELETE_AFTER_SECS: u64 = 10;
pub const MAX_APPROVAL_DELETE_AFTER_SECS: u64 = 3600;
pub const DEFAULT_POLL_TIMEOUT_SECS: u64 = 25;
pub const DEFAULT_COALESCE_WINDOW_SECS: u64 = 60;
pub const KNOWN_EVENTS: &[&str];
pub fn validate_users(users: &[TelegramUserRule]) -> anyhow::Result<()>;
pub fn validate_and_normalize_chats(chats: &mut [TelegramChatRule]) -> anyhow::Result<()>;
pub fn validate_max_sessions(max_sessions: usize) -> anyhow::Result<()>;
pub fn validate_approval_ttl(ttl: u64) -> anyhow::Result<()>;
pub fn validate_approval_delete_after(secs: u64) -> anyhow::Result<()>;
pub fn read_private_secret_file(path: &Path) -> anyhow::Result<String>;
```

- `DEFAULT_APPROVAL_DELETE_AFTER_SECS` — Delay before auto-deleting resolved Telegram approval cards (`0` disables auto-delete).

#### ChatRole

Role of an allowlisted Telegram chat.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    Admin,
    Notify,
}
```

```rust
impl ChatRole {
    pub fn as_str(self) -> &'static str;
}
```

#### TelegramMode

Transport mode for receiving Telegram updates.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TelegramMode {
    Poll,
    Webhook,
}
```

```rust
impl TelegramMode {
    pub fn as_str(self) -> &'static str;
}
```

#### TokenSource (telegram::config)

Where the Telegram bot token was loaded from (for `GET /api/telegram` metadata only).

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    None,
    Env,
    CliFile,
    ConfigFile,
    Direct,
}
```

```rust
impl TokenSource {
    pub fn as_str(self) -> &'static str;
}
```

#### TelegramUserRule

An explicitly allowlisted Telegram admin user (`from.id`).

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramUserRule {
    pub id: i64,
    pub name: String,
}
```

#### TelegramChatRule

An explicitly allowlisted Telegram chat (DM, group, supergroup, or forum topic).

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramChatRule {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<i64>,
    pub role: ChatRole,
    #[serde(default)]
    pub users: Vec<i64>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub approvals: bool,
}
```

#### TelegramRuntimeSettings

Non-secret Telegram configuration persisted in `settings.json` (never holds secrets).

```rust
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
```

```rust
impl TelegramRuntimeSettings {
    pub fn is_empty(&self) -> bool;
    pub fn merge(&mut self, newer: &Self);
    pub fn validate(&self) -> anyhow::Result<()>;
}
```

#### TelegramFileConfig

`[telegram]` section parsed from `serve.toml`.

```rust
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
```

#### TelegramConfig

Resolved runtime configuration for `crate::telegram::TelegramHub`.

```rust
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
    pub approval_delete_after_secs: u64,
    pub data_dir: Option<PathBuf>,
    pub poll_timeout_secs: u64,
    pub coalesce_window_secs: u64,
    pub route: TelegramRoute,
    pub media_reader: MediaReaderConfig,
}
```

```rust
impl fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl Default for TelegramConfig {
    fn default() -> Self;
}
```

```rust
impl TelegramConfig {
    pub fn validate_and_normalize(&mut self) -> anyhow::Result<()>;
    pub fn find_chat(&self, chat_id: i64, thread_id: Option<i64>) -> Option<&TelegramChatRule>;
    pub fn find_user(&self, user_id: i64) -> Option<&TelegramUserRule>;
}
```

- `validate_and_normalize` — Validates and normalizes `self` in place.  Security invariants enforced: - Group/supergroup chats (`id < 0`) with `role == Admin` MUST have non-empty `users`. - `Notify` chats ALWAYS have `approvals = false`. - Webhook mode (when enabled) requires a non-empty `webhook_secret` and `webhook_path_id`.

#### TelegramRoute

Where natural-language messages go. `Main` needs a running Main Agent, otherwise the isolated Telegram admin session is used.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TelegramRoute {
    Main,
    Admin,
}
```

#### MediaReaderConfig

Operator-chosen multimodal readers for media the Main Agent cannot take natively.

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaReaderConfig {
    pub vision: Option<harness_agent::settings::TargetSpec>,
    pub audio: Option<harness_agent::settings::TargetSpec>,
}
```

Related server types — [`Webhook`](../fleet/API.md#webhook).

Workspace types → [crates/workflow-core/API.md#Direct](../../../workflow-core/API.md#struct-direct), [crates/harness-agent/API.md#TargetSpec](../../../harness-agent/API.md#other-types).

### telegram::dispatch

[Source](../../src/telegram/dispatch.rs)

```rust
pub fn strip_bot_mention(text: &str, bot_username: Option<&str>) -> String;
pub fn is_addressed_to_bot(msg: &Message, bot_id: Option<i64>, bot_username: Option<&str>) -> bool;
pub fn parse_message_command( msg: &Message, bot_username: Option<&str>, bot_id: Option<i64>, ) -> ParsedCommand;
pub async fn handle_authorized_update( hub: &Arc<TelegramHub>, update: Update, principal: TgPrincipal, );
```

- `is_addressed_to_bot` — Whether a message is meant for the bot. Always true in private chats. In groups it takes a mention, a reply to one of the bot's messages or a command not aimed at another bot. This only ever filters: it grants nothing.
- `parse_message_command` — Parses an inbound message according to DM vs group routing rules.  In groups (`chat.id < 0`), privacy mode stays ON: only `/cmd` (optionally `/cmd@botname`), `@botname` mentions, and replies to bot messages are processed. `/steer! <text>` is recognized from raw text (Telegram command names cannot contain `!`) and parses to `Interrupt`; `/interrupt`, `/steer` and `/queue` parse through the command table.

- `/user_token [name]`, `/user_token list`, `/user_token revoke <id>` (private Admin DM only): single-use `mhu_` token, 24 h, max 10 outstanding per admin / 32 total, binds the first presenter as viewer. Unknown private users get replies only to `/start` (3/hour, 60/hour overall) and `/activate <token>` (5 per 15 min, 100 overall), silent beyond that. Audit: `tg.user_token.issue`, `tg.user_token.revoke`, `tg.user.activate`.
- `/user_agent`, `/user_agent <user_id|@username|project id> <model[-effort]|claude/model[-effort]|reset>` (private Admin DM only, no step-up): lists or sets a personal user's model and effort; only `claude` without an account pin, never for admins or unknown users. Setting one creates the workspace if needed. Audit: `tg.user_agent.set`, `tg.user_agent.reset`.
- Users below Admin who are not named in `serve.toml` have only `/start`, `/help`, `/ask`, `/cancel`, `/steer`, `/interrupt`, messages and files, all served by their own confined project `u<user_id>` (`mini_harness/users/<user_id>`, audit `tg.user_workspace.create` / `tg.user_workspace.unavailable`). `/queue` answers that it is unavailable; every other command is denied (`tg.denied`). `/run` and `/exec` require Admin.
- `/cancel` also drops the sender's pending album batch and queued project messages. A message sent while the chat's project turn runs is queued and answered in one following turn.

#### ParsedCommand

Parsed command or agent prompt extracted from an authorized Telegram `Message`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCommand {
    Status,
    Workers { group: Option<String> },
    Tasks,
    Task { id: String },
    Approvals,
    Token,
    Cancel,
    Steer {
        text: String,
    },
    Interrupt {
        text: String,
    },
    Queue {
        args: String,
    },
    Mode { args: String },
    Accounts { args: String },
    Role { args: String },
    Settings { args: String },
    Update { args: String },
    Bugs { args: String },
    Project { args: String },
    Projects { args: String },
    Yolo { args: String },
    ChannelToken { args: String },
    Chats,
    RevokeChat { args: String },
    AllowUser { args: String },
    RevokeUser { args: String },
    Users,
    UserToken { args: String },
    Run { worker_id: String, task: String },
    Exec { worker_id: String, command: String },
    Ask { prompt: String },
    Ignore,
}
```

```rust
impl TelegramCommand for ParsedCommand {
    fn spec(&self) -> Option<&'static CommandSpec>;
    fn menu_commands() -> Vec<BotCommand>;
    fn all_specs() -> &'static [CommandSpec];
}
```

Related server types — [`BotCommand`](#botcommand), [`Message`](#message), [`Project`](../projects/API.md#project), [`Role`](../fleet/API.md#role), [`TelegramHub`](#telegramhub), [`TgPrincipal`](#tgprincipal), [`Update`](#update).

### telegram::interact

[Source](../../src/telegram/interact.rs)

```rust
pub const CALLBACK_DATA_MAX_BYTES: usize = 64;
pub const SWEEP_INTERVAL: Duration;
pub const STEP_UP_CONFIRM_TTL: Duration;
pub fn external_target_of(kind: &InteractionKind) -> Option<ExternalTarget<'_>>;
pub fn format_resolved_card_html(base_html: &str, status_line: &str) -> String;
pub fn now_ms() -> u64;
```

- `external_target_of` — Returns the external sync key for an approval/enrollment/pairing/provision interaction.

#### PendingAction

Mutating command held behind a 60s `[Confirm] [Abort]` step-up gate.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingAction {
    RunTask { worker_id: String, task: String, },
    ExecCmd { worker_id: String, command: String, },
    Account(super::accounts::AccountAction),
    RoleCandidates { args: String, },
    HarnessSetting { key: String, value_json: Option<String>, },
    Update(crate::update::UpdateMode),
    YoloEnable { target: super::yolo_cmd::YoloTarget, ttl_mins: u64, },
    MainModeFullAuto,
    ChannelToken { cap: super::acl::ChatCap, },
    AllowUser { target: super::acl::UserTarget, role: super::acl::UserRole, },
    RevokeUser { target: super::acl::UserTarget, },
    RevokeChat { chat_id: i64, },
    BindUser { user_id: i64, username_lc: String, },
}
```

#### HumanAnswer

Result returned by `crate::telegram::TelegramHub::ask`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HumanAnswer {
    pub choice: Option<String>,
    pub choice_index: Option<usize>,
    pub text: Option<String>,
    pub user_id: i64,
    pub user_name: String,
    pub at_ms: u64,
}
```

#### AskError

Error returned by `crate::telegram::TelegramHub::ask`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskError {
    Timeout,
    Denied(String),
    Unavailable(String),
}
```

```rust
impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl std::error::Error for AskError {

}
```

#### InteractionKind

```rust
pub enum InteractionKind {
    AgentApproval { agent: Arc<AdminAgent>, req_id: String, summary: String, },
    WorkerApproval { approval_id: String, worker_id: String, title: String, },
    Enrollment { worker_id: String, },
    Pairing { pair_id: String, pair_code: String, fingerprint: String, },
    Provision { id: String, params_hash: String, },
    MainCancel,
    Confirm { action: PendingAction, summary: String, },
    Cancel { chat_id: i64, thread_id: Option<i64>, },
    Ask { question: String, options: Vec<String>, allow_text: bool, reply: oneshot::Sender<HumanAnswer>, },
}
```

#### PendingInteraction

```rust
pub struct PendingInteraction {
    pub nonce: String,
    pub kind: InteractionKind,
    pub chat_id: i64,
    pub message_id: i64,
    pub allowed_users: Vec<i64>,
    pub min_level: AdminLevel,
    pub expires_at: Instant,
    pub base_html: String,
}
```

#### TakeOutcome

Result of attempting to claim a pending interaction from a `callback_query`.

```rust
pub enum TakeOutcome {
    Taken { entry: PendingInteraction, choice_index: usize, },
    AlreadyHandled,
    Expired { chat_id: i64, message_id: i64, base_html: String, },
    Unauthorized,
    MessageMismatch,
    InvalidData,
}
```

#### ExternalTarget

Target for synchronizing approval resolutions from the Admin API and fleet backend back to Telegram.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalTarget<'a> {
    WorkerApproval(&'a str),
    Enrollment(&'a str),
    Pairing(&'a str),
    AgentApproval(&'a str),
    Provision(&'a str),
}
```

#### InteractionStore

Thread-safe store of active inline-button nonces.

```rust
#[derive(Default)]
pub struct InteractionStore { /* opaque */ }
```

```rust
impl InteractionStore {
    pub fn new() -> Self;
    pub fn generate_nonce() -> String;
    pub fn callback_data(nonce: &str, choice_index: usize) -> String;
    pub fn approve_deny_keyboard(nonce: &str) -> InlineKeyboardMarkup;
    pub fn confirm_abort_keyboard(nonce: &str) -> InlineKeyboardMarkup;
    pub fn cancel_keyboard(nonce: &str) -> InlineKeyboardMarkup;
    pub fn options_keyboard(nonce: &str, options: &[String]) -> InlineKeyboardMarkup;
    pub fn insert(&self, entry: PendingInteraction);
    pub fn remove_nonce(&self, nonce: &str) -> Option<PendingInteraction>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn try_take( &self, callback_data: &str, chat_id: i64, message_id: i64, from_id: i64, level: AdminLevel, now: Instant, ) -> TakeOutcome;
    pub fn mark_resolved(&self, target: ExternalTarget<'_>);
    pub fn was_recently_resolved(&self, target: ExternalTarget<'_>) -> bool;
    pub fn has_active_external( &self, chat_id: i64, target: ExternalTarget<'_>, now: Instant, ) -> bool;
    pub fn remove_by_nonces(&self, nonces: &[String]) -> Vec<(i64, i64, String)>;
    pub fn remove_by_external(&self, target: ExternalTarget<'_>) -> Vec<(i64, i64, String)>;
    pub fn sweep_expired(&self, now: Instant) -> Vec<(i64, i64, String)>;
}
```

- `try_take` — Atomically verifies `chat_id`, `message_id`, `allowed_users`, `min_level`, and expiry **BEFORE** removing `nonce` from the store.  Security guarantee: an unauthorized user or mismatched message NEVER burns an admin's pending button.
- `was_recently_resolved` — Returns `true` if `target` was recently resolved (via Telegram button or external sync).
- `has_active_external` — Returns `true` when `chat_id` already has a live (unexpired) card for `target`.

Related server types — [`AdminAgent`](../admin/API.md#adminagent), [`AdminLevel`](../fleet/API.md#adminlevel), [`ChatCap`](#chatcap), [`InlineKeyboardMarkup`](#inlinekeyboardmarkup), [`Update`](#update), [`UpdateMode`](../update/API.md#updatemode), [`UserRole`](#userrole), [`UserTarget`](#usertarget), [`YoloTarget`](#yolotarget).

Workspace types → [crates/harness-agent/API.md#Account](../../../harness-agent/API.md#accounts-mod), [`AccountBackend`](../../../harness-agent/API.md#accounts-mod).

### telegram::media

[Source](../../src/telegram/media.rs)

```rust
pub fn has_media(msg: &Message) -> bool;
pub fn media_dir(data_dir: Option<&Path>) -> PathBuf;
pub fn sweep(dir: &Path);
pub fn quoted_text_block(msg: &Message) -> Option<String>;
```

#### MediaInput

What a message's media adds to the prompt.

```rust
#[derive(Default)]
pub struct MediaInput {
    pub text: String,
    pub blocks: Vec<Value>,
    pub file: Option<StoredFile>,
}
```

#### StoredFile

A downloaded attachment in the private media directory. Inlined text documents are stored redacted so they can be referred to by path.

```rust
#[derive(Debug, Clone)]
pub struct StoredFile {
    pub name: String,
    pub path: PathBuf,
}
```

Related server types — [`Message`](#message), [`TelegramHub`](#telegramhub).

Workspace types → [crates/harness-agent/API.md#BackendPreset](../../../harness-agent/API.md#backendpreset).

### telegram::notify

[Source](../../src/telegram/notify.rs)

```rust
pub fn fleet_event_name(ev: &FleetEvent) -> &str;
pub fn chat_subscribes_to(chat: &TelegramChatRule, event_name: &str) -> bool;
pub fn chat_allows_approval_buttons(chat: &TelegramChatRule) -> bool;
pub fn approval_allowed_users(chat: &TelegramChatRule, cfg: &TelegramConfig) -> Vec<i64>;
pub fn coalesce_key_for(ev: &FleetEvent) -> Option<CoalesceKey>;
pub fn format_worker_approval_card_html( approval_id: &str, worker_id: &str, task_id: Option<&str>, owner: &str, title: &str, ctx: Option<&WorkerApprovalCardContext>, bot_token: Option<&str>, ) -> String;
pub fn format_agent_approval_card_html( req_id: &str, agent_label: &str, tool: &str, summary: &str, reason: Option<&str>, bot_token: Option<&str>, ) -> String;
pub fn format_fleet_event_html( ev: &FleetEvent, bot_token: Option<&str>, prior_suppressed: u64, ) -> String;
```

- `fleet_event_name` — Returns the canonical event name for chat `events` filtering.
- `chat_allows_approval_buttons` — Returns whether inline approval buttons may be attached for `chat`.  Strict invariant: `Notify` chats ALWAYS return `false`.

#### CoalesceKey

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CoalesceKey {
    RmmAlert { event: String, worker: String },
    EnrollmentPending { worker_id: String },
    PairingPending { fingerprint: String },
}
```

#### AlertCoalescer

Coalesces repeated `(event, worker)` and `EnrollmentPending(worker_id)` alerts within `window`.

```rust
pub struct AlertCoalescer { /* opaque */ }
```

```rust
impl AlertCoalescer {
    pub fn new(window: Duration) -> Self;
    pub fn should_emit(&self, key: CoalesceKey) -> Option<u64>;
    pub fn should_emit_at(&self, key: CoalesceKey, now: Instant) -> Option<u64>;
}
```

- `should_emit` — Returns `Some(previous_suppressed_count)` if this event should be emitted now, or `None` if it was coalesced into an active window.

#### WorkerApprovalCardContext

```rust
#[derive(Debug, Clone, Default)]
pub struct WorkerApprovalCardContext {
    pub project_id: Option<String>,
    pub kind: Option<String>,
    pub summary: Option<String>,
    pub scope: Option<ScopeApproval>,
    pub recommendation: Option<String>,
}
```

Related server types — [`FleetEvent`](../fleet/API.md#fleetevent), [`ScopeApproval`](../fleet/API.md#scopeapproval), [`TelegramChatRule`](#telegramchatrule), [`TelegramConfig`](#telegramconfig).

### telegram::poller

[Source](../../src/telegram/poller.rs)

```rust
pub async fn run_poller( client: TelegramClient, mut state: UpdateStateStore, poll_timeout_secs: u64, tx: mpsc::Sender<Update>, mut shutdown_rx: watch::Receiver<bool>, on_conflict: Arc<dyn Fn() + Send + Sync>, on_poll_error: Arc<dyn Fn() + Send + Sync>, );
```

- `run_poller` — Runs the long-polling loop until `shutdown_rx` becomes `true`.  Never automatically invokes `deleteWebhook` on HTTP 409 Conflict — only logs a redacted warning and uses a shared `next_delay` exponential backoff up to 60 s across independent 1 s transport/5xx error and 2 s 409 Conflict sequences (429 `retry_after` waits the server-supplied duration).

Related server types — [`TelegramClient`](#telegramclient), [`Update`](#update), [`UpdateStateStore`](#updatestatestore).

### telegram::project_cmd

[Source](../../src/telegram/project_cmd.rs)

#### ProjectCommand

Parsed `/project` command.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectCommand {
    List,
    Help,
    Set { project_id: String, change: PolicyChange, },
}
```

#### PolicyChange

The one policy a `/project` command changes.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyChange {
    Net(NetPolicy),
    Podman(PodmanPolicy),
    Git(GitPolicy),
    Timeout(Option<u64>),
    AllowOutsideWorkspace(bool),
    AllowAll { enabled: bool, ttl_mins: Option<u64>, },
}
```

Workspace types → [crates/harness-core/API.md#GitPolicy](../../../harness-core/API.md#gitpolicy), [crates/harness-core/API.md#NetPolicy](../../../harness-core/API.md#netpolicy), [crates/harness-core/API.md#PodmanPolicy](../../../harness-core/API.md#podmanpolicy).

### telegram::ratelimit

[Source](../../src/telegram/ratelimit.rs)

#### OutboundRateLimiter

```rust
pub struct OutboundRateLimiter { /* opaque */ }
```

```rust
impl Default for OutboundRateLimiter {
    fn default() -> Self;
}
```

```rust
impl OutboundRateLimiter {
    pub fn new() -> Self;
    pub async fn acquire(&self, chat_id: i64);
    pub fn try_acquire_now(&self, chat_id: i64) -> bool;
    pub fn try_acquire_at(&self, chat_id: i64, now: Instant) -> Duration;
    pub fn pause_chat(&self, chat_id: i64, dur: Duration);
    pub fn pause_chat_at(&self, chat_id: i64, dur: Duration, now: Instant);
    pub fn pause_global(&self, dur: Duration);
    pub fn pause_global_at(&self, dur: Duration, now: Instant);
}
```

- `try_acquire_at` — Attempts to consume a token at `now`; returns `Duration::ZERO` on success or the minimum delay before retrying.

### telegram::relay

[Source](../../src/telegram/relay.rs)

```rust
pub const RELAY_CHANNEL_CAP: usize = 64;
pub fn format_relay_html(project_id: &str, text: &str, bot_token: Option<&str>) -> String;
```

#### RelayRequest

One authorized relay request queued from `fleet/tg_send` to the Telegram consumer.

```rust
pub struct RelayRequest {
    pub target: RelayTarget,
    pub text: String,
    pub reply_tx: oneshot::Sender<TgSendOutcome>,
}
```

Workspace types → [crates/harness-core/API.md#TgSendOutcome](../../../harness-core/API.md#tgsendoutcome).

### telegram::render

[Source](../../src/telegram/render.rs)

```rust
pub const MAX_CHUNK_CHARS: usize = 3900;
pub const MAX_CHUNKS_BEFORE_DOCUMENT: usize = 5;
pub const MAX_RENDER_DOCUMENT_BYTES: usize;
pub fn redact_for_telegram(text: &str, bot_token: Option<&str>) -> String;
pub fn escape_html(s: &str) -> String;
pub fn safe_html(text: &str, bot_token: Option<&str>) -> String;
pub fn render_text( raw: &str, bot_token: Option<&str>, preformatted: bool, doc_filename: &str, ) -> RenderedOutput;
pub fn split_html_preserving_pre(html: &str, max_chars: usize) -> Vec<String>;
pub fn render_progress_html(raw: &str, bot_token: Option<&str>) -> String;
pub fn html_to_plain_text(html: &str) -> String;
pub fn fallback_plain_html_chunks(failed_html: &str, max_chars: usize) -> Vec<String>;
pub fn format_ask_html(question: &str, bot_token: Option<&str>) -> String;
pub fn markdown_to_telegram_html(redacted: &str) -> String;
```

- `fallback_plain_html_chunks` — Converts failed/malformed Telegram HTML into readable plain text, then escapes and splits it safely for `parse_mode=HTML`.  Used when Telegram rejects a message with 400 "can't parse entities": tags are stripped (links become `TEXT (URL)`) so the user never sees literal `&lt;b&gt;` markup. The input was already redacted before Markdown conversion, so the plain text stays redacted too.
- `markdown_to_telegram_html` — Converts already-redacted Markdown text into safe Telegram HTML (`parse_mode=HTML`).  Precondition: `redacted` MUST already have passed through `redact_for_telegram` (or an equivalent secret redactor) before calling this function.

#### RenderedOutput

Rendered output ready to send to Telegram.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderedOutput {
    Chunks(Vec<String>),
    Document { caption: String, filename: String, bytes: Vec<u8>, },
}
```

Related server types — [`Document`](#document).

### telegram::session

[Source](../../src/telegram/session.rs)

```rust
pub const DEFAULT_IDLE_TTL: Duration;
```

#### ChatKey

Unique session key per chat (and optional forum topic thread).

```rust
pub type ChatKey = (i64, Option<i64>);
```

#### SessionPoolError

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPoolError {
    ChatBusy,
    PoolFullBusy,
}
```

```rust
impl std::fmt::Display for SessionPoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

#### SessionPool

```rust
pub struct SessionPool { /* opaque */ }
```

```rust
impl SessionPool {
    pub fn new(core: AdminCore, base_cfg: AdminAgentConfig, max_sessions: usize) -> Self;
    pub fn set_max_sessions(&self, max_sessions: usize);
    pub fn max_sessions(&self) -> usize;
    pub fn active_count(&self) -> usize;
    pub async fn acquire_for_turn( &self, key: ChatKey, ) -> Result<Arc<AdminAgent>, SessionPoolError>;
    pub fn get(&self, key: ChatKey) -> Option<Arc<AdminAgent>>;
    pub fn enqueue_for_busy_chat( &self, key: ChatKey, from: &str, kind: harness_core::inbox::InboxKind, text: &str, ) -> Result<(u64, usize), String>;
    pub async fn cancel(&self, key: ChatKey) -> bool;
    pub fn agents(&self) -> Vec<Arc<AdminAgent>>;
    pub async fn shutdown(&self);
}
```

- `acquire_for_turn` — Returns the existing session for `key` or allocates a new Telegram-safe `AdminAgent`. Evicts idle sessions older than `idle_ttl` (or LRU idle session when full).
- `enqueue_for_busy_chat` — Pushes a `Queued` or `Steer` item into the inbox of an existing busy chat session and returns `(id, len)`; rejects when no session exists or it is idle.
- `agents` — Returns all currently pooled `AdminAgent` instances.

Related server types — [`AdminAgent`](../admin/API.md#adminagent), [`AdminAgentConfig`](../admin/API.md#adminagentconfig), [`AdminCore`](../fleet/API.md#admincore).

### telegram::state

[Source](../../src/telegram/state.rs)

```rust
pub const STATE_FILE_NAME: &str;
pub const LOCK_FILE_NAME: &str;
pub const DEDUP_RING_CAPACITY: usize = 512;
```

#### TelegramStateFile

Persisted Telegram poller state (`0600` atomic replace via `store_util`).

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramStateFile {
    #[serde(default)]
    pub last_update_id: Option<i64>,
}
```

#### UpdateStateStore

Manages `last_update_id` persistence and in-memory crash-replay deduplication.

```rust
pub struct UpdateStateStore { /* opaque */ }
```

```rust
impl UpdateStateStore {
    pub fn open(data_dir: Option<&Path>) -> anyhow::Result<Self>;
    pub fn next_offset(&self) -> Option<i64>;
    pub fn last_update_id(&self) -> Option<i64>;
    pub fn accept_update(&mut self, update_id: i64) -> bool;
    pub fn commit_update_id(&mut self, update_id: i64) -> anyhow::Result<()>;
}
```

- `accept_update` — Returns `true` if `update_id` has not been processed in this session AND is strictly newer than the persisted `last_update_id` (deduplicating crash replays).

#### UpdateDedupRing

Bounded 512-entry deduplication ring for `update_id`s.

```rust
pub struct UpdateDedupRing { /* opaque */ }
```

```rust
impl UpdateDedupRing {
    pub fn new(cap: usize) -> Self;
    pub fn mark_if_new(&mut self, id: i64) -> bool;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
```

- `mark_if_new` — Inserts `id` and returns `true` if it was not already present.

#### PollerLock

Exclusive non-blocking singleton lock on `<data>/telegram.lock` held for the lifetime of `TelegramHub` in polling mode.

```rust
pub struct PollerLock { /* opaque */ }
```

```rust
impl PollerLock {
    pub fn acquire(data_dir: &Path) -> anyhow::Result<Self>;
    pub fn path(&self) -> &Path;
}
```

### telegram::targets

[Source](../../src/telegram/targets.rs)

#### ChatTarget

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatTarget {
    Main,
    Project { project_id: String },
}
```

#### ChatTargetEntry

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatTargetEntry {
    pub target: ChatTarget,
    pub set_by: i64,
    pub set_at: u64,
}
```

#### ChatTargetStore

```rust
pub struct ChatTargetStore { /* opaque */ }
```

```rust
impl ChatTargetStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self>;
    pub fn open_with_db( path: Option<PathBuf>, db: Arc<crate::db::ServerDb>, ) -> anyhow::Result<Self>;
    pub fn resolve(&self, chat_id: i64, thread_id: Option<i64>) -> ChatTarget;
    pub fn set( &self, chat_id: i64, thread_id: Option<i64>, target: ChatTarget, set_by: i64, ) -> Result<(), String>;
    pub fn clear(&self, chat_id: i64, thread_id: Option<i64>) -> Result<bool, String>;
    pub fn purge_project(&self, project_id: &str) -> Vec<(i64, Option<i64>)>;
    pub fn purge_chat(&self, chat_id: i64) -> usize;
    pub fn prune_with<F>(&self, keep: F) -> Vec<(String, String)> where F: FnMut(i64, Option<i64>, &ChatTarget) -> bool,;
}
```

- `open` — Loads `path`; `None` keeps everything in memory. Invalid contents are an error so the file is never silently overwritten.
- `prune_with` — Startup cleanup (archived projects, revoked chats). Returns `(key, project_id)` of the removed entries, with `main` for a Main Agent entry. `keep` runs under the store lock and must not call back into this store.

Related server types — [`Project`](../projects/API.md#project), [`ServerDb`](../db/API.md#serverdb).

### telegram::types

[Source](../../src/telegram/types.rs)

```rust
pub const MAX_BOT_COMMANDS: usize = 30;
```

#### ApiResponse

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct ApiResponse<T> {
    pub ok: bool,
    #[serde(default = "default_none")]
    pub result: Option<T>,
    #[serde(default)]
    pub error_code: Option<i64>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parameters: Option<ResponseParameters>,
}
```

#### ResponseParameters

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResponseParameters {
    #[serde(default)]
    pub retry_after: Option<u64>,
    #[serde(default)]
    pub migrate_to_chat_id: Option<i64>,
}
```

#### BotMe

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct BotMe {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub username: Option<String>,
}
```

#### BotCommand

One entry of the bot's slash-command menu.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotCommand {
    pub command: String,
    pub description: String,
}
```

```rust
impl BotCommand {
    pub fn new(command: impl Into<String>, description: impl Into<String>) -> Self;
    pub fn validate(&self) -> Result<(), String>;
    pub fn validate_list(commands: &[Self]) -> Result<(), String>;
}
```

#### Update

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct Update {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub edited_message: Option<Value>,
    #[serde(default)]
    pub channel_post: Option<Value>,
    #[serde(default)]
    pub edited_channel_post: Option<Value>,
    #[serde(default)]
    pub callback_query: Option<CallbackQuery>,
}
```

#### MessageEntity

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct MessageEntity {
    #[serde(rename = "type")]
    pub kind: String,
    pub offset: i64,
    pub length: i64,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub url: Option<String>,
}
```

#### Message

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub message_id: i64,
    #[serde(default)]
    pub message_thread_id: Option<i64>,
    #[serde(default)]
    pub from: Option<User>,
    #[serde(default)]
    pub sender_chat: Option<Chat>,
    pub chat: Chat,
    #[serde(default)]
    pub date: Option<i64>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub media_group_id: Option<String>,
    #[serde(default)]
    pub entities: Vec<MessageEntity>,
    #[serde(default)]
    pub caption_entities: Vec<MessageEntity>,
    #[serde(default)]
    pub forum_topic_created: Option<Value>,
    #[serde(default)]
    pub is_topic_message: Option<bool>,
    #[serde(default)]
    pub reply_to_message: Option<Box<Message>>,
    #[serde(default)]
    pub forward_origin: Option<Value>,
    #[serde(default)]
    pub forward_from: Option<Value>,
    #[serde(default)]
    pub forward_from_chat: Option<Value>,
    #[serde(default)]
    pub via_bot: Option<User>,
    #[serde(default)]
    pub photo: Vec<PhotoSize>,
    #[serde(default)]
    pub voice: Option<Voice>,
    #[serde(default)]
    pub audio: Option<Audio>,
    #[serde(default)]
    pub document: Option<Document>,
    #[serde(default)]
    pub video_note: Option<VideoNote>,
    #[serde(default)]
    pub animation: Option<Animation>,
    #[serde(default)]
    pub video: Option<Video>,
}
```

#### Animation

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Animation {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub thumbnail: Option<PhotoSize>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}
```

#### Video

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Video {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub thumbnail: Option<PhotoSize>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}
```

#### PhotoSize

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PhotoSize {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub file_size: Option<u64>,
}
```

#### Voice

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Voice {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}
```

#### Audio

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Audio {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}
```

#### Document

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Document {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}
```

#### VideoNote

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VideoNote {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub file_size: Option<u64>,
}
```

#### FileInfo

`getFile` result.

```rust
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FileInfo {
    pub file_id: String,
    #[serde(default)]
    pub file_unique_id: String,
    #[serde(default)]
    pub file_size: Option<u64>,
    #[serde(default)]
    pub file_path: Option<String>,
}
```

#### CallbackQuery

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub data: Option<String>,
}
```

#### User

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}
```

#### Chat

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}
```

#### InlineKeyboardMarkup

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlineKeyboardMarkup {
    pub inline_keyboard: Vec<Vec<InlineKeyboardButton>>,
}
```

```rust
impl InlineKeyboardMarkup {
    pub fn empty() -> Self;
}
```

#### InlineKeyboardButton

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlineKeyboardButton {
    pub text: String,
    pub callback_data: String,
}
```

```rust
impl InlineKeyboardButton {
    pub fn callback(text: impl Into<String>, callback_data: impl Into<String>) -> Self;
}
```

#### LinkPreviewOptions

```rust
#[derive(Debug, Clone, Serialize)]
pub struct LinkPreviewOptions {
    pub is_disabled: bool,
}
```

#### SendMessageRequest

```rust
#[derive(Debug, Clone, Serialize)]
pub struct SendMessageRequest {
    pub chat_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_thread_id: Option<i64>,
    pub text: String,
    pub parse_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<InlineKeyboardMarkup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_preview_options: Option<LinkPreviewOptions>,
}
```

#### EditMessageTextRequest

```rust
#[derive(Debug, Clone, Serialize)]
pub struct EditMessageTextRequest {
    pub chat_id: i64,
    pub message_id: i64,
    pub text: String,
    pub parse_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<InlineKeyboardMarkup>,
}
```

#### AnswerCallbackQueryRequest

```rust
#[derive(Debug, Clone, Serialize)]
pub struct AnswerCallbackQueryRequest {
    pub callback_query_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_alert: Option<bool>,
}
```

#### SendChatActionRequest

```rust
#[derive(Debug, Clone, Serialize)]
pub struct SendChatActionRequest {
    pub chat_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_thread_id: Option<i64>,
    pub action: String,
}
```

### telegram::yolo_cmd

[Source](../../src/telegram/yolo_cmd.rs)

#### YoloTarget

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YoloTarget {
    Main,
    Project(String),
}
```

#### YoloAction

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YoloAction {
    Enable { ttl_mins: u64 },
    Disable,
}
```

#### YoloCommand

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YoloCommand {
    pub target: YoloTarget,
    pub action: YoloAction,
}
```

Related server types — [`Project`](../projects/API.md#project).


### `/bugs` and triage notices

`/bugs list` marks untriaged records; `/bugs show` adds origin, triage state, `duplicate_of` and the raw report. `TelegramHub::notify_admins_html` (crate-private) sends triage notices to approval Admin chats only, never Notify chats.
