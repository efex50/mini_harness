//! U5 `serve.toml`: a small TOML subset (flat keys or one `[server]` table; strings, integers,
//! booleans and string arrays), parsed without extra dependencies. The operator-only design
//! tables additionally take one-line inline tables (`budget`, `chair`) and decimal costs.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};

use crate::admin::recording::ShellRecording;
use crate::config::{BackendPreset, parse_backend_name};
use crate::main_agent::workflow::{DesignConfig, PanelConfig, PanelistConfig};
use crate::profile::SecurityProfile;
use crate::telegram::config::{
    ChatRole, TelegramChatRule, TelegramFileConfig, TelegramMode, TelegramRoute, TelegramUserRule,
};
use crate::update::UpdateConfig;
use harness_agent::settings::{CustomBackendSpec, parse_target_spec};
use workflow_core::design_loop::{ChairSpec, OnUnavailable, QuorumMode, RoundMode};

pub const CONFIG_FILE_NAME: &str = "serve.toml";

#[derive(Debug, Clone, PartialEq, Eq)]
enum TomlValue {
    Str(String),
    Int(i64),
    Bool(bool),
    StrArray(Vec<String>),
    IntArray(Vec<i64>),
    EmptyArray,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TableSection {
    Panel(String),
    Panelist(String),
    CustomBackend(String),
    MediaReader,
    Update,
    Server,
    Telegram,
    TelegramUser,
    TelegramChat,
}

#[derive(Default)]
struct PendingUser {
    id: Option<i64>,
    name: Option<String>,
}

#[derive(Default)]
struct PendingChat {
    id: Option<i64>,
    thread_id: Option<i64>,
    role: Option<ChatRole>,
    users: Vec<i64>,
    events: Vec<String>,
    approvals: bool,
}

/// Contents of `serve.toml`. Relative paths are resolved against the file's directory.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServeConfig {
    pub profile: Option<SecurityProfile>,
    pub listen: Option<String>,
    pub backend: Option<BackendPreset>,
    pub cmd: Option<String>,
    pub admin_listen: Option<String>,
    pub admin_host: Vec<String>,
    pub admin_insecure: Option<bool>,
    pub admin_token_file: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    pub worker_token_file: Option<PathBuf>,
    pub ctl_token_file: Option<PathBuf>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub token_store: Option<PathBuf>,
    pub audit_log: Option<PathBuf>,
    pub no_audit_log: Option<bool>,
    pub max_acp: Option<usize>,
    pub remote_idle_release_secs: Option<u64>,
    pub remote_use_accounts: Option<bool>,
    pub remote_allow_account_pin: Option<bool>,
    /// Interval in seconds between enabled-account health probes (`0` disables; default `3600`).
    pub account_health_interval_secs: Option<u64>,
    /// Default timeout in seconds for Middle Manager handoffs and direct project turns (`0` = unlimited).
    pub manager_timeout_secs: Option<u64>,
    pub allow_agent_tools: Option<bool>,
    pub admin_agent_autoapprove: Option<bool>,
    pub require_worker_approval: Option<bool>,
    pub disable_legacy_worker_token: Option<bool>,
    pub shell_recording: Option<ShellRecording>,
    pub shell_record_input: Option<bool>,
    pub proxy_protocol_from: Vec<String>,
    pub telegram: TelegramFileConfig,
    /// `[design.panels.*]` and `[custom_backends.*]`; operator configuration only.
    pub design: DesignConfig,
    /// `[media_reader] vision = "backend/model"`: reads media the Main Agent cannot.
    pub media_vision: Option<String>,
    pub media_audio: Option<String>,
    /// `[update]`: operator settings for the self-update feature.
    pub update: UpdateConfig,
}

impl ServeConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let mut cfg =
            Self::parse(&raw).with_context(|| format!("invalid config {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new(""));
        for p in [
            &mut cfg.admin_token_file,
            &mut cfg.token_file,
            &mut cfg.worker_token_file,
            &mut cfg.ctl_token_file,
            &mut cfg.tls_cert,
            &mut cfg.tls_key,
            &mut cfg.token_store,
            &mut cfg.audit_log,
            &mut cfg.telegram.bot_token_file,
            &mut cfg.telegram.webhook_secret_file,
        ]
        .into_iter()
        .flatten()
        {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        }
        Ok(cfg)
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let mut cfg = Self::default();
        let mut section = TableSection::Server;
        let mut seen_server = std::collections::HashSet::new();
        let mut seen_telegram = std::collections::HashSet::new();
        let mut seen_entry = std::collections::HashSet::new();
        let mut pending_user: Option<PendingUser> = None;
        let mut pending_chat: Option<PendingChat> = None;

        let flush_pending = |cfg: &mut ServeConfig,
                             pu: &mut Option<PendingUser>,
                             pc: &mut Option<PendingChat>|
         -> anyhow::Result<()> {
            if let Some(u) = pu.take() {
                let id =
                    u.id.ok_or_else(|| anyhow!("[[telegram.users]] missing `id`"))?;
                let name = u
                    .name
                    .ok_or_else(|| anyhow!("[[telegram.users]] missing `name`"))?;
                cfg.telegram.users.push(TelegramUserRule { id, name });
            }
            if let Some(c) = pc.take() {
                let id =
                    c.id.ok_or_else(|| anyhow!("[[telegram.chats]] missing `id`"))?;
                let role = c
                    .role
                    .ok_or_else(|| anyhow!("[[telegram.chats]] missing `role`"))?;
                let approvals = if role == ChatRole::Notify {
                    false
                } else {
                    c.approvals
                };
                cfg.telegram.chats.push(TelegramChatRule {
                    id,
                    thread_id: c.thread_id,
                    role,
                    users: c.users,
                    events: c.events,
                    approvals,
                });
            }
            Ok(())
        };

        let mut lines = raw.lines().enumerate();
        while let Some((index, line)) = lines.next() {
            let number = index + 1;
            let mut text = strip_comment(line).trim().to_string();
            if text.is_empty() {
                continue;
            }
            if text.starts_with('[') {
                flush_pending(&mut cfg, &mut pending_user, &mut pending_chat)
                    .with_context(|| format!("line {number}"))?;
                seen_entry.clear();
                if let Some(table) = cfg
                    .open_design_table(&text)
                    .with_context(|| format!("line {number}"))?
                {
                    section = table;
                    continue;
                }
                match text.as_str() {
                    "[server]" => section = TableSection::Server,
                    "[telegram]" => section = TableSection::Telegram,
                    "[update]" => section = TableSection::Update,
                    "[[telegram.users]]" => {
                        section = TableSection::TelegramUser;
                        pending_user = Some(PendingUser::default());
                    }
                    "[[telegram.chats]]" => {
                        section = TableSection::TelegramChat;
                        pending_chat = Some(PendingChat::default());
                    }
                    t if t == "[oidc]" || t.starts_with("[oidc.") => bail!(
                        "line {number}: the `[oidc]` table is no longer supported: browser SSO was removed with the web UI; use bearer tokens for the Admin API"
                    ),
                    _ => bail!(
                        "line {number}: unknown table `{text}` (supported: [server], [telegram], [update], [[telegram.users]], [[telegram.chats]])"
                    ),
                }
                continue;
            }
            // Arrays may span several lines.
            while text
                .split_once('=')
                .is_some_and(|(_, v)| v.trim().starts_with('[') && !v.trim().ends_with(']'))
            {
                let Some((_, next)) = lines.next() else {
                    bail!("line {number}: unterminated array");
                };
                text.push(' ');
                text.push_str(strip_comment(next).trim());
            }
            let (key, value) = text
                .split_once('=')
                .ok_or_else(|| anyhow!("line {number}: expected `key = value`"))?;
            let key = key.trim();
            if let TableSection::Panel(name) = &section {
                if !seen_entry.insert(key.to_string()) {
                    bail!("line {number}: duplicate key `{key}`");
                }
                let panel = cfg.design.panels.get_mut(name).expect("panel opened");
                set_panel(panel, key, value.trim())
                    .with_context(|| format!("line {number}: panel key `{key}`"))?;
                continue;
            }
            let value = parse_value(value.trim()).with_context(|| format!("line {number}"))?;

            match &section {
                TableSection::Panel(_) => {}
                TableSection::Panelist(name) => {
                    if !seen_entry.insert(key.to_string()) {
                        bail!("line {number}: duplicate key `{key}`");
                    }
                    let panelist = cfg
                        .design
                        .panels
                        .get_mut(name)
                        .and_then(|p| p.panelists.last_mut())
                        .expect("panelist opened");
                    match (key, value) {
                        ("id", TomlValue::Str(s)) => panelist.id = s,
                        ("target", TomlValue::Str(s)) => panelist.target = s,
                        ("reasoning", TomlValue::Str(s)) => panelist.reasoning = Some(s),
                        ("fallback", TomlValue::StrArray(v)) => panelist.fallback = v,
                        ("fallback", TomlValue::EmptyArray) => panelist.fallback = Vec::new(),
                        _ => bail!("line {number}: invalid panelist key `{key}`"),
                    }
                }
                TableSection::CustomBackend(name) => {
                    if !seen_entry.insert(key.to_string()) {
                        bail!("line {number}: duplicate key `{key}`");
                    }
                    let backend = cfg
                        .design
                        .custom_backends
                        .get_mut(name)
                        .expect("backend opened");
                    match (key, value) {
                        ("cmd", TomlValue::Str(s)) => backend.cmd = s,
                        ("args", TomlValue::StrArray(v)) => backend.args = v,
                        ("args", TomlValue::EmptyArray) => backend.args = Vec::new(),
                        _ => bail!("line {number}: invalid custom backend key `{key}`"),
                    }
                }
                TableSection::MediaReader => {
                    if !seen_entry.insert(key.to_string()) {
                        bail!("line {number}: duplicate key `{key}`");
                    }
                    match (key, value) {
                        ("vision", TomlValue::Str(s)) => cfg.media_vision = Some(s),
                        ("audio", TomlValue::Str(s)) => cfg.media_audio = Some(s),
                        _ => bail!("line {number}: invalid [media_reader] key `{key}`"),
                    }
                }
                TableSection::Update => {
                    if !seen_entry.insert(key.to_string()) {
                        bail!("line {number}: duplicate key `{key}` in [update]");
                    }
                    cfg.set_update(key, value)
                        .with_context(|| format!("line {number}: [update] key `{key}`"))?;
                }
                TableSection::Server => {
                    if !seen_server.insert(key.to_string()) {
                        bail!("line {number}: duplicate key `{key}`");
                    }
                    cfg.set(key, value)
                        .with_context(|| format!("line {number}: key `{key}`"))?;
                }
                TableSection::Telegram => {
                    if !seen_telegram.insert(key.to_string()) {
                        bail!("line {number}: duplicate key `{key}` in [telegram]");
                    }
                    cfg.set_telegram(key, value)
                        .with_context(|| format!("line {number}: [telegram] key `{key}`"))?;
                }
                TableSection::TelegramUser => {
                    if !seen_entry.insert(key.to_string()) {
                        bail!("line {number}: duplicate key `{key}` in [[telegram.users]]");
                    }
                    let u = pending_user.as_mut().expect("pending_user initialized");
                    match (key, value) {
                        ("id", TomlValue::Int(i)) => u.id = Some(i),
                        ("id", _) => bail!("line {number}: `id` must be an integer"),
                        ("name", TomlValue::Str(s)) => u.name = Some(s),
                        ("name", _) => bail!("line {number}: `name` must be a string"),
                        _ => bail!("line {number}: unknown key `{key}` in [[telegram.users]]"),
                    }
                }
                TableSection::TelegramChat => {
                    if !seen_entry.insert(key.to_string()) {
                        bail!("line {number}: duplicate key `{key}` in [[telegram.chats]]");
                    }
                    let c = pending_chat.as_mut().expect("pending_chat initialized");
                    match (key, value) {
                        ("id", TomlValue::Int(i)) => c.id = Some(i),
                        ("id", _) => bail!("line {number}: `id` must be an integer"),
                        ("thread_id", TomlValue::Int(i)) => c.thread_id = Some(i),
                        ("thread_id", _) => bail!("line {number}: `thread_id` must be an integer"),
                        ("role", TomlValue::Str(s)) => {
                            c.role = Some(match s.to_ascii_lowercase().as_str() {
                                "admin" => ChatRole::Admin,
                                "notify" => ChatRole::Notify,
                                _ => bail!("line {number}: `role` must be `admin` or `notify`"),
                            });
                        }
                        ("role", _) => bail!("line {number}: `role` must be a string"),
                        ("users", TomlValue::IntArray(v)) => c.users = v,
                        ("users", TomlValue::EmptyArray) => c.users = Vec::new(),
                        ("users", _) => {
                            bail!("line {number}: `users` must be an array of integers")
                        }
                        ("events", TomlValue::StrArray(v)) => c.events = v,
                        ("events", TomlValue::EmptyArray) => c.events = Vec::new(),
                        ("events", _) => {
                            bail!("line {number}: `events` must be an array of strings")
                        }
                        ("approvals", TomlValue::Bool(b)) => c.approvals = b,
                        ("approvals", _) => bail!("line {number}: `approvals` must be a boolean"),
                        _ => bail!("line {number}: unknown key `{key}` in [[telegram.chats]]"),
                    }
                }
            }
        }
        flush_pending(&mut cfg, &mut pending_user, &mut pending_chat)?;
        if let Some((name, _)) = cfg
            .design
            .custom_backends
            .iter()
            .find(|(_, b)| b.cmd.trim().is_empty())
        {
            bail!("[custom_backends.{name}] is missing `cmd`");
        }
        cfg.design.validate()?;
        for spec in [&cfg.media_vision, &cfg.media_audio].into_iter().flatten() {
            parse_target_spec(spec, &cfg.design.custom_backends)
                .with_context(|| format!("[media_reader] target `{spec}`"))?;
        }
        Ok(cfg)
    }

    /// Creates the entry behind a design/media table header; `None` for other tables.
    fn open_design_table(&mut self, header: &str) -> anyhow::Result<Option<TableSection>> {
        if header == "[media_reader]" {
            return Ok(Some(TableSection::MediaReader));
        }
        let inner = |open: &str, close: &str| {
            header
                .strip_prefix(open)
                .and_then(|rest| rest.strip_suffix(close))
        };
        if let Some(name) = inner("[[design.panels.", ".panelist]]") {
            let panel = self
                .design
                .panels
                .get_mut(name)
                .ok_or_else(|| anyhow!("define [design.panels.{name}] first"))?;
            panel.panelists.push(PanelistConfig::default());
            return Ok(Some(TableSection::Panelist(name.to_string())));
        }
        if let Some(name) = inner("[design.panels.", "]") {
            let panel = PanelConfig {
                grounding_project: true,
                ..PanelConfig::default()
            };
            if self.design.panels.insert(name.to_string(), panel).is_some() {
                bail!("duplicate table {header}");
            }
            return Ok(Some(TableSection::Panel(name.to_string())));
        }
        if let Some(name) = inner("[custom_backends.", "]") {
            let backend = CustomBackendSpec {
                cmd: String::new(),
                args: Vec::new(),
            };
            if self
                .design
                .custom_backends
                .insert(name.to_string(), backend)
                .is_some()
            {
                bail!("duplicate table {header}");
            }
            return Ok(Some(TableSection::CustomBackend(name.to_string())));
        }
        Ok(None)
    }

    fn set_update(&mut self, key: &str, value: TomlValue) -> anyhow::Result<()> {
        let string = |v: TomlValue| match v {
            TomlValue::Str(s) => Ok(s),
            _ => Err(anyhow!("expected a string")),
        };
        let boolean = |v: TomlValue| match v {
            TomlValue::Bool(b) => Ok(b),
            _ => Err(anyhow!("expected true or false")),
        };
        let uint = |v: TomlValue| match v {
            TomlValue::Int(i) => u64::try_from(i).map_err(|_| anyhow!("must not be negative")),
            _ => Err(anyhow!("expected an integer")),
        };
        let list = |v: TomlValue| match v {
            TomlValue::StrArray(a) => Ok(a),
            TomlValue::EmptyArray => Ok(Vec::new()),
            TomlValue::Str(s) => Ok(vec![s]),
            _ => Err(anyhow!("expected an array of strings")),
        };
        let u = &mut self.update;
        match key {
            "source_repo" => u.source_repo = string(value)?,
            "git_remote" => u.git_remote = string(value)?,
            "git_branch" => u.git_branch = string(value)?,
            "allow_pull" => u.allow_pull = boolean(value)?,
            "require_clean_tree_for_pull" => u.require_clean_tree_for_pull = boolean(value)?,
            "cargo_bin" => u.cargo_bin = Some(string(value)?),
            // Retired with the web UI: accepted for one release so existing files keep
            // loading; the value is never read or printed.
            "bun_bin" => warn_retired_key("[update] bun_bin"),
            "install_dir" => u.install_dir = Some(PathBuf::from(string(value)?)),
            "services" => u.services = list(value)?,
            "allowed_url_prefixes" => u.allowed_url_prefixes = list(value)?,
            "allowed_local_dirs" => {
                u.allowed_local_dirs = list(value)?.into_iter().map(PathBuf::from).collect();
            }
            "build_timeout_secs" => u.build_timeout_secs = uint(value)?,
            "max_download_bytes" => u.max_download_bytes = uint(value)?,
            _ => bail!("unknown key"),
        }
        Ok(())
    }

    fn set_telegram(&mut self, key: &str, value: TomlValue) -> anyhow::Result<()> {
        let string = |v: TomlValue| match v {
            TomlValue::Str(s) => Ok(s),
            _ => Err(anyhow!("expected a string")),
        };
        let path = |v: TomlValue| string(v).map(PathBuf::from);
        let boolean = |v: TomlValue| match v {
            TomlValue::Bool(b) => Ok(b),
            _ => Err(anyhow!("expected true or false")),
        };
        let uint = |v: TomlValue| match v {
            TomlValue::Int(i) => u64::try_from(i).map_err(|_| anyhow!("must not be negative")),
            _ => Err(anyhow!("expected an integer")),
        };
        match key {
            "enabled" => self.telegram.enabled = Some(boolean(value)?),
            "mode" => {
                let s = string(value)?;
                self.telegram.mode = Some(
                    <TelegramMode as clap::ValueEnum>::from_str(&s, true)
                        .map_err(|_| anyhow!("expected poll or webhook"))?,
                );
            }
            "bot_token_file" => self.telegram.bot_token_file = Some(path(value)?),
            "webhook_secret_file" => self.telegram.webhook_secret_file = Some(path(value)?),
            "webhook_path_id" => self.telegram.webhook_path_id = Some(string(value)?),
            "max_sessions" => self.telegram.max_sessions = Some(usize::try_from(uint(value)?)?),
            "approval_ttl_secs" => self.telegram.approval_ttl_secs = Some(uint(value)?),
            "approval_delete_after_secs" => {
                self.telegram.approval_delete_after_secs = Some(uint(value)?);
            }
            "route" => {
                self.telegram.route = Some(match string(value)?.as_str() {
                    "main" => TelegramRoute::Main,
                    "admin" => TelegramRoute::Admin,
                    _ => bail!("expected main or admin"),
                });
            }
            _ => bail!("unknown key"),
        }
        Ok(())
    }

    fn set(&mut self, key: &str, value: TomlValue) -> anyhow::Result<()> {
        let string = |v: TomlValue| match v {
            TomlValue::Str(s) => Ok(s),
            _ => Err(anyhow!("expected a string")),
        };
        let path = |v: TomlValue| string(v).map(PathBuf::from);
        let boolean = |v: TomlValue| match v {
            TomlValue::Bool(b) => Ok(b),
            _ => Err(anyhow!("expected true or false")),
        };
        let uint = |v: TomlValue| match v {
            TomlValue::Int(i) => u64::try_from(i).map_err(|_| anyhow!("must not be negative")),
            _ => Err(anyhow!("expected an integer")),
        };
        let list = |v: TomlValue| match v {
            TomlValue::StrArray(a) => Ok(a),
            TomlValue::EmptyArray => Ok(Vec::new()),
            TomlValue::Str(s) => Ok(vec![s]),
            _ => Err(anyhow!("expected an array of strings")),
        };
        match key {
            "profile" => {
                let s = string(value)?;
                self.profile = Some(
                    <SecurityProfile as clap::ValueEnum>::from_str(&s, true)
                        .map_err(|_| anyhow!("expected dev, lan or internet"))?,
                );
            }
            "listen" => self.listen = Some(string(value)?),
            "backend" => self.backend = Some(parse_backend_name(&string(value)?)?),
            "cmd" => self.cmd = Some(string(value)?),
            "admin_listen" => self.admin_listen = Some(string(value)?),
            "admin_host" => self.admin_host = list(value)?,
            "admin_insecure" => self.admin_insecure = Some(boolean(value)?),
            "admin_token_file" => self.admin_token_file = Some(path(value)?),
            "token_file" => self.token_file = Some(path(value)?),
            "worker_token_file" => self.worker_token_file = Some(path(value)?),
            "ctl_token_file" => self.ctl_token_file = Some(path(value)?),
            "tls_cert" => self.tls_cert = Some(path(value)?),
            "tls_key" => self.tls_key = Some(path(value)?),
            "token_store" => self.token_store = Some(path(value)?),
            "audit_log" => self.audit_log = Some(path(value)?),
            "no_audit_log" => self.no_audit_log = Some(boolean(value)?),
            "max_acp" => self.max_acp = Some(usize::try_from(uint(value)?)?),
            "remote_idle_release_secs" => self.remote_idle_release_secs = Some(uint(value)?),
            "remote_use_accounts" => self.remote_use_accounts = Some(boolean(value)?),
            "remote_allow_account_pin" => self.remote_allow_account_pin = Some(boolean(value)?),
            "account_health_interval_secs" => {
                self.account_health_interval_secs = Some(uint(value)?);
            }
            "manager_timeout_secs" => self.manager_timeout_secs = Some(uint(value)?),
            "allow_agent_tools" => self.allow_agent_tools = Some(boolean(value)?),
            "admin_agent_autoapprove" => self.admin_agent_autoapprove = Some(boolean(value)?),
            "require_worker_approval" => self.require_worker_approval = Some(boolean(value)?),
            "disable_legacy_worker_token" => {
                self.disable_legacy_worker_token = Some(boolean(value)?);
            }
            "shell_recording" => {
                let s = string(value)?;
                self.shell_recording = Some(
                    <ShellRecording as clap::ValueEnum>::from_str(&s, true)
                        .map_err(|_| anyhow!("expected off, optional or required"))?,
                );
            }
            "shell_record_input" => self.shell_record_input = Some(boolean(value)?),
            "proxy_protocol_from" => self.proxy_protocol_from = list(value)?,
            // Retired with browser RDP: accepted for one release; the value is never read.
            "guacd_addr" => warn_retired_key("guacd_addr"),
            _ => bail!("unknown key"),
        }
        Ok(())
    }
}

/// Notes on stderr that a config key was retired (key name only; the value is never echoed).
fn warn_retired_key(key: &str) {
    eprintln!("[config] WARNING: `{key}` is retired (the web UI was removed) and is ignored");
}

/// `{ a = 1, b = "x" }` into raw key/value pairs (no nesting, no commas inside strings).
fn inline_table(raw: &str) -> anyhow::Result<Vec<(&str, &str)>> {
    let inner = raw
        .strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
        .ok_or_else(|| anyhow!("expected a one-line inline table"))?;
    inner
        .split(',')
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            pair.split_once('=')
                .map(|(k, v)| (k.trim(), v.trim()))
                .ok_or_else(|| anyhow!("expected `key = value` in inline table"))
        })
        .collect()
}

fn set_panel(panel: &mut PanelConfig, key: &str, raw: &str) -> anyhow::Result<()> {
    if key == "budget" {
        for (k, v) in inline_table(raw)? {
            let int = || {
                v.parse::<u64>()
                    .map_err(|_| anyhow!("`{k}` must be an integer"))
            };
            match k {
                "per_call_timeout_secs" => panel.budget.per_call_timeout_secs = int()?,
                "max_calls" => panel.budget.max_calls = u32::try_from(int()?)?,
                "max_tokens" => panel.budget.max_tokens = Some(int()?),
                "max_cost_usd" => {
                    let cost: f64 = v.parse().map_err(|_| anyhow!("`{k}` must be a number"))?;
                    if !cost.is_finite() || cost < 0.0 {
                        bail!("`{k}` must be a non-negative number");
                    }
                    panel.budget.max_cost_usd = Some(cost);
                }
                _ => bail!("unknown budget key `{k}`"),
            }
        }
        return Ok(());
    }
    if key == "chair" && raw.starts_with('{') {
        let [("panelist", id)] = inline_table(raw)?[..] else {
            bail!("expected {{ panelist = \"<id>\" }}");
        };
        let (id, _) = parse_string(id)?;
        panel.cfg.chair = ChairSpec::Panelist(id);
        return Ok(());
    }
    let value = parse_value(raw)?;
    let text = || match &value {
        TomlValue::Str(s) => Ok(s.as_str()),
        _ => Err(anyhow!("expected a string")),
    };
    let count = || match value {
        TomlValue::Int(i) => u32::try_from(i).map_err(|_| anyhow!("out of range")),
        _ => Err(anyhow!("expected an integer")),
    };
    match key {
        "chair" => {
            panel.cfg.chair = match text()? {
                "initiator" => ChairSpec::Initiator,
                "main" => ChairSpec::Main,
                _ => bail!("expected \"initiator\", \"main\" or {{ panelist = \"<id>\" }}"),
            };
        }
        "mode" => {
            panel.cfg.mode = match text()? {
                "parallel" => RoundMode::Parallel,
                "sequential" => RoundMode::Sequential,
                _ => bail!("expected parallel or sequential"),
            };
        }
        "quorum" => {
            panel.cfg.quorum_mode = match text()? {
                "2/3" => QuorumMode::TwoThirds,
                "unanimous" => QuorumMode::Unanimous,
                _ => bail!("expected 2/3 or unanimous"),
            };
        }
        "on_unavailable" => {
            panel.cfg.on_unavailable = match text()? {
                "pause" => OnUnavailable::Pause,
                "drop" => OnUnavailable::Drop,
                _ => bail!("expected pause or drop"),
            };
        }
        "grounding" => {
            panel.grounding_project = match text()? {
                "project" => true,
                "none" => false,
                _ => bail!("expected project or none"),
            };
        }
        "max_rounds" => panel.cfg.max_rounds = count()?,
        "min_voters" => panel.cfg.min_voters = count()?,
        _ => bail!("unknown key"),
    }
    Ok(())
}

/// Removes a trailing `#` comment that is not inside a quoted string.
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..i],
            None => {}
        }
    }
    line
}

/// Parses one quoted string at the start of `s`, returning it and the remainder.
fn parse_string(s: &str) -> anyhow::Result<(String, &str)> {
    let mut chars = s.char_indices();
    let quote = match chars.next() {
        Some((_, q @ ('"' | '\''))) => q,
        _ => bail!("expected a quoted string"),
    };
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        if c == quote {
            return Ok((out, &s[i + 1..]));
        }
        if c == '\\' && quote == '"' {
            out.push(match chars.next() {
                Some((_, '"')) => '"',
                Some((_, '\\')) => '\\',
                Some((_, 'n')) => '\n',
                Some((_, 't')) => '\t',
                _ => bail!("unsupported escape sequence"),
            });
        } else {
            out.push(c);
        }
    }
    bail!("unterminated string")
}

fn parse_value(s: &str) -> anyhow::Result<TomlValue> {
    if s.starts_with(['"', '\'']) {
        let (value, rest) = parse_string(s)?;
        if !rest.trim().is_empty() {
            bail!("unexpected text after string");
        }
        return Ok(TomlValue::Str(value));
    }
    if let Some(inner) = s.strip_prefix('[') {
        let mut rest = inner
            .strip_suffix(']')
            .ok_or_else(|| anyhow!("unterminated array"))?
            .trim();
        if rest.is_empty() {
            return Ok(TomlValue::EmptyArray);
        }
        if rest.starts_with(['"', '\'']) {
            let mut items = Vec::new();
            while !rest.is_empty() {
                let (item, after) = parse_string(rest)?;
                items.push(item);
                let after = after.trim_start();
                rest = match after.strip_prefix(',') {
                    Some(next) => next.trim_start(),
                    None if after.is_empty() => after,
                    None => bail!("expected `,` between array items"),
                };
            }
            return Ok(TomlValue::StrArray(items));
        }
        let mut ints = Vec::new();
        while !rest.is_empty() {
            let end = rest
                .find(|c: char| c == ',' || c.is_whitespace())
                .unwrap_or(rest.len());
            let token = &rest[..end];
            let n: i64 = token
                .parse()
                .map_err(|_| anyhow!("expected integer array item, got `{token}`"))?;
            ints.push(n);
            let after = rest[end..].trim_start();
            rest = match after.strip_prefix(',') {
                Some(next) => next.trim_start(),
                None if after.is_empty() => after,
                None => bail!("expected `,` between array items"),
            };
        }
        return Ok(TomlValue::IntArray(ints));
    }
    match s {
        "true" => Ok(TomlValue::Bool(true)),
        "false" => Ok(TomlValue::Bool(false)),
        _ => s
            .parse()
            .map(TomlValue::Int)
            .map_err(|_| anyhow!("unsupported value `{s}` (quote strings)")),
    }
}

/// Quotes `s` as a TOML basic string.
pub fn toml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tables_comments_and_multiline_arrays() {
        let cfg = ServeConfig::parse(
            r##"
# comment
[server]
profile = "lan"            # trailing comment
listen = '0.0.0.0:7878'
max_acp = 3
admin_insecure = false
admin_host = [
  "a.example",  # first
  "b#c",
]
proxy_protocol_from = ["127.0.0.1/32", "::1/128"]
shell_recording = "required"
cmd = "echo \"hi\""
"##,
        )
        .unwrap();
        assert_eq!(cfg.profile, Some(SecurityProfile::Lan));
        assert_eq!(cfg.listen.as_deref(), Some("0.0.0.0:7878"));
        assert_eq!(cfg.max_acp, Some(3));
        assert_eq!(cfg.admin_insecure, Some(false));
        assert_eq!(cfg.admin_host, ["a.example", "b#c"]);
        assert_eq!(cfg.proxy_protocol_from.len(), 2);
        assert_eq!(cfg.shell_recording, Some(ShellRecording::Required));
        assert_eq!(cfg.cmd.as_deref(), Some("echo \"hi\""));
    }

    #[test]
    fn update_table_overrides_defaults_and_is_optional() {
        let none = ServeConfig::parse("listen = \"127.0.0.1:1\"\n").unwrap();
        assert_eq!(none.update, UpdateConfig::default());

        let cfg = ServeConfig::parse(
            r#"
[update]
source_repo = "/srv/mh"
git_branch = "release"
allow_pull = false
install_dir = "/opt/bin"
services = ["a.service"]
allowed_url_prefixes = ["https://dl.example.com/"]
allowed_local_dirs = ["/srv/drop"]
build_timeout_secs = 60
"#,
        )
        .unwrap();
        assert_eq!(cfg.update.source_repo, "/srv/mh");
        assert_eq!(cfg.update.git_branch, "release");
        assert_eq!(cfg.update.git_remote, "origin");
        assert!(!cfg.update.allow_pull && cfg.update.require_clean_tree_for_pull);
        assert_eq!(cfg.update.install_dir, Some(PathBuf::from("/opt/bin")));
        assert_eq!(cfg.update.services, ["a.service"]);
        assert_eq!(cfg.update.allowed_local_dirs, [PathBuf::from("/srv/drop")]);
        assert_eq!(cfg.update.build_timeout_secs, 60);
        assert!(ServeConfig::parse("[update]\nsource_rep = \"x\"\n").is_err());
        assert!(ServeConfig::parse("[update]\nallow_pull = \"yes\"\n").is_err());
    }

    #[test]
    fn design_panels_and_route() {
        let cfg = ServeConfig::parse(
            r#"
[telegram]
route = "admin"
[custom_backends.astra]
cmd = "/opt/astra/bin/astra-acp"
args = ["--acp"]
[design.panels.default]
chair = { panelist = "opus" }
quorum = "unanimous"
budget = { max_calls = 7, max_cost_usd = 1.5 }
[[design.panels.default.panelist]]
id = "opus"
target = "claude/opus"
fallback = ["custom:astra/gpt"]
[media_reader]
vision = "claude/opus"
"#,
        )
        .unwrap();
        let panel = &cfg.design.panels["default"];
        assert_eq!(panel.cfg.chair, ChairSpec::Panelist("opus".into()));
        assert_eq!(panel.budget.max_calls, 7);
        assert_eq!(panel.budget.max_cost_usd, Some(1.5));
        assert_eq!(panel.panelists.len(), 1);
        assert_eq!(cfg.telegram.route, Some(TelegramRoute::Admin));
        assert!(ServeConfig::parse("[design.panels.x]").is_err());
        assert!(ServeConfig::parse("[media_reader]\nvision = \"custom:missing/m\"").is_err());
    }

    #[test]
    fn retired_keys_warn_and_are_ignored_and_oidc_table_is_rejected() {
        // Legacy browser-only settings still load (value is not validated or kept).
        ServeConfig::parse("guacd_addr = \"192.0.2.1:4822\"").unwrap();
        ServeConfig::parse("[update]\nbun_bin = \"/opt/bun\"").unwrap();
        // The retired SSO table gets an explicit diagnostic that never echoes config values.
        let err = ServeConfig::parse("[oidc]\nclient_secret = \"s3cr3t-value\"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[oidc]") && err.contains("bearer"), "{err}");
        assert!(!err.contains("s3cr3t-value"), "{err}");
    }

    #[test]
    fn rejects_typos_and_bad_types() {
        for bad in [
            "requre_worker_approval = true",
            "max_acp = \"3\"",
            "max_acp = -1",
            "[admin]",
            "listen = unquoted",
            "listen = \"a\"\nlisten = \"b\"",
            "profile = \"prod\"",
            "admin_host = [\"a\" \"b\"]",
            "admin_host = [",
        ] {
            assert!(ServeConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn relative_paths_resolve_against_the_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE_NAME);
        std::fs::write(
            &path,
            "token_store = \"tokens.json\"\ntls_cert = \"/abs/c\"\n",
        )
        .unwrap();
        let cfg = ServeConfig::load(&path).unwrap();
        assert_eq!(cfg.token_store.unwrap(), dir.path().join("tokens.json"));
        assert_eq!(cfg.tls_cert.unwrap(), PathBuf::from("/abs/c"));
    }

    #[test]
    fn manager_and_build_timeout_zero_parse_cleanly() {
        let cfg =
            ServeConfig::parse("manager_timeout_secs = 0\n[update]\nbuild_timeout_secs = 0\n")
                .unwrap();
        assert_eq!(cfg.manager_timeout_secs, Some(0));
        assert_eq!(cfg.update.build_timeout_secs, 0);

        let pos = ServeConfig::parse("manager_timeout_secs = 900\n").unwrap();
        assert_eq!(pos.manager_timeout_secs, Some(900));
        assert!(ServeConfig::parse("manager_timeout_secs = -1\n").is_err());
    }

    #[test]
    fn remote_account_flags_parse_booleans() {
        let defaults = ServeConfig::parse("listen = \"127.0.0.1:1\"\n").unwrap();
        assert_eq!(defaults.remote_use_accounts, None);
        assert_eq!(defaults.remote_allow_account_pin, None);

        let cfg =
            ServeConfig::parse("remote_use_accounts = false\nremote_allow_account_pin = false\n")
                .unwrap();
        assert_eq!(cfg.remote_use_accounts, Some(false));
        assert_eq!(cfg.remote_allow_account_pin, Some(false));

        assert!(ServeConfig::parse("remote_use_accounts = \"yes\"\n").is_err());
        assert!(ServeConfig::parse("remote_allow_account_pin = 1\n").is_err());
    }

    #[test]
    fn account_health_interval_parses_uint_and_zero() {
        let defaults = ServeConfig::parse("listen = \"127.0.0.1:1\"\n").unwrap();
        assert_eq!(defaults.account_health_interval_secs, None);

        let off = ServeConfig::parse("account_health_interval_secs = 0\n").unwrap();
        assert_eq!(off.account_health_interval_secs, Some(0));

        let custom = ServeConfig::parse("account_health_interval_secs = 1800\n").unwrap();
        assert_eq!(custom.account_health_interval_secs, Some(1800));

        assert!(ServeConfig::parse("account_health_interval_secs = -1\n").is_err());
        assert!(ServeConfig::parse("account_health_interval_secs = \"1h\"\n").is_err());
    }
}
