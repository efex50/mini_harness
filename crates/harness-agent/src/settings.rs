use crate::backends::preferences::{advisor_default, role_default};
use crate::backends::selection::{cap_id, cap_ids, settings_role_id};
use crate::backends::{account_family, find_backend, primary_backends};
use crate::config::{BackendPreset, parse_backend_name};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

mod account_isolation;
mod role_candidates;
mod schema;

pub use account_isolation::{
    AccountIsolationMode, ConfigTarget, account_isolation_from, isolation_prefix,
};
pub use role_candidates::{
    LoadedRoleCandidates, RoleCandidatesSource, apply_role_candidates_file_command,
    default_main_candidate_for_backend, default_main_candidates_for_backend,
    default_role_candidates_path, ensure_main_role_candidate_persisted,
    is_configurable_role_candidate, is_role_candidate_list_subcommand,
    load_effective_role_candidates, load_effective_role_candidates_with_override,
    load_role_candidates_file_map, load_role_candidates_from, migrate_role_candidates_to_file,
    resolve_read_role_candidates_path, save_role_candidates_to,
};
pub use schema::*;

pub const CONFIG_DIR_ENV: &str = "MINI_HARNESS_CONFIG_DIR";
pub const STATE_DIR_ENV: &str = "MINI_HARNESS_STATE_DIR";
pub const DEFAULT_COMPACT_MAX_CHARS: usize = 60_000;
pub const DEFAULT_COMPACT_TIMEOUT_SECS: u64 = 120;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Persistent user configuration for `mini_harness`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HarnessSettings {
    #[serde(default)]
    pub compact_backend: Option<String>,
    #[serde(default)]
    pub compact_model: Option<String>,
    #[serde(default)]
    pub compact_reasoning: Option<String>,
    #[serde(default)]
    pub compact_timeout_secs: Option<u64>,
    /// Idle seconds after which a session counts as stale (`0` disables).
    #[serde(default)]
    pub compact_stale_ttl_secs: Option<u64>,
    /// `/compact` uses the agent's own `/compact` on backends that have one (C9, default off).
    #[serde(default)]
    pub native_compact: bool,
    #[serde(default)]
    pub default_backend: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_reasoning: Option<String>,
    #[serde(default)]
    pub advisor_backend: Option<String>,
    #[serde(default)]
    pub advisor_model: Option<String>,
    #[serde(default)]
    pub advisor_reasoning: Option<String>,
    /// Default backend (`agy` | `claude` | `opencode` | `codex` | `auto`) for role-based subagents when none is given.
    #[serde(default)]
    pub subagent_default_backend: Option<String>,
    /// Role -> backend -> model/reasoning overrides (merged over built-in defaults).
    #[serde(default)]
    pub subagent_roles: BTreeMap<String, BTreeMap<String, RoleModel>>,
    /// Ordered per-role candidate lists (`<backend>[@<account>]/<model>[-<reasoning>]`), e.g.
    /// `{"coder": ["agy/sonnet-high", "agy/hydrogen-xhigh", "codex/sol-high", "claude/sonnet-high"]}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_candidates: BTreeMap<String, Vec<String>>,
    /// Idle TTL (seconds) of the subagent session pool. `0` disables pooling.
    #[serde(default)]
    pub subagent_session_ttl_secs: Option<u64>,
    /// Stagger background subagents sharing backend/model/cwd (default on).
    #[serde(default)]
    pub subagent_stagger: Option<bool>,
    /// Open subagents at the workspace root and pass the sub-directory in the prompt (default off).
    #[serde(default)]
    pub subagent_root_cwd: Option<bool>,
    /// Upper bound for subagent `timeout_ms` (default 3_600_000).
    #[serde(default)]
    pub subagent_max_timeout_ms: Option<u64>,
    /// Replay the previous session's history into the fresh session after a backend
    /// switch (`/backend`, `/model <backend>/...`, Ctrl+P) — default on.
    #[serde(default)]
    pub backend_switch_replay: Option<bool>,
    /// Char budget of the JSONL replay context used when resuming a session without
    /// native `session/load` (default [`DEFAULT_REPLAY_RESUME_CHARS`]).
    #[serde(default)]
    pub replay_resume_chars: Option<usize>,
    /// Char budget of the replay context prepended when a subagent continues a prior
    /// session (default [`DEFAULT_REPLAY_SUBAGENT_CHARS`]).
    #[serde(default)]
    pub replay_subagent_chars: Option<usize>,
    /// Approximate token budget for replay contexts; when set (and > 0) it overrides the
    /// `replay_*_chars` options using chars ≈ tokens * 4.
    #[serde(default)]
    pub replay_budget_tokens: Option<usize>,
    /// Idle TTL (seconds) of warm ACP processes; unset follows `subagent_session_ttl_secs`,
    /// `0` disables process reuse.
    #[serde(default)]
    pub subagent_idle_ttl_secs: Option<u64>,
    /// Maximum warm ACP processes kept by the pool.
    #[serde(default)]
    pub subagent_max_pool_size: Option<usize>,
    /// A warm process is recycled after serving this many sessions.
    #[serde(default)]
    pub subagent_max_sessions_served: Option<u32>,
    /// Concurrent sessions per ACP process, keyed by backend (`claude`, `opencode`, `agy`, `codex`,
    /// `custom`).
    #[serde(default)]
    pub subagent_session_caps: BTreeMap<String, usize>,
    /// Prepend the project primer to subagent prompts (default on).
    #[serde(default)]
    pub primer_enabled: Option<bool>,
    /// Wrap simple shell commands with `rtk` to condense their output (default off).
    #[serde(default)]
    pub rtk_condense: bool,
    /// Operator-defined ACP backends, addressed as `custom:<name>/<model>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_backends: BTreeMap<String, CustomBackendSpec>,
    /// Whether `<cwd>/.mini_harness/skills/` is loaded.
    #[serde(default)]
    pub skills_repo: RepoSkillsMode,
    /// Canonical cwd -> repo skill index digest the user approved (used by `skills_repo: ask`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub trusted_skill_dirs: BTreeMap<String, String>,
    /// How accounts are chosen when several are configured (`accounts` module).
    #[serde(default)]
    pub account_strategy: crate::accounts::AccountStrategy,
    /// Account isolation mode for spawned agent CLIs (`dotfiles` or `strict`).
    #[serde(default)]
    pub account_isolation: AccountIsolationMode,
    /// Weighted cache_robin tunables (see [`crate::accounts::CacheRobinSettings`]).
    #[serde(
        default,
        skip_serializing_if = "crate::accounts::CacheRobinSettings::is_default"
    )]
    pub cache_robin: crate::accounts::CacheRobinSettings,
}

/// Trust gate of repo-supplied skills.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RepoSkillsMode {
    /// Only when the current index digest is in `trusted_skill_dirs`.
    #[default]
    Ask,
    On,
    Off,
}

/// Launch command of one named custom backend. Operator configuration only: never build one
/// from model output.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomBackendSpec {
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
}

impl CustomBackendSpec {
    /// `cmd` and `args` quoted into the single command line `HarnessConfig::custom_cmd` takes.
    pub fn command_line(&self) -> String {
        std::iter::once(&self.cmd)
            .chain(&self.args)
            .map(|word| format!("'{}'", word.replace('\'', r"'\''")))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A parsed `<backend>[/<model>]` or `custom:<name>[/<model>]` target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSpec {
    pub backend: BackendPreset,
    pub model: Option<String>,
    /// Name of the custom backend, when `backend` is `Custom`.
    pub custom_name: Option<String>,
    /// Command line of that backend.
    pub custom_cmd: Option<String>,
    /// Pinned account (`<backend>@<account>`); `None` uses the default selection.
    pub account: Option<String>,
}

impl TargetSpec {
    pub fn label(&self) -> String {
        let backend = match &self.custom_name {
            Some(name) => format!("custom:{name}"),
            None => self.backend.to_string(),
        };
        let account = self
            .account
            .as_deref()
            .map(|a| format!("@{a}"))
            .unwrap_or_default();
        format!(
            "{backend}{account}/{}",
            self.model.as_deref().unwrap_or("default")
        )
    }
}

/// Parses a target. The model is everything after the first `/`, so `opencode/openai/gpt-5`
/// keeps `openai/gpt-5`.
pub fn parse_target_spec(
    spec: &str,
    custom_backends: &BTreeMap<String, CustomBackendSpec>,
) -> Result<TargetSpec> {
    let spec = spec.trim();
    let (head, model) = match spec.split_once('/') {
        Some((head, model)) => {
            let model = model.trim();
            if model.is_empty() {
                anyhow::bail!("invalid target `{spec}`: empty model");
            }
            (head.trim(), Some(model.to_string()))
        }
        None => (spec, None),
    };
    let (head, account) = match head.split_once('@') {
        Some((head, account)) => {
            let account = account.trim();
            if account.is_empty() {
                anyhow::bail!("invalid target `{spec}`: empty account");
            }
            crate::accounts::validate_name(account)?;
            (head.trim(), Some(account.to_string()))
        }
        None => (head, None),
    };
    if let Some(name) = head.strip_prefix("custom:") {
        if account.is_some() {
            anyhow::bail!("accounts are not supported for custom backends: `{spec}`");
        }
        let name = name.trim();
        let Some(backend) = custom_backends.get(name) else {
            anyhow::bail!("unknown custom backend `{name}`; define it under `custom_backends`");
        };
        if backend.cmd.trim().is_empty() {
            anyhow::bail!("custom backend `{name}` has an empty `cmd`");
        }
        return Ok(TargetSpec {
            backend: BackendPreset::Custom,
            model,
            custom_name: Some(name.to_string()),
            custom_cmd: Some(backend.command_line()),
            account: None,
        });
    }
    let backend = parse_backend_name(head)?;
    if backend == BackendPreset::Custom {
        anyhow::bail!("name the custom backend: `custom:<name>/<model>`");
    }
    if account.is_some() && account_family(backend).is_none() {
        anyhow::bail!("accounts are not supported for backend `{backend}`: `{spec}`");
    }
    Ok(TargetSpec {
        backend,
        model,
        custom_name: None,
        custom_cmd: None,
        account,
    })
}

/// Model + reasoning level a role resolves to on one backend.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoleModel {
    pub model: String,
    #[serde(default)]
    pub reasoning: Option<String>,
}

/// Role name representing the server Main Agent in `role_candidates.json`.
pub const MAIN_ROLE: &str = "main";
/// Subagent roles understood by the `subagent` tool.
pub const SUBAGENT_ROLES: &[&str] = &["coder", "designer", "fast", "advisor", "research", "custom"];
/// All roles configurable in `role_candidates.json` (Main Agent + subagent roles, excluding `custom`).
pub const CONFIGURABLE_ROLE_CANDIDATES: &[&str] =
    &["main", "coder", "designer", "fast", "advisor", "research"];
/// Backends that role tables are keyed by.
pub static ROLE_BACKENDS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    primary_backends()
        .into_iter()
        .map(|provider| provider.id())
        .collect()
});
pub const DEFAULT_SUBAGENT_SESSION_TTL_SECS: u64 = 300;
pub const DEFAULT_SUBAGENT_MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const DEFAULT_SUBAGENT_MAX_POOL_SIZE: usize = 8;
pub const DEFAULT_SUBAGENT_MAX_SESSIONS_SERVED: u32 = 32;
/// Backends that can be given a per-process session cap.
pub static SESSION_CAP_BACKENDS: LazyLock<Vec<&'static str>> = LazyLock::new(cap_ids);

/// Normalizes backend aliases to the keys of `subagent_session_caps`.
pub fn session_cap_backend(backend: &str) -> &'static str {
    cap_id(backend)
}
/// Default char budget of the replay context used when resuming a session without
/// native `session/load` (D2).
pub const DEFAULT_REPLAY_RESUME_CHARS: usize = 12_000;
/// Default char budget of the replay context prepended when a subagent continues a
/// prior session (D2).
pub const DEFAULT_REPLAY_SUBAGENT_CHARS: usize = 12_000;
/// Rough chars-per-token factor used when `replay_budget_tokens` is set (D2).
pub const REPLAY_CHARS_PER_TOKEN: usize = 4;

pub fn advisor_defaults(backend: BackendPreset) -> (Option<String>, Option<String>) {
    let (model, reasoning) = advisor_default(backend);
    (model.map(str::to_owned), reasoning.map(str::to_owned))
}

/// Built-in role defaults for the primary backends.
pub fn default_role_model(role: &str, backend: &str) -> Option<RoleModel> {
    let provider = find_backend(backend).filter(|provider| provider.id() == backend)?;
    let (model, reasoning) = role_default(role, provider.preset())?;
    Some(RoleModel {
        model: model.to_owned(),
        reasoning: Some(reasoning.to_owned()),
    })
}

impl HarnessSettings {
    /// Resolves a role model from settings, falling back to the built-in primary backend default.
    pub fn role_model(&self, role: &str, backend: &str) -> Option<RoleModel> {
        self.subagent_roles
            .get(role)
            .and_then(|m| m.get(backend))
            .cloned()
            .or_else(|| default_role_model(role, backend))
    }

    pub fn compact_stale_ttl_secs(&self) -> u64 {
        self.compact_stale_ttl_secs
            .unwrap_or(crate::history::DEFAULT_COMPACT_STALE_TTL_SECS)
    }

    pub fn session_ttl_secs(&self) -> u64 {
        self.subagent_session_ttl_secs
            .unwrap_or(DEFAULT_SUBAGENT_SESSION_TTL_SECS)
    }

    pub fn idle_ttl_secs(&self) -> u64 {
        self.subagent_idle_ttl_secs
            .unwrap_or_else(|| self.session_ttl_secs())
    }

    pub fn max_pool_size(&self) -> usize {
        self.subagent_max_pool_size
            .unwrap_or(DEFAULT_SUBAGENT_MAX_POOL_SIZE)
    }

    pub fn max_sessions_served(&self) -> u32 {
        self.subagent_max_sessions_served
            .unwrap_or(DEFAULT_SUBAGENT_MAX_SESSIONS_SERVED)
            .max(1)
    }

    /// Concurrent session cap per ACP process for `backend` (at least 1).
    pub fn session_cap(&self, backend: &str) -> usize {
        let key = session_cap_backend(backend);
        self.subagent_session_caps
            .get(key)
            .copied()
            .unwrap_or_else(
                || match find_backend(key).map(|provider| provider.preset()) {
                    Some(preset) if preset != BackendPreset::Codex => 5,
                    _ => 1,
                },
            )
            .max(1)
    }

    pub fn primer_enabled(&self) -> bool {
        self.primer_enabled.unwrap_or(true)
    }

    pub fn stagger_enabled(&self) -> bool {
        self.subagent_stagger.unwrap_or(true)
    }

    pub fn root_cwd_enabled(&self) -> bool {
        self.subagent_root_cwd.unwrap_or(false)
    }

    pub fn max_timeout_ms(&self) -> u64 {
        self.subagent_max_timeout_ms
            .unwrap_or(DEFAULT_SUBAGENT_MAX_TIMEOUT_MS)
    }

    /// Whether a backend switch should replay the old session's history into the new
    /// session (D1, default on).
    pub fn backend_switch_replay_enabled(&self) -> bool {
        self.backend_switch_replay.unwrap_or(true)
    }

    /// Effective char budget of the resume replay context (D2).
    pub fn replay_resume_chars(&self) -> usize {
        self.replay_chars(self.replay_resume_chars, DEFAULT_REPLAY_RESUME_CHARS)
    }

    /// Effective char budget of the subagent replay context (D2).
    pub fn replay_subagent_chars(&self) -> usize {
        self.replay_chars(self.replay_subagent_chars, DEFAULT_REPLAY_SUBAGENT_CHARS)
    }

    fn replay_chars(&self, direct: Option<usize>, default_chars: usize) -> usize {
        if let Some(tokens) = self.replay_budget_tokens.filter(|t| *t > 0) {
            return tokens.saturating_mul(REPLAY_CHARS_PER_TOKEN);
        }
        match direct {
            Some(c) if c > 0 => c,
            _ => default_chars,
        }
    }
}

/// Human-readable role table lines (effective values, overrides marked with `*`).
pub fn format_roles_setting(settings: &HarnessSettings) -> Vec<String> {
    let loaded = load_effective_role_candidates(settings);
    format_roles_setting_with_loaded(settings, &loaded)
}

/// Human-readable role table lines using an explicitly loaded [`LoadedRoleCandidates`].
pub fn format_roles_setting_with_loaded(
    settings: &HarnessSettings,
    loaded: &LoadedRoleCandidates,
) -> Vec<String> {
    let mut lines = Vec::new();
    if loaded.source != RoleCandidatesSource::Default || loaded.warning.is_some() {
        lines.push(format!(
            "role_candidates source = {}",
            loaded.source.label()
        ));
    }
    if let Some(warn) = &loaded.warning {
        lines.push(format!("role_candidates warning = {warn}"));
    }
    for role in SUBAGENT_ROLES.iter().filter(|r| **r != "custom") {
        if let Some(cands) = loaded.for_role(role) {
            lines.push(format!("{role} candidates = [{}]", cands.join(", ")));
        }
        for backend in ROLE_BACKENDS.iter() {
            let Some(rm) = settings.role_model(role, backend) else {
                continue;
            };
            let overridden = settings
                .subagent_roles
                .get(*role)
                .is_some_and(|m| m.contains_key(*backend));
            lines.push(format!(
                "{role}/{backend} = {}{}{}",
                rm.model,
                rm.reasoning
                    .as_deref()
                    .map(|r| format!(" reasoning={r}"))
                    .unwrap_or_default(),
                if overridden { " *" } else { "" }
            ));
        }
    }
    lines
}

fn parse_toggle(raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        other => anyhow::bail!("expected on|off, got `{other}`"),
    }
}

/// Applies `/role <role> <backend> <model|default> [reasoning]` or candidate list subcommands:
/// `/role <role> list`, `/role <role> add <backend[/model[-level]]> [--at N]`,
/// `/role <role> remove <N|entry>`, `/role <role> move <N> <M>`, `/role <role> clear`.
pub fn apply_role_command(settings: &mut HarnessSettings, args: &str) -> Result<String> {
    let usage = || {
        format!(
            concat!(
                "Usage: /role <{}> <{}> <model|default> [reasoning] | ",
                "<list|add <entry> [--at N]|remove <N|entry>|move <N> <M>|clear>"
            ),
            CONFIGURABLE_ROLE_CANDIDATES.join("|"),
            ROLE_BACKENDS.join("|")
        )
    };
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        anyhow::bail!("{}", usage());
    }
    let role = parts[0].to_ascii_lowercase();
    if !is_configurable_role_candidate(&role) {
        anyhow::bail!(
            "unknown or non-configurable role `{}`. {}",
            parts[0],
            usage()
        );
    }
    match parts[1].to_ascii_lowercase().as_str() {
        "list" => {
            if parts.len() != 2 {
                anyhow::bail!("Usage: /role {role} list");
            }
            let cands = crate::tools::roles::role_candidates_for(&role, settings)?;
            let custom = settings
                .role_candidates
                .get(&role)
                .is_some_and(|v| !v.is_empty());
            let mut lines = vec![format!(
                "{role} candidates ({}):",
                if custom { "configured" } else { "default" }
            )];
            for (idx, c) in cands.iter().enumerate() {
                lines.push(format!("  {}. {c}", idx + 1));
            }
            return Ok(lines.join("\n"));
        }
        "clear" => {
            if parts.len() != 2 {
                anyhow::bail!("Usage: /role {role} clear");
            }
            settings.role_candidates.remove(&role);
            return Ok(format!("{role} candidate list cleared (using defaults)"));
        }
        "add" => {
            if parts.len() != 3 && !(parts.len() == 5 && parts[3] == "--at") {
                anyhow::bail!("Usage: /role {role} add <backend[/model[-level]]> [--at N]");
            }
            let parsed = crate::tools::roles::parse_role_candidate(parts[2])?;
            let canonical = parsed.to_string();
            let list = settings.role_candidates.entry(role.clone()).or_default();
            if list.iter().any(|e| e.eq_ignore_ascii_case(&canonical)) {
                anyhow::bail!("candidate `{canonical}` is already in `{role}`");
            }
            if parts.len() == 5 {
                let pos: usize = parts[4]
                    .parse()
                    .with_context(|| format!("invalid position `{}` (expected 1..)", parts[4]))?;
                if pos == 0 || pos > list.len() + 1 {
                    anyhow::bail!(
                        "position {pos} out of range (expected 1..={})",
                        list.len() + 1
                    );
                }
                list.insert(pos - 1, canonical.clone());
                return Ok(format!("added `{canonical}` to `{role}` at position {pos}"));
            }
            list.push(canonical.clone());
            return Ok(format!(
                "added `{canonical}` to `{role}` (position {})",
                list.len()
            ));
        }
        "remove" => {
            if parts.len() != 3 {
                anyhow::bail!("Usage: /role {role} remove <N|entry>");
            }
            let Some(list) = settings.role_candidates.get_mut(&role) else {
                anyhow::bail!("no configured candidate list for `{role}`");
            };
            let removed = if let Ok(pos) = parts[2].parse::<usize>() {
                if pos == 0 || pos > list.len() {
                    anyhow::bail!("position {pos} out of range (expected 1..={})", list.len());
                }
                list.remove(pos - 1)
            } else {
                let target = parts[2];
                let idx = list
                    .iter()
                    .position(|e| e.eq_ignore_ascii_case(target))
                    .ok_or_else(|| anyhow::anyhow!("candidate `{target}` not found in `{role}`"))?;
                list.remove(idx)
            };
            if list.is_empty() {
                settings.role_candidates.remove(&role);
            }
            return Ok(format!("removed `{removed}` from `{role}`"));
        }
        "move" => {
            if parts.len() != 4 {
                anyhow::bail!("Usage: /role {role} move <from> <to>");
            }
            let Some(list) = settings.role_candidates.get_mut(&role) else {
                anyhow::bail!("no configured candidate list for `{role}`");
            };
            let from: usize = parts[2]
                .parse()
                .with_context(|| format!("invalid position `{}`", parts[2]))?;
            let to: usize = parts[3]
                .parse()
                .with_context(|| format!("invalid position `{}`", parts[3]))?;
            if from == 0 || from > list.len() || to == 0 || to > list.len() {
                anyhow::bail!("positions must be in 1..={}", list.len());
            }
            let item = list.remove(from - 1);
            list.insert(to - 1, item.clone());
            return Ok(format!("moved `{item}` in `{role}` from {from} to {to}"));
        }
        _ => {}
    }
    if parts.len() < 3 || parts.len() > 4 {
        anyhow::bail!("{}", usage());
    }
    let backend = settings_role_id(parts[1]).with_context(|| {
        format!(
            "unknown backend `{}` (expected {}). {}",
            parts[1].to_ascii_lowercase(),
            ROLE_BACKENDS.join("|"),
            usage()
        )
    })?;
    let model = parts[2];
    if matches!(
        model.to_ascii_lowercase().as_str(),
        "default" | "reset" | "clear" | "none"
    ) {
        if let Some(m) = settings.subagent_roles.get_mut(&role) {
            m.remove(backend);
            if m.is_empty() {
                settings.subagent_roles.remove(&role);
            }
        }
        return Ok(format!("{role}/{backend} reset to built-in default"));
    }
    let reasoning = parts
        .get(3)
        .map(|s| s.to_string())
        .or_else(|| default_role_model(&role, backend).and_then(|d| d.reasoning));
    settings
        .subagent_roles
        .entry(role.clone())
        .or_default()
        .insert(
            backend.to_string(),
            RoleModel {
                model: model.to_string(),
                reasoning: reasoning.clone(),
            },
        );
    Ok(format!(
        "{role}/{backend} = {model}{}",
        reasoning
            .map(|r| format!(" reasoning={r}"))
            .unwrap_or_default()
    ))
}

/// Applies `/settings subagent <key> <value>`; keys: default-backend, session-ttl,
/// stagger, root-cwd, max-timeout.
pub fn apply_subagent_setting(settings: &mut HarnessSettings, args: &str) -> Result<String> {
    let usage = || {
        format!(
            concat!(
                "Usage: subagent <default-backend {}|auto|default | session-ttl <secs> | ",
                "idle-ttl <secs> | max-pool <n> | max-sessions <n> | cap-{} <n> | ",
                "primer on|off | stagger on|off | root-cwd on|off | max-timeout <ms>>"
            ),
            ROLE_BACKENDS.join("|"),
            SESSION_CAP_BACKENDS.join("|cap-")
        )
    };
    let mut it = args.split_whitespace();
    let (Some(key), Some(val)) = (it.next(), it.next()) else {
        anyhow::bail!("{}", usage());
    };
    let is_default = matches!(
        val.to_ascii_lowercase().as_str(),
        "default" | "reset" | "clear"
    );
    match key.to_ascii_lowercase().as_str() {
        "default-backend" => {
            if is_default {
                settings.subagent_default_backend = None;
            } else if val.eq_ignore_ascii_case("auto") {
                settings.subagent_default_backend = Some("auto".to_string());
            } else {
                let backend = settings_role_id(val).with_context(|| {
                    format!(
                        "unknown backend `{}` (expected {}|auto)",
                        val.to_ascii_lowercase(),
                        ROLE_BACKENDS.join("|")
                    )
                })?;
                settings.subagent_default_backend = Some(backend.to_owned());
            }
        }
        "session-ttl" => {
            settings.subagent_session_ttl_secs = if is_default {
                None
            } else {
                Some(val.parse().context("session-ttl expects seconds")?)
            };
        }
        "idle-ttl" => {
            settings.subagent_idle_ttl_secs = if is_default {
                None
            } else {
                Some(val.parse().context("idle-ttl expects seconds")?)
            };
        }
        "max-pool" => {
            settings.subagent_max_pool_size = if is_default {
                None
            } else {
                Some(val.parse().context("max-pool expects a count")?)
            };
        }
        "max-sessions" => {
            settings.subagent_max_sessions_served = if is_default {
                None
            } else {
                Some(val.parse().context("max-sessions expects a count")?)
            };
        }
        cap if cap
            .strip_prefix("cap-")
            .is_some_and(|b| SESSION_CAP_BACKENDS.contains(&b)) =>
        {
            let backend = cap.trim_start_matches("cap-").to_string();
            if is_default {
                settings.subagent_session_caps.remove(&backend);
            } else {
                let n: usize = val.parse().context("session cap expects a count")?;
                settings.subagent_session_caps.insert(backend, n.max(1));
            }
        }
        "primer" => {
            settings.primer_enabled = if is_default {
                None
            } else {
                Some(parse_toggle(val)?)
            };
        }
        "stagger" => {
            settings.subagent_stagger = if is_default {
                None
            } else {
                Some(parse_toggle(val)?)
            };
        }
        "root-cwd" => {
            settings.subagent_root_cwd = if is_default {
                None
            } else {
                Some(parse_toggle(val)?)
            };
        }
        "max-timeout" => {
            settings.subagent_max_timeout_ms = if is_default {
                None
            } else {
                Some(val.parse().context("max-timeout expects milliseconds")?)
            };
        }
        _ => anyhow::bail!("{}", usage()),
    }
    Ok(format!("subagent {key} = {val}"))
}

/// Summary lines of subagent-related settings for `/settings` displays.
pub fn format_subagent_settings(settings: &HarnessSettings) -> Vec<String> {
    let mut lines = vec![
        format!(
            "subagent_default_backend = {}",
            settings
                .subagent_default_backend
                .as_deref()
                .unwrap_or("agy (default)")
        ),
        format!(
            "subagent_session_ttl_secs = {}",
            settings.session_ttl_secs()
        ),
        format!("subagent_stagger = {}", settings.stagger_enabled()),
        format!("subagent_root_cwd = {}", settings.root_cwd_enabled()),
        format!("subagent_max_timeout_ms = {}", settings.max_timeout_ms()),
        format!("subagent_idle_ttl_secs = {}", settings.idle_ttl_secs()),
        format!("subagent_max_pool_size = {}", settings.max_pool_size()),
        format!(
            "subagent_max_sessions_served = {}",
            settings.max_sessions_served()
        ),
        format!(
            "subagent_session_caps = {}",
            SESSION_CAP_BACKENDS
                .iter()
                .map(|b| format!("{b}:{}", settings.session_cap(b)))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        format!("primer_enabled = {}", settings.primer_enabled()),
    ];
    for l in format_roles_setting(settings) {
        lines.push(format!("role {l}"));
    }
    lines
}

/// Summary lines of replay-related settings (D1/D2) for `/settings` displays.
pub fn format_replay_settings(settings: &HarnessSettings) -> Vec<String> {
    let mut lines = vec![
        format!(
            "backend_switch_replay = {}",
            settings.backend_switch_replay_enabled()
        ),
        format!(
            "replay_resume_chars = {} (default {})",
            settings.replay_resume_chars(),
            DEFAULT_REPLAY_RESUME_CHARS
        ),
        format!(
            "replay_subagent_chars = {} (default {})",
            settings.replay_subagent_chars(),
            DEFAULT_REPLAY_SUBAGENT_CHARS
        ),
    ];
    match settings.replay_budget_tokens {
        Some(t) if t > 0 => lines.push(format!(
            "replay_budget_tokens = {t} (token budget, overrides the char settings)"
        )),
        _ => lines.push("replay_budget_tokens = <unset> (char budgets apply)".to_string()),
    }
    lines
}

/// Applies `/settings replay <key> <value>`; keys: backend-switch-replay, resume-chars,
/// subagent-chars, budget-tokens. `default`/`reset`/`clear` clears the override.
pub fn apply_replay_setting(settings: &mut HarnessSettings, args: &str) -> Result<String> {
    const USAGE: &str = "Usage: replay <backend-switch-replay on|off|default | resume-chars <n> | subagent-chars <n> | budget-tokens <n>>";
    let mut it = args.split_whitespace();
    let (Some(key), Some(val)) = (it.next(), it.next()) else {
        anyhow::bail!(USAGE);
    };
    let is_default = matches!(
        val.to_ascii_lowercase().as_str(),
        "default" | "reset" | "clear" | "none"
    );
    let key_norm = key.to_ascii_lowercase();
    match key_norm.as_str() {
        "backend-switch-replay" => {
            settings.backend_switch_replay = if is_default {
                None
            } else {
                Some(parse_toggle(val)?)
            };
        }
        "resume-chars" => {
            settings.replay_resume_chars = if is_default {
                None
            } else {
                Some(val.parse().context("resume-chars expects a char count")?)
            };
        }
        "subagent-chars" => {
            settings.replay_subagent_chars = if is_default {
                None
            } else {
                Some(val.parse().context("subagent-chars expects a char count")?)
            };
        }
        "budget-tokens" => {
            settings.replay_budget_tokens = if is_default {
                None
            } else {
                Some(val.parse().context("budget-tokens expects a token count")?)
            };
        }
        _ => anyhow::bail!(USAGE),
    }
    Ok(format!("replay {key} = {val}"))
}

/// Per-process scratch directory that unit tests use in place of the user's real
/// config/state/history directories, so tests are hermetic regardless of `HOME`, `XDG_*`
/// or `MINI_HARNESS_*` env vars. Never contains a settings file unless a test writes one.
#[cfg(test)]
pub(crate) fn test_sandbox_dir() -> &'static Path {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIR.get_or_init(|| tempfile::tempdir().expect("test sandbox dir"))
        .path()
}

/// Returns the default path for `settings.json`.
///
/// Precedence: `MINI_HARNESS_CONFIG_DIR` -> `XDG_CONFIG_HOME/mini_harness` ->
/// `$HOME/.config/mini_harness` -> `./.mini_harness`.
pub fn default_settings_path() -> PathBuf {
    #[cfg(test)]
    return test_sandbox_dir().join("config").join("settings.json");
    #[cfg(not(test))]
    resolve_settings_path(
        std::env::var_os(CONFIG_DIR_ENV).as_deref(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Loads settings from `path`, returning `Default::default()` if missing or malformed.
pub fn load_settings_from(path: &Path) -> HarnessSettings {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HarnessSettings::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Loads settings from [`default_settings_path`].
pub fn load_settings() -> HarnessSettings {
    load_settings_from(&default_settings_path())
}

/// Saves `settings` to `path` as pretty JSON, creating parent directories and writing atomically.
pub fn save_settings_to(path: &Path, settings: &HarnessSettings) -> Result<()> {
    let mut json =
        serde_json::to_string_pretty(settings).context("failed to serialize harness settings")?;
    json.push('\n');
    write_string_atomically(path, &json)
}

/// Saves `settings` to [`default_settings_path`] and returns that path.
pub fn save_settings(settings: &HarnessSettings) -> Result<PathBuf> {
    let path = default_settings_path();
    save_settings_to(&path, settings)?;
    Ok(path)
}

pub use crate::accounts::ACCOUNT_STRATEGIES;

/// Parses an [`AccountStrategy`] name (including `sticky_robin` alias).
pub fn parse_account_strategy(raw: &str) -> Result<crate::accounts::AccountStrategy> {
    raw.parse()
}

/// Formats an [`AccountStrategy`] as its canonical snake_case setting value.
pub fn format_account_strategy(strategy: crate::accounts::AccountStrategy) -> &'static str {
    strategy.as_str()
}

/// Applies an account-strategy update to `settings`, returning a summary line.
pub fn apply_account_strategy_setting(settings: &mut HarnessSettings, raw: &str) -> Result<String> {
    let parsed = match raw.trim().to_ascii_lowercase().as_str() {
        "default" | "reset" | "clear" => crate::accounts::AccountStrategy::default(),
        _ => parse_account_strategy(raw)?,
    };
    settings.account_strategy = parsed;
    Ok(format!("account_strategy = {parsed}"))
}

/// Updates `account_strategy` inside the JSON settings file at `path`, preserving both known
/// `HarnessSettings` fields and any extra keys (such as `show_thoughts` or `design`).
pub fn save_account_strategy_to(
    path: &Path,
    raw: &str,
) -> Result<crate::accounts::AccountStrategy> {
    let mut probe = HarnessSettings::default();
    apply_account_strategy_setting(&mut probe, raw)?;
    let strategy = probe.account_strategy;

    let mut map = match std::fs::read_to_string(path) {
        Ok(existing) => {
            if existing.trim().is_empty() {
                serde_json::Map::new()
            } else {
                match serde_json::from_str::<serde_json::Value>(&existing)
                    .context("existing settings.json is not valid JSON")?
                {
                    serde_json::Value::Object(map) => map,
                    _ => anyhow::bail!("existing settings.json is not a JSON object"),
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read settings file {}", path.display()));
        }
    };

    map.insert(
        "account_strategy".to_string(),
        serde_json::to_value(strategy).context("failed to serialize account_strategy")?,
    );
    let mut json = serde_json::to_string_pretty(&serde_json::Value::Object(map))
        .context("failed to serialize harness settings")?;
    json.push('\n');
    write_string_atomically(path, &json)?;
    Ok(strategy)
}

/// Parses a model specification into `(backend, model)`.
///
/// - Empty or `"default"` / `"none"` / `"clear"` / `"reset"` (case-insensitive) -> `(None, None)`
/// - `"<backend>/<model>"` (both sides non-empty) -> `(Some(backend), Some(model))`
/// - `"<model>"` -> `(None, Some(model))`
pub fn parse_model_spec(raw: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "default" | "none" | "clear" | "reset"
        )
    {
        return (None, None);
    }

    if let Some((backend, model)) = trimmed.split_once('/') {
        let backend = backend.trim();
        let model = model.trim();
        if !backend.is_empty() && !model.is_empty() {
            return (Some(backend.to_string()), Some(model.to_string()));
        }
    }

    (None, Some(trimmed.to_string()))
}

fn format_model_setting(
    backend: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    default_label: &str,
) -> String {
    let backend = non_empty_str(backend);
    let model = non_empty_str(model);
    let reasoning = non_empty_str(reasoning);

    let base = match (backend, model) {
        (Some(b), Some(m)) => format!("{b}/{m}"),
        (None, Some(m)) => m.to_string(),
        (Some(b), None) => format!("{b}/{default_label}"),
        (None, None) => default_label.to_string(),
    };

    match reasoning {
        Some(r) => format!("{base} (reasoning: {r})"),
        None => base,
    }
}

/// Formats the configured compaction model/backend/reasoning for display.
pub fn format_compact_model_setting(settings: &HarnessSettings) -> String {
    format_model_setting(
        settings.compact_backend.as_deref(),
        settings.compact_model.as_deref(),
        settings.compact_reasoning.as_deref(),
        "<active model> (default)",
    )
}

/// Formats the configured advisor model/backend/reasoning for display.
pub fn format_advisor_model_setting(settings: &HarnessSettings) -> String {
    let models = [BackendPreset::Claude, BackendPreset::Agy]
        .into_iter()
        .filter_map(|preset| advisor_default(preset).0)
        .collect::<Vec<_>>()
        .join(" / ");
    format_model_setting(
        settings.advisor_backend.as_deref(),
        settings.advisor_model.as_deref(),
        settings.advisor_reasoning.as_deref(),
        &format!("<backend default> ({models})"),
    )
}

/// Applies `/settings compact native on|off` and `/settings compact stale-ttl <secs|default>`.
pub fn apply_compact_setting(settings: &mut HarnessSettings, args: &str) -> Result<String> {
    let mut it = args.split_whitespace();
    match (it.next(), it.next(), it.next()) {
        (Some(key), Some(val), None) if key.eq_ignore_ascii_case("native") => {
            settings.native_compact = parse_toggle(val)?;
            Ok(format!("native_compact = {}", settings.native_compact))
        }
        (Some(key), Some(val), None) if key.eq_ignore_ascii_case("stale-ttl") => {
            settings.compact_stale_ttl_secs = if val.eq_ignore_ascii_case("default") {
                None
            } else {
                Some(val.parse::<u64>().with_context(|| {
                    format!("invalid stale-ttl `{val}`: expected seconds or `default`")
                })?)
            };
            Ok(format!(
                "compact_stale_ttl_secs = {}",
                settings.compact_stale_ttl_secs()
            ))
        }
        _ => anyhow::bail!("Usage: /settings compact native on|off | stale-ttl <secs|default>"),
    }
}

/// Whether `/compact` should be sent to the agent itself (C9).
pub fn use_native_compact(settings: &HarnessSettings, backend: BackendPreset) -> bool {
    settings.native_compact
        && matches!(
            backend,
            BackendPreset::Claude | BackendPreset::ClaudeAdapter
        )
}

/// Returns the `/compact` summarizer timeout clamped to `10..=3600` seconds
/// (`None` or `Some(0)` falls back to [`DEFAULT_COMPACT_TIMEOUT_SECS`]).
pub fn compact_timeout(settings: &HarnessSettings) -> std::time::Duration {
    let secs = match settings.compact_timeout_secs {
        None | Some(0) => DEFAULT_COMPACT_TIMEOUT_SECS,
        Some(s) => s.clamp(10, 3600),
    };
    std::time::Duration::from_secs(secs)
}

/// Formats `(role, text)` conversation turns into a compact transcript within `max_chars`,
/// keeping the most recent turns and truncating individual oversized turns on UTF-8 char boundaries.
pub fn format_transcript_for_compact(turns: &[(String, String)], max_chars: usize) -> String {
    if max_chars == 0 || turns.is_empty() {
        return String::new();
    }

    let mut selected: Vec<String> = Vec::new();
    let mut used_chars = 0usize;

    for (role, text) in turns.iter().rev() {
        let trimmed_text = text.trim();
        if trimmed_text.is_empty() {
            continue;
        }
        let label = match role.trim() {
            "" => "TURN".to_string(),
            r => r.to_ascii_uppercase(),
        };
        let block = format!("{label}: {trimmed_text}");
        let block_chars = block.chars().count();
        let sep_chars = if selected.is_empty() { 0 } else { 2 };

        if used_chars + sep_chars + block_chars <= max_chars {
            selected.push(block);
            used_chars += sep_chars + block_chars;
        } else if selected.is_empty() {
            selected.push(truncate_to_char_budget(&block, max_chars));
            break;
        } else {
            break;
        }
    }

    selected.reverse();
    selected.join("\n\n")
}

/// Builds the prompt sent to the compaction agent (pure text summarization, no tools).
pub fn build_compact_prompt(transcript: &str, focus: Option<&str>) -> String {
    let mut prompt = String::from(
        "Summarize the conversation transcript below so another session can resume work seamlessly.\n\
         Do NOT call any tools, read or edit files, or run commands — respond with plain text only.\n\n\
         Produce a crisp, structured context summary covering:\n\
         1. User goals & requests\n\
         2. Key decisions & constraints\n\
         3. Files read/modified & architectural facts\n\
         4. Errors encountered & fixes applied\n\
         5. Current status & concrete next steps\n",
    );

    if let Some(focus_text) = non_empty_str(focus) {
        prompt.push_str("\nFocus instructions: ");
        prompt.push_str(focus_text);
        prompt.push('\n');
    }

    prompt.push_str("\n--- TRANSCRIPT ---\n");
    prompt.push_str(transcript.trim());
    prompt.push_str("\n--- END TRANSCRIPT ---\n");
    prompt
}

/// Wraps a compaction summary for replay into a fresh session context.
pub fn format_compacted_replay_context(summary: &str) -> String {
    let summary = summary.trim();
    format!(
        "[Compacted conversation summary from earlier turns]\n\
         {summary}\n\n\
         Continue seamlessly from this state.\n\n"
    )
}

/// Returns the default path for persistent REPL input history.
///
/// Precedence: `MINI_HARNESS_STATE_DIR` -> `XDG_STATE_HOME/mini_harness` ->
/// `$HOME/.local/state/mini_harness` -> `./.mini_harness`.
pub fn default_repl_history_path() -> PathBuf {
    #[cfg(test)]
    return test_sandbox_dir().join("state").join("repl_history");
    #[cfg(not(test))]
    resolve_repl_history_path(
        std::env::var_os(STATE_DIR_ENV).as_deref(),
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Loads line-delimited REPL history from `path`, skipping empty lines, deduplicating
/// consecutive entries, and keeping at most the last `max_entries`.
pub fn load_repl_history_from(path: &Path, max_entries: usize) -> Vec<String> {
    if max_entries == 0 {
        return Vec::new();
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    normalize_history_entries(raw.lines(), max_entries, false)
}

/// Loads REPL history from [`default_repl_history_path`].
pub fn load_repl_history(max_entries: usize) -> Vec<String> {
    load_repl_history_from(&default_repl_history_path(), max_entries)
}

/// Saves REPL history `entries` to `path`, sanitizing embedded newlines, deduplicating
/// consecutive entries, and keeping at most the last `max_entries`.
pub fn save_repl_history_to(path: &Path, entries: &[String], max_entries: usize) -> Result<()> {
    let normalized =
        normalize_history_entries(entries.iter().map(String::as_str), max_entries, true);
    let mut content = normalized.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    write_string_atomically(path, &content)
}

/// Saves REPL history to [`default_repl_history_path`].
pub fn save_repl_history(entries: &[String], max_entries: usize) -> Result<()> {
    save_repl_history_to(&default_repl_history_path(), entries, max_entries)
}

fn resolve_settings_path(
    override_dir: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    resolve_app_dir(override_dir, xdg_config_home, home, &[".config"]).join("settings.json")
}

fn resolve_repl_history_path(
    override_dir: Option<&OsStr>,
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    resolve_app_dir(override_dir, xdg_state_home, home, &[".local", "state"]).join("repl_history")
}

fn resolve_app_dir(
    override_dir: Option<&OsStr>,
    xdg_dir: Option<&OsStr>,
    home: Option<&OsStr>,
    home_subpath: &[&str],
) -> PathBuf {
    if let Some(dir) = non_empty_os_str(override_dir) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = non_empty_os_str(xdg_dir) {
        return PathBuf::from(xdg).join("mini_harness");
    }
    if let Some(home_dir) = non_empty_os_str(home) {
        let mut path = PathBuf::from(home_dir);
        for segment in home_subpath {
            path.push(segment);
        }
        return path.join("mini_harness");
    }
    PathBuf::from(".mini_harness")
}

fn non_empty_os_str(val: Option<&OsStr>) -> Option<&OsStr> {
    val.filter(|s| !s.to_string_lossy().trim().is_empty())
}

fn non_empty_str(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

fn truncate_to_char_budget(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    const SUFFIX: &str = "...";
    let suffix_chars = SUFFIX.chars().count();
    if max_chars <= suffix_chars {
        return text.chars().take(max_chars).collect();
    }
    let keep = max_chars - suffix_chars;
    let end_byte = text
        .char_indices()
        .nth(keep)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    format!("{}{SUFFIX}", &text[..end_byte])
}

fn normalize_history_entries<'a>(
    lines: impl Iterator<Item = &'a str>,
    max_entries: usize,
    sanitize_newlines: bool,
) -> Vec<String> {
    if max_entries == 0 {
        return Vec::new();
    }

    let mut out: Vec<String> = Vec::new();
    for raw in lines {
        let entry = if sanitize_newlines {
            raw.replace("\r\n", " ").replace(['\r', '\n'], " ")
        } else {
            raw.trim_end_matches('\r').to_string()
        };
        if entry.trim().is_empty() {
            continue;
        }
        if out.last().is_some_and(|prev| prev == &entry) {
            continue;
        }
        out.push(entry);
    }

    if out.len() > max_entries {
        let drop_count = out.len() - max_entries;
        out.drain(..drop_count);
    }
    out
}

fn write_string_atomically(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let existing_perms = std::fs::metadata(path).ok().map(|m| m.permissions());
    let write_tmp = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        if let Some(perms) = existing_perms {
            let _ = std::fs::set_permissions(&tmp_path, perms);
        }
        file.write_all(content.as_bytes())
            .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
        file.flush()
            .with_context(|| format!("failed to flush temp file {}", tmp_path.display()))?;
        Ok(())
    })();

    if write_tmp.is_ok() {
        if std::fs::rename(&tmp_path, path).is_ok() {
            return Ok(());
        }
        let _ = std::fs::remove_file(&tmp_path);
    } else {
        let _ = std::fs::remove_file(&tmp_path);
    }

    std::fs::write(path, content.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_paths_are_sandboxed_in_tests() {
        assert!(default_settings_path().starts_with(test_sandbox_dir()));
        assert!(default_repl_history_path().starts_with(test_sandbox_dir()));
        assert!(
            crate::history::HistoryStore::default_store()
                .dir()
                .starts_with(test_sandbox_dir())
        );
    }

    use super::*;
    use tempfile::TempDir;

    #[test]
    fn load_missing_and_malformed_returns_default() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.json");
        assert_eq!(load_settings_from(&missing), HarnessSettings::default());

        let malformed = dir.path().join("bad.json");
        std::fs::write(&malformed, "{not valid json").unwrap();
        assert_eq!(load_settings_from(&malformed), HarnessSettings::default());
    }

    #[test]
    fn save_and_reload_roundtrip() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("settings.json");
        let settings = HarnessSettings {
            compact_backend: Some("claude".to_string()),
            compact_model: Some("haiku".to_string()),
            compact_reasoning: Some("low".to_string()),
            default_backend: Some("agy".to_string()),
            default_model: Some("gemini-4-hydrogen".to_string()),
            default_reasoning: Some("high".to_string()),
            advisor_backend: Some("claude".to_string()),
            advisor_model: Some("opus".to_string()),
            advisor_reasoning: Some("high".to_string()),
            subagent_default_backend: Some("claude".to_string()),
            subagent_session_ttl_secs: Some(60),
            subagent_stagger: Some(false),
            subagent_root_cwd: Some(true),
            subagent_max_timeout_ms: Some(900_000),
            subagent_roles: BTreeMap::from([(
                "coder".to_string(),
                BTreeMap::from([(
                    "claude".to_string(),
                    RoleModel {
                        model: "opus".to_string(),
                        reasoning: Some("max".to_string()),
                    },
                )]),
            )]),
            ..Default::default()
        };

        save_settings_to(&path, &settings).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded, settings);
    }

    #[test]
    fn parses_target_account_suffix() {
        let none = BTreeMap::new();
        let pinned = parse_target_spec("claude@work/default", &none).unwrap();
        assert_eq!(pinned.backend, BackendPreset::Claude);
        assert_eq!(pinned.account.as_deref(), Some("work"));
        assert_eq!(pinned.model.as_deref(), Some("default"));
        assert_eq!(pinned.label(), "claude@work/default");

        let plain = parse_target_spec("claude/sonnet", &none).unwrap();
        assert_eq!(plain.account, None);
        assert_eq!(plain.label(), "claude/sonnet");

        assert!(parse_target_spec("claude@/sonnet", &none).is_err());
        assert!(parse_target_spec("claude@", &none).is_err());

        let custom = BTreeMap::from([(
            "x".to_string(),
            CustomBackendSpec {
                cmd: "echo".to_string(),
                args: Vec::new(),
            },
        )]);
        assert!(parse_target_spec("custom:x@work/m", &custom).is_err());
    }

    #[test]
    fn path_precedence_for_settings_and_history() {
        assert_eq!(
            resolve_settings_path(
                Some(OsStr::new("/custom/cfg")),
                Some(OsStr::new("/xdg/cfg")),
                Some(OsStr::new("/home/u")),
            ),
            PathBuf::from("/custom/cfg/settings.json")
        );
        assert_eq!(
            resolve_settings_path(
                None,
                Some(OsStr::new("/xdg/cfg")),
                Some(OsStr::new("/home/u")),
            ),
            PathBuf::from("/xdg/cfg/mini_harness/settings.json")
        );
        assert_eq!(
            resolve_settings_path(None, Some(OsStr::new("  ")), Some(OsStr::new("/home/u"))),
            PathBuf::from("/home/u/.config/mini_harness/settings.json")
        );
        assert_eq!(
            resolve_settings_path(None, None, None),
            PathBuf::from(".mini_harness/settings.json")
        );

        assert_eq!(
            resolve_repl_history_path(
                Some(OsStr::new("/custom/state")),
                Some(OsStr::new("/xdg/state")),
                Some(OsStr::new("/home/u")),
            ),
            PathBuf::from("/custom/state/repl_history")
        );
        assert_eq!(
            resolve_repl_history_path(
                None,
                Some(OsStr::new("/xdg/state")),
                Some(OsStr::new("/home/u")),
            ),
            PathBuf::from("/xdg/state/mini_harness/repl_history")
        );
        assert_eq!(
            resolve_repl_history_path(None, None, Some(OsStr::new("/home/u"))),
            PathBuf::from("/home/u/.local/state/mini_harness/repl_history")
        );
        assert_eq!(
            resolve_repl_history_path(None, None, None),
            PathBuf::from(".mini_harness/repl_history")
        );
    }

    #[test]
    fn parse_model_spec_variants() {
        assert_eq!(parse_model_spec(""), (None, None));
        assert_eq!(parse_model_spec("  default "), (None, None));
        assert_eq!(parse_model_spec("NONE"), (None, None));
        assert_eq!(parse_model_spec("Clear"), (None, None));
        assert_eq!(parse_model_spec("reset"), (None, None));
        assert_eq!(parse_model_spec("haiku"), (None, Some("haiku".to_string())));
        assert_eq!(
            parse_model_spec("claude/haiku"),
            (Some("claude".to_string()), Some("haiku".to_string()))
        );
        assert_eq!(
            parse_model_spec("agy/gemini-4-hydrogen"),
            (
                Some("agy".to_string()),
                Some("gemini-4-hydrogen".to_string())
            )
        );
    }

    #[test]
    fn format_compact_model_setting_variants() {
        let unset = HarnessSettings::default();
        assert_eq!(
            format_compact_model_setting(&unset),
            "<active model> (default)"
        );

        let model_only = HarnessSettings {
            compact_model: Some("haiku".to_string()),
            ..Default::default()
        };
        assert_eq!(format_compact_model_setting(&model_only), "haiku");

        let backend_model_reasoning = HarnessSettings {
            compact_backend: Some("claude".to_string()),
            compact_model: Some("haiku".to_string()),
            compact_reasoning: Some("low".to_string()),
            ..Default::default()
        };
        assert_eq!(
            format_compact_model_setting(&backend_model_reasoning),
            "claude/haiku (reasoning: low)"
        );
    }

    #[test]
    fn advisor_settings_roundtrip_and_formatting() {
        let unset = HarnessSettings::default();
        assert_eq!(
            format_advisor_model_setting(&unset),
            "<backend default> (opus / gemini-4-neon)"
        );

        let backend_only = HarnessSettings {
            advisor_backend: Some("agy".to_string()),
            ..Default::default()
        };
        assert_eq!(
            format_advisor_model_setting(&backend_only),
            "agy/<backend default> (opus / gemini-4-neon)"
        );

        let full = HarnessSettings {
            advisor_backend: Some("claude".to_string()),
            advisor_model: Some("opus".to_string()),
            advisor_reasoning: Some("high".to_string()),
            ..Default::default()
        };
        assert_eq!(
            format_advisor_model_setting(&full),
            "claude/opus (reasoning: high)"
        );

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("advisor_settings.json");
        save_settings_to(&path, &full).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded, full);
    }

    #[test]
    fn format_transcript_respects_budget_and_utf8_boundaries() {
        let turns = vec![
            ("user".to_string(), "first question".to_string()),
            ("assistant".to_string(), "first answer".to_string()),
            ("user".to_string(), "latest question".to_string()),
        ];
        let out = format_transcript_for_compact(&turns, 45);
        assert!(out.contains("USER: latest question"));
        assert!(!out.contains("first question"));
        assert!(out.chars().count() <= 45);

        let huge_utf8 = vec![("user".to_string(), "🦀".repeat(50))];
        let truncated = format_transcript_for_compact(&huge_utf8, 20);
        assert!(truncated.starts_with("USER: "));
        assert!(truncated.ends_with("..."));
        assert!(truncated.chars().count() <= 20);
    }

    #[test]
    fn build_compact_prompt_and_replay_formatters() {
        let prompt_no_focus = build_compact_prompt("USER: hi\n\nASSISTANT: hello", None);
        assert!(prompt_no_focus.contains("User goals & requests"));
        assert!(prompt_no_focus.contains("USER: hi"));
        assert!(!prompt_no_focus.contains("Focus instructions:"));

        let prompt_with_focus =
            build_compact_prompt("USER: hi", Some("preserve failing test names"));
        assert!(prompt_with_focus.contains("Focus instructions: preserve failing test names"));

        let replay = format_compacted_replay_context("  Summary body.  ");
        assert_eq!(
            replay,
            "[Compacted conversation summary from earlier turns]\nSummary body.\n\nContinue seamlessly from this state.\n\n"
        );
    }

    #[test]
    fn repl_history_roundtrip_dedup_and_cap() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state").join("repl_history");

        let entries = vec![
            "cmd1".to_string(),
            "   ".to_string(),
            "cmd1".to_string(),
            "cmd2\r\narg".to_string(),
            "cmd3\nline".to_string(),
            "cmd4".to_string(),
            "cmd4".to_string(),
        ];

        save_repl_history_to(&path, &entries, 3).unwrap();
        let loaded = load_repl_history_from(&path, 10);
        assert_eq!(loaded, vec!["cmd2 arg", "cmd3 line", "cmd4"]);

        let capped = load_repl_history_from(&path, 2);
        assert_eq!(capped, vec!["cmd3 line", "cmd4"]);
    }

    #[test]
    fn subagent_setting_commands_and_defaults() {
        let mut s = HarnessSettings::default();
        assert_eq!(s.session_ttl_secs(), 300);
        assert!(s.stagger_enabled());
        assert!(!s.root_cwd_enabled());
        assert_eq!(s.max_timeout_ms(), 3_600_000);
        apply_subagent_setting(&mut s, "session-ttl 60").unwrap();
        apply_subagent_setting(&mut s, "stagger off").unwrap();
        apply_subagent_setting(&mut s, "root-cwd on").unwrap();
        apply_subagent_setting(&mut s, "max-timeout 900000").unwrap();
        apply_subagent_setting(&mut s, "default-backend claude").unwrap();
        assert_eq!(s.session_ttl_secs(), 60);
        assert!(!s.stagger_enabled());
        assert!(s.root_cwd_enabled());
        assert_eq!(s.max_timeout_ms(), 900_000);
        assert_eq!(s.subagent_default_backend.as_deref(), Some("claude"));
        assert!(apply_subagent_setting(&mut s, "stagger maybe").is_err());
        assert!(apply_subagent_setting(&mut s, "bogus 1").is_err());
        assert!(apply_subagent_setting(&mut s, "default-backend nope").is_err());
        apply_subagent_setting(&mut s, "stagger default").unwrap();
        assert!(s.stagger_enabled());
    }

    #[test]
    fn backend_settings_keep_legacy_grammar_and_order() {
        let mut settings = HarnessSettings::default();
        for (backend, model) in [
            ("agy", "gemini-4-neon"),
            ("claude", "sonnet"),
            ("opencode", "opencode/nemotron-3.5-super-vl-free"),
            ("codex", "gpt-6.3-astra"),
        ] {
            assert_eq!(default_role_model("main", backend).unwrap().model, model);
        }
        for backend in [
            "AGY",
            " agy ",
            "gemini",
            "claude-adapter",
            "codex-acp",
            "custom",
        ] {
            assert!(default_role_model("main", backend).is_none(), "{backend:?}");
        }
        for (backend, cap) in [
            ("agy", 5),
            ("claude", 5),
            ("opencode", 5),
            ("codex", 1),
            ("custom", 1),
            (" CLAUDE-ACP ", 5),
            ("opencode-acp", 1),
        ] {
            assert_eq!(settings.session_cap(backend), cap, "{backend:?}");
        }
        apply_subagent_setting(&mut settings, "cap-claude 2").unwrap();
        assert_eq!(settings.session_cap("claude-agent-acp"), 2);

        let err = apply_subagent_setting(&mut settings, "cap-codex-acp 2")
            .unwrap_err()
            .to_string();
        assert!(err.contains("cap-claude|cap-opencode|cap-agy|cap-custom|cap-codex <n>"));
        let err = apply_subagent_setting(&mut settings, "default-backend CLAUDE-ACP")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "unknown backend `claude-acp` (expected agy|claude|opencode|codex|auto)"
        );
        assert!(apply_role_command(&mut settings, "coder claude-acp opus").is_err());
    }

    #[test]
    fn role_command_validation_and_display() {
        let mut s = HarnessSettings::default();
        assert!(apply_role_command(&mut s, "coder agy").is_err());
        assert!(apply_role_command(&mut s, "custom agy x").is_err());
        assert!(apply_role_command(&mut s, "wizard agy x").is_err());
        assert!(apply_role_command(&mut s, "coder vim x").is_err());
        let msg = apply_role_command(&mut s, "fast gemini gemini-x").unwrap();
        assert_eq!(msg, "fast/agy = gemini-x reasoning=low");
        let lines = format_roles_setting(&s);
        assert_eq!(lines.len(), 20);
        assert!(
            lines
                .iter()
                .any(|l| l == "fast/agy = gemini-x reasoning=low *")
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "advisor/agy = gemini-4-neon reasoning=high")
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "advisor/claude = opus reasoning=high")
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "coder/claude = sonnet reasoning=high")
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "coder/opencode = opencode/big-pickle reasoning=high")
        );
    }

    #[test]
    fn custom_backends_and_target_specs() {
        let mut s = HarnessSettings::default();
        assert!(
            !serde_json::to_string(&s)
                .unwrap()
                .contains("custom_backends")
        );
        s = serde_json::from_str(
            r#"{"custom_backends":{"astra":{"cmd":"/opt/a b/acp","args":["--acp","it's"]}}}"#,
        )
        .unwrap();
        let t = parse_target_spec("custom:astra/gpt-astra", &s.custom_backends).unwrap();
        assert_eq!(t.backend, BackendPreset::Custom);
        assert_eq!(t.label(), "custom:astra/gpt-astra");
        let (program, args) =
            crate::config::split_command_line(t.custom_cmd.as_deref().unwrap()).unwrap();
        assert_eq!(program, "/opt/a b/acp");
        assert_eq!(args, ["--acp", "it's"]);

        let t = parse_target_spec("opencode/openai/gpt-5", &s.custom_backends).unwrap();
        assert_eq!(t.model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(
            parse_target_spec("claude", &s.custom_backends)
                .unwrap()
                .model,
            None
        );
        for bad in ["custom:nope/m", "custom/m", "claude/", "wat/m", ""] {
            assert!(parse_target_spec(bad, &s.custom_backends).is_err(), "{bad}");
        }
    }

    #[test]
    fn codex_role_defaults_and_aliases() {
        let mut settings = HarnessSettings::default();
        for (role, model, effort) in [
            ("fast", "gpt-6-luna", "medium"),
            ("coder", "gpt-6.2-sol", "high"),
            ("designer", "gpt-6.3-astra", "high"),
            ("research", "gpt-6.3-astra", "medium"),
        ] {
            let selected = settings.role_model(role, "codex").unwrap();
            assert_eq!(selected.model, model);
            assert_eq!(selected.reasoning.as_deref(), Some(effort));
        }
        assert_eq!(settings.session_cap("codex-acp"), 1);
        apply_subagent_setting(&mut settings, "default-backend codex-acp").unwrap();
        assert_eq!(settings.subagent_default_backend.as_deref(), Some("codex"));
        apply_role_command(&mut settings, "coder codex-acp gpt-6-sol").unwrap();
        assert_eq!(
            settings.role_model("coder", "codex").unwrap().model,
            "gpt-6-sol"
        );
        let (model, effort) = advisor_defaults(BackendPreset::Codex);
        assert_eq!(model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(effort.as_deref(), Some("medium"));
    }

    #[test]
    fn opencode_role_command_and_default_backend() {
        let mut s = HarnessSettings::default();
        // Override with explicit reasoning
        let msg = apply_role_command(&mut s, "coder opencode opencode/custom-coder low").unwrap();
        assert_eq!(msg, "coder/opencode = opencode/custom-coder reasoning=low");
        assert_eq!(
            s.role_model("coder", "opencode"),
            Some(RoleModel {
                model: "opencode/custom-coder".to_string(),
                reasoning: Some("low".to_string()),
            })
        );
        // Alias opencode-acp without explicit reasoning inherits default reasoning
        let msg = apply_role_command(&mut s, "fast opencode-acp opencode/custom-fast").unwrap();
        assert_eq!(msg, "fast/opencode = opencode/custom-fast reasoning=medium");
        let lines = format_roles_setting(&s);
        assert!(
            lines
                .iter()
                .any(|l| l == "coder/opencode = opencode/custom-coder reasoning=low *")
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "fast/opencode = opencode/custom-fast reasoning=medium *")
        );
        // Reset back to built-in default
        let msg = apply_role_command(&mut s, "coder opencode default").unwrap();
        assert_eq!(msg, "coder/opencode reset to built-in default");
        assert_eq!(
            s.role_model("coder", "opencode"),
            Some(RoleModel {
                model: "opencode/big-pickle".to_string(),
                reasoning: Some("high".to_string()),
            })
        );

        // subagent default-backend opencode / opencode-acp / auto
        apply_subagent_setting(&mut s, "default-backend opencode").unwrap();
        assert_eq!(s.subagent_default_backend.as_deref(), Some("opencode"));
        apply_subagent_setting(&mut s, "default-backend opencode-acp").unwrap();
        assert_eq!(s.subagent_default_backend.as_deref(), Some("opencode"));
        apply_subagent_setting(&mut s, "default-backend auto").unwrap();
        assert_eq!(s.subagent_default_backend.as_deref(), Some("auto"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        save_settings_to(&path, &s).unwrap();
        let reloaded = load_settings_from(&path);
        assert_eq!(reloaded.subagent_default_backend.as_deref(), Some("auto"));
        apply_subagent_setting(&mut s, "default-backend default").unwrap();
        assert_eq!(s.subagent_default_backend, None);
    }

    #[test]
    fn native_compact_toggle_and_backend_gate() {
        let mut s = HarnessSettings::default();
        assert!(!use_native_compact(&s, BackendPreset::Claude));
        apply_compact_setting(&mut s, "native on").unwrap();
        assert!(use_native_compact(&s, BackendPreset::Claude));
        assert!(use_native_compact(&s, BackendPreset::ClaudeAdapter));
        assert!(!use_native_compact(&s, BackendPreset::Agy));
        apply_compact_setting(&mut s, "native off").unwrap();
        assert!(!s.native_compact);
        assert!(apply_compact_setting(&mut s, "native").is_err());
        assert!(apply_compact_setting(&mut s, "native maybe").is_err());
    }

    #[test]
    fn compact_stale_ttl_default_roundtrip_and_backward_compat() {
        let mut s = HarnessSettings::default();
        assert_eq!(s.compact_stale_ttl_secs(), 172_800);

        for (arg, stored, effective) in [
            ("stale-ttl 0", Some(0), 0),
            ("stale-ttl 86400", Some(86_400), 86_400),
            ("stale-ttl default", None, 172_800),
        ] {
            apply_compact_setting(&mut s, arg).unwrap();
            let json = serde_json::to_string(&s).unwrap();
            let loaded: HarnessSettings = serde_json::from_str(&json).unwrap();
            assert_eq!(loaded.compact_stale_ttl_secs, stored, "{arg}");
            assert_eq!(loaded.compact_stale_ttl_secs(), effective, "{arg}");
        }
        assert!(apply_compact_setting(&mut s, "stale-ttl").is_err());
        assert!(apply_compact_setting(&mut s, "stale-ttl -1").is_err());
        assert!(apply_compact_setting(&mut s, "stale-ttl soon").is_err());

        let legacy: HarnessSettings =
            serde_json::from_str(r#"{"compact_model": "haiku"}"#).unwrap();
        assert_eq!(legacy.compact_stale_ttl_secs, None);
    }

    #[test]
    fn compact_timeout_clamps_and_defaults() {
        let cases = [
            (None, 120),
            (Some(0), 120),
            (Some(5), 10),
            (Some(300), 300),
            (Some(99999), 3600),
        ];
        for (input, expected_secs) in cases {
            let settings = HarnessSettings {
                compact_timeout_secs: input,
                ..Default::default()
            };
            assert_eq!(
                compact_timeout(&settings),
                std::time::Duration::from_secs(expected_secs),
                "compact_timeout_secs={input:?}"
            );
        }
    }

    #[test]
    fn compact_timeout_secs_serde_and_backward_compat() {
        let with_timeout: HarnessSettings =
            serde_json::from_str(r#"{"compact_timeout_secs": 300}"#).unwrap();
        assert_eq!(with_timeout.compact_timeout_secs, Some(300));

        let legacy: HarnessSettings =
            serde_json::from_str(r#"{"compact_backend": "claude", "compact_model": "haiku"}"#)
                .unwrap();
        assert_eq!(legacy.compact_backend.as_deref(), Some("claude"));
        assert_eq!(legacy.compact_model.as_deref(), Some("haiku"));
        assert_eq!(legacy.compact_timeout_secs, None);
    }

    #[test]
    fn replay_settings_defaults_and_token_budget() {
        let s = HarnessSettings::default();
        assert!(s.backend_switch_replay_enabled());
        assert_eq!(s.replay_resume_chars(), DEFAULT_REPLAY_RESUME_CHARS);
        assert_eq!(s.replay_subagent_chars(), DEFAULT_REPLAY_SUBAGENT_CHARS);

        // Token budget overrides both char budgets (chars ≈ tokens * 4).
        let tokens = HarnessSettings {
            replay_budget_tokens: Some(3_000),
            ..Default::default()
        };
        assert_eq!(tokens.replay_resume_chars(), 12_000);
        assert_eq!(tokens.replay_subagent_chars(), 12_000);

        let tokens_small = HarnessSettings {
            replay_budget_tokens: Some(1_024),
            ..Default::default()
        };
        assert_eq!(tokens_small.replay_resume_chars(), 4_096);
        assert_eq!(tokens_small.replay_subagent_chars(), 4_096);

        // Char overrides apply when no token budget is set.
        let chars = HarnessSettings {
            replay_resume_chars: Some(2_000),
            replay_subagent_chars: Some(3_000),
            ..Default::default()
        };
        assert_eq!(chars.replay_resume_chars(), 2_000);
        assert_eq!(chars.replay_subagent_chars(), 3_000);
        let chars_and_tokens = HarnessSettings {
            replay_resume_chars: Some(3_000),
            replay_budget_tokens: Some(500),
            ..Default::default()
        };
        // Token budget (500 * 4 = 2_000) wins over the distinct char override (3_000),
        // so this assertion cannot pass by coincidence.
        assert_eq!(chars_and_tokens.replay_resume_chars(), 2_000);
    }

    #[test]
    fn apply_replay_setting_keys_and_defaults() {
        let mut s = HarnessSettings::default();
        apply_replay_setting(&mut s, "backend-switch-replay off").unwrap();
        assert!(!s.backend_switch_replay_enabled());
        apply_replay_setting(&mut s, "resume-chars 2048").unwrap();
        apply_replay_setting(&mut s, "subagent-chars 4096").unwrap();
        apply_replay_setting(&mut s, "budget-tokens 1500").unwrap();
        assert_eq!(s.replay_resume_chars(), 6_000);
        assert_eq!(s.replay_subagent_chars(), 6_000);
        assert!(apply_replay_setting(&mut s, "budget-tokens default").is_ok());
        assert_eq!(s.replay_resume_chars(), 2_048);
        assert_eq!(s.replay_subagent_chars(), 4_096);
        assert!(apply_replay_setting(&mut s, "backend-switch-replay default").is_ok());
        assert!(s.backend_switch_replay_enabled());
        assert!(apply_replay_setting(&mut s, "resume-chars abc").is_err());
        assert!(apply_replay_setting(&mut s, "bogus 1").is_err());
        assert!(apply_replay_setting(&mut s, "resume-chars").is_err());

        let mut s2 = HarnessSettings::default();
        apply_replay_setting(&mut s2, "backend-switch-replay off").unwrap();
        apply_replay_setting(&mut s2, "budget-tokens 800").unwrap();
        apply_replay_setting(&mut s2, "resume-chars default").unwrap();
        assert!(!s2.backend_switch_replay_enabled());
        assert_eq!(s2.replay_subagent_chars(), 3_200);
        let lines = format_replay_settings(&s2);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("backend_switch_replay = false"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("replay_budget_tokens = 800"))
        );
    }

    #[test]
    fn replay_settings_serde_roundtrip_and_backward_compat() {
        let full: HarnessSettings = serde_json::from_str(
            r#"{"backend_switch_replay": false, "replay_resume_chars": 4096,
                "replay_subagent_chars": 8192, "replay_budget_tokens": 1000}"#,
        )
        .unwrap();
        assert!(!full.backend_switch_replay_enabled());
        // The token budget (1000 tokens ≈ 4000 chars) overrides the char fields.
        assert_eq!(full.replay_resume_chars(), 4_000);
        assert_eq!(full.replay_subagent_chars(), 4_000);
        assert_eq!(full.replay_budget_tokens, Some(1_000));

        let legacy: HarnessSettings =
            serde_json::from_str(r#"{"compact_model": "haiku"}"#).unwrap();
        assert_eq!(legacy.replay_resume_chars(), DEFAULT_REPLAY_RESUME_CHARS);
        assert_eq!(
            legacy.replay_subagent_chars(),
            DEFAULT_REPLAY_SUBAGENT_CHARS
        );
        assert!(legacy.backend_switch_replay_enabled());

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("replay_settings.json");
        save_settings_to(&path, &full).unwrap();
        assert_eq!(load_settings_from(&path), full);
    }

    #[test]
    fn account_strategy_parse_format_and_sticky_robin_alias() {
        use crate::accounts::AccountStrategy;

        for (raw, expected) in [
            ("failover", AccountStrategy::Failover),
            ("least_loaded", AccountStrategy::LeastLoaded),
            ("least-loaded", AccountStrategy::LeastLoaded),
            ("round_robin", AccountStrategy::RoundRobin),
            ("highest_quota", AccountStrategy::HighestQuota),
            ("cache_robin", AccountStrategy::CacheRobin),
            ("cache-robin", AccountStrategy::CacheRobin),
            ("sticky_robin", AccountStrategy::CacheRobin),
            ("sticky-robin", AccountStrategy::CacheRobin),
        ] {
            assert_eq!(parse_account_strategy(raw).unwrap(), expected, "{raw}");
        }
        assert!(parse_account_strategy("bogus").is_err());

        let mut s = HarnessSettings::default();
        assert_eq!(format_account_strategy(s.account_strategy), "cache_robin");
        apply_account_strategy_setting(&mut s, "failover").unwrap();
        assert_eq!(s.account_strategy, AccountStrategy::Failover);
        apply_account_strategy_setting(&mut s, "sticky_robin").unwrap();
        assert_eq!(s.account_strategy, AccountStrategy::CacheRobin);
        assert_eq!(format_account_strategy(s.account_strategy), "cache_robin");
        assert_eq!(s.account_strategy.to_string(), "cache_robin");

        let from_alias: HarnessSettings =
            serde_json::from_str(r#"{"account_strategy": "sticky_robin"}"#).unwrap();
        assert_eq!(from_alias.account_strategy, AccountStrategy::CacheRobin);
        let serialized = serde_json::to_string(&from_alias).unwrap();
        assert!(serialized.contains(r#""account_strategy":"cache_robin""#));
    }

    #[test]
    fn save_account_strategy_to_preserves_other_keys_and_rejects_corrupt() {
        use crate::accounts::AccountStrategy;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"compact_model":"haiku","show_thoughts":true,"design":{"panels":{}},"future_key":42}"#,
        )
        .unwrap();

        let saved = save_account_strategy_to(&path, "sticky_robin").unwrap();
        assert_eq!(saved, AccountStrategy::CacheRobin);

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["account_strategy"], "cache_robin");
        assert_eq!(raw["compact_model"], "haiku");
        assert_eq!(raw["show_thoughts"], true);
        assert_eq!(raw["design"], serde_json::json!({"panels": {}}));
        assert_eq!(raw["future_key"], 42);

        // Invalid strategy leaves the existing file untouched.
        let before = std::fs::read(&path).unwrap();
        assert!(save_account_strategy_to(&path, "bogus").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // Corrupted settings.json is never silently clobbered.
        let bad_path = dir.path().join("bad.json");
        std::fs::write(&bad_path, "{corrupt").unwrap();
        assert!(save_account_strategy_to(&bad_path, "cache_robin").is_err());
        assert_eq!(std::fs::read_to_string(&bad_path).unwrap(), "{corrupt");
    }

    #[test]
    fn cache_robin_tunables_default_roundtrip_and_legacy_files() {
        use crate::accounts::CacheRobinSettings;

        // Old settings.json files without the key load with defaults and stay unchanged on save.
        let legacy: HarnessSettings = serde_json::from_str(r#"{"compact_model":"haiku"}"#).unwrap();
        assert_eq!(legacy.cache_robin, CacheRobinSettings::default());
        let serialized = serde_json::to_string(&legacy).unwrap();
        assert!(!serialized.contains("cache_robin\":{"), "{serialized}");

        // Partial objects fill the remaining fields with defaults and are persisted.
        let custom: HarnessSettings = serde_json::from_str(
            r#"{"cache_robin":{"weighted":false,"reserve_priority":300,"parent_affinity_min_quota_pct":40}}"#,
        )
        .unwrap();
        assert!(!custom.cache_robin.weighted);
        assert_eq!(custom.cache_robin.reserve_priority, 300);
        assert_eq!(custom.cache_robin.urgency_alpha_pct, 50);
        assert_eq!(custom.cache_robin.urgency_reference_hours, 168);
        assert_eq!(custom.cache_robin.parent_affinity_min_quota_pct, 40);
        let partial_default: HarnessSettings =
            serde_json::from_str(r#"{"cache_robin":{"weighted":false}}"#).unwrap();
        assert_eq!(
            partial_default.cache_robin.parent_affinity_min_quota_pct,
            25
        );
        let reloaded: HarnessSettings =
            serde_json::from_str(&serde_json::to_string(&custom).unwrap()).unwrap();
        assert_eq!(reloaded, custom);
    }
}
