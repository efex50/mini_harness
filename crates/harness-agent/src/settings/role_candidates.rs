//! Human-owned Main Agent role candidate list store (`role_candidates.json`).
//!
//! Precedence on read:
//! 1. Main Agent JSON file (`<config_dir>/server/main_agent/role_candidates.json`, or
//!    `$MINI_HARNESS_ROLE_CANDIDATES_PATH`, or server `main_agent/role_candidates.json`)
//! 2. Legacy `settings.json` `role_candidates`
//! 3. Built-in defaults
//!
//! Security: written atomically with `0600` permissions (refusing symlinks) and write-protected
//! by `WorkspaceGuard` so LLM/MainAgent/subagent tool calls cannot mutate it.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use harness_core::fleet::redact::redact_secrets;

use super::{
    CONFIGURABLE_ROLE_CANDIDATES, HarnessSettings, MAIN_ROLE, TEMP_FILE_COUNTER, USER_ROLE,
    default_role_model,
};
use crate::backends::{preset_id, role_id};
use crate::config::BackendPreset;
use crate::tools::roles::{RoleCandidate, parse_role_candidate};

/// Returns `true` when `role` is a configurable key in `role_candidates.json`
/// (`main`, `coder`, `designer`, `fast`, `advisor`, `research`, `user`).
pub fn is_configurable_role_candidate(role: &str) -> bool {
    CONFIGURABLE_ROLE_CANDIDATES.contains(&role)
}

/// Parses a candidate of `role`: the one validator of every write path. The `user` role
/// (personal workspaces) takes only the `claude` backend, without an account pin.
pub fn parse_role_candidate_for(role: &str, raw: &str) -> Result<RoleCandidate> {
    let cand = parse_role_candidate(raw)?;
    if role == USER_ROLE {
        let claude = preset_id(BackendPreset::Claude);
        if cand.backend != claude {
            bail!(
                "role `{USER_ROLE}` accepts only the `{claude}` backend (personal workspaces need its disabled native tools)"
            );
        }
        if cand.account.is_some() {
            bail!("role `{USER_ROLE}` does not accept an account pin");
        }
    }
    Ok(cand)
}

/// Valid configured `user` entries. There is no built-in pool, and hand-edited entries the
/// validator refuses are skipped with a redacted warning.
pub fn user_role_candidates(loaded: &LoadedRoleCandidates) -> Vec<RoleCandidate> {
    loaded
        .for_role(USER_ROLE)
        .unwrap_or_default()
        .iter()
        .filter_map(|raw| match parse_role_candidate_for(USER_ROLE, raw) {
            Ok(cand) => Some(cand),
            Err(err) => {
                eprintln!(
                    "[roles] ignoring invalid `{USER_ROLE}` candidate `{}`: {}",
                    redact_secrets(raw),
                    redact_secrets(&format!("{err:#}"))
                );
                None
            }
        })
        .collect()
}

/// Returns the default `role_candidates.json` entry (`<backend>/<model>[-<level>]`) for the
/// Main Agent given a configured [`BackendPreset`], or `None` for [`BackendPreset::Custom`].
pub fn default_main_candidate_for_backend(backend: BackendPreset) -> Option<String> {
    let backend_id = role_id(backend)?;
    let rm = default_role_model(MAIN_ROLE, backend_id)?;
    Some(match rm.reasoning {
        Some(level) => format!("{backend_id}/{}-{level}", rm.model),
        None => format!("{backend_id}/{}", rm.model),
    })
}

/// Returns the full default `"main"` candidate pool with `fallback_backend` ordered first as
/// tie-breaker, or an empty vector for [`BackendPreset::Custom`].
pub fn default_main_candidates_for_backend(
    backend: BackendPreset,
    settings: &HarnessSettings,
) -> Vec<String> {
    let Some(backend_id) = role_id(backend) else {
        return Vec::new();
    };
    let mut effective = settings.clone();
    effective.subagent_default_backend = Some(backend_id.to_string());
    let empty = LoadedRoleCandidates::default();
    crate::tools::roles::role_candidates_for_with_source(MAIN_ROLE, &effective, &empty)
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.to_string())
        .collect()
}

/// Ensures `role_candidates.json` at `path` contains a dynamic `"main"` pool for the Main Agent.
///
/// - No-op (returns `Ok(false)`) when `fallback_backend` is [`BackendPreset::Custom`] or when
///   `"main"` is already configured with a multi-candidate or custom override.
/// - Automatically upgrades the legacy single-entry auto-seeded default
///   (`[default_main_candidate_for_backend(fallback_backend)]`) into the full multi-backend
///   default `"main"` pool so `"main"` participates in dynamic score-based ranking.
/// - Refuses symlinks and corrupt JSON without overwriting existing content.
/// - When creating a new file while legacy `settings.role_candidates` is non-empty, copies valid
///   legacy entries alongside `"main"` so creating `role_candidates.json` never silently shadows
///   legacy `settings.json` role lists.
pub fn ensure_main_role_candidate_persisted(
    path: &Path,
    settings: &HarnessSettings,
    fallback_backend: BackendPreset,
) -> Result<bool> {
    let Some(default_entry) = default_main_candidate_for_backend(fallback_backend) else {
        return Ok(false);
    };
    let default_pool = default_main_candidates_for_backend(fallback_backend, settings);
    if default_pool.is_empty() {
        return Ok(false);
    }
    let mut map = match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut seeded = BTreeMap::new();
            for (role, entries) in &settings.role_candidates {
                let key = role.trim().to_ascii_lowercase();
                if !is_configurable_role_candidate(&key) {
                    continue;
                }
                let valid: Vec<String> = entries
                    .iter()
                    .filter_map(|e| parse_role_candidate_for(&key, e).ok())
                    .map(|c| c.to_string())
                    .collect();
                if !valid.is_empty() {
                    seeded.insert(key, valid);
                }
            }
            seeded
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "refusing to read/write role candidates through symlink: {}",
                path.display()
            );
        }
        Ok(_) => read_and_parse_map(path)?,
    };
    if let Some(existing) = map.get(MAIN_ROLE)
        && !existing.is_empty()
    {
        let is_legacy_single_pin =
            existing.len() == 1 && existing[0].eq_ignore_ascii_case(&default_entry);
        if !is_legacy_single_pin {
            return Ok(false);
        }
    }
    map.insert(MAIN_ROLE.to_string(), default_pool);
    save_role_candidates_to(path, &map)?;
    Ok(true)
}

/// Origin of the effective role candidate lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RoleCandidatesSource {
    /// Loaded from the dedicated Main Agent JSON file.
    MainAgentJson(PathBuf),
    /// Loaded from legacy `settings.json` `role_candidates`.
    SettingsJson,
    /// Using built-in role candidate defaults.
    #[default]
    Default,
}

impl RoleCandidatesSource {
    /// Human-readable source label for CLI/status display.
    pub fn label(&self) -> String {
        match self {
            Self::MainAgentJson(path) => format!("main_agent json ({})", path.display()),
            Self::SettingsJson => "settings.json".to_string(),
            Self::Default => "default".to_string(),
        }
    }

    /// Short source tag without path details.
    pub fn short_label(&self) -> &'static str {
        match self {
            Self::MainAgentJson(_) => "main_agent json",
            Self::SettingsJson => "settings.json",
            Self::Default => "default",
        }
    }
}

/// Effective role candidate map together with provenance and any parse warning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedRoleCandidates {
    pub map: BTreeMap<String, Vec<String>>,
    pub source: RoleCandidatesSource,
    /// Present when the Main Agent JSON file existed but failed to read/parse (fail-open fallback).
    pub warning: Option<String>,
}

impl LoadedRoleCandidates {
    /// Configured candidate list for `role`, if non-empty.
    pub fn for_role(&self, role: &str) -> Option<&[String]> {
        self.map
            .get(role)
            .filter(|list| !list.is_empty())
            .map(Vec::as_slice)
    }

    /// Whether a legacy `settings.json` migration hint should be surfaced to the operator.
    pub fn should_suggest_migration(&self, settings: &HarnessSettings) -> bool {
        matches!(self.source, RoleCandidatesSource::SettingsJson)
            && self.warning.is_none()
            && !settings.role_candidates.is_empty()
    }
}

/// Canonical write target for the Main Agent `role_candidates.json` file.
pub fn default_role_candidates_path() -> PathBuf {
    #[cfg(test)]
    {
        super::test_sandbox_dir()
            .join("config")
            .join("server")
            .join("main_agent")
            .join(harness_core::paths::ROLE_CANDIDATES_FILE)
    }
    #[cfg(not(test))]
    {
        if let Some(p) = harness_core::paths::main_agent_role_candidates_path() {
            return p;
        }
        super::default_settings_path()
            .parent()
            .unwrap_or_else(|| Path::new(".mini_harness"))
            .join("server")
            .join("main_agent")
            .join(harness_core::paths::ROLE_CANDIDATES_FILE)
    }
}

/// Resolves the best existing Main Agent `role_candidates.json` path for reading.
///
/// Checks `explicit` (e.g. the server's `main_root/role_candidates.json`) first when present on
/// disk, then [`default_role_candidates_path`], then `<config_dir>/main_agent/role_candidates.json`
/// (outside unit tests). If none exist, returns `explicit` or [`default_role_candidates_path`].
pub fn resolve_read_role_candidates_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit
        && p.exists()
    {
        return p.to_path_buf();
    }
    let primary = default_role_candidates_path();
    if primary.exists() {
        return primary;
    }
    #[cfg(not(test))]
    if std::env::var_os(harness_core::paths::ROLE_CANDIDATES_PATH_ENV)
        .filter(|v| !v.is_empty())
        .is_none()
        && let Some(fallback) = harness_core::paths::fallback_main_agent_role_candidates_path()
        && fallback.exists()
    {
        return fallback;
    }
    explicit.map(Path::to_path_buf).unwrap_or(primary)
}

/// Loads effective role candidate lists using precedence:
/// `main_agent_path` JSON -> `settings.role_candidates` -> built-in defaults.
///
/// If `main_agent_path` exists but is a symlink or contains invalid JSON, records a visible
/// `warning` and fails open to `settings.role_candidates` / defaults so routing stays available.
pub fn load_role_candidates_from(
    main_agent_path: Option<&Path>,
    settings: &HarnessSettings,
) -> LoadedRoleCandidates {
    if let Some(path) = main_agent_path
        && let Ok(meta) = std::fs::symlink_metadata(path)
    {
        if meta.file_type().is_symlink() {
            return fallback_with_warning(
                settings,
                format!(
                    "refusing to read role candidates from symlink `{}`; falling back",
                    path.display()
                ),
            );
        }
        match read_and_parse_map(path) {
            Ok(map) => {
                return LoadedRoleCandidates {
                    map,
                    source: RoleCandidatesSource::MainAgentJson(path.to_path_buf()),
                    warning: None,
                };
            }
            Err(err) => {
                return fallback_with_warning(
                    settings,
                    format!(
                        "failed to load role candidates from `{}` ({err:#}); falling back",
                        path.display()
                    ),
                );
            }
        }
    }

    if !settings.role_candidates.is_empty() {
        return LoadedRoleCandidates {
            map: normalize_map(settings.role_candidates.clone()),
            source: RoleCandidatesSource::SettingsJson,
            warning: None,
        };
    }

    LoadedRoleCandidates::default()
}

/// Loads effective role candidates from the default Main Agent JSON path and `settings`.
pub fn load_effective_role_candidates(settings: &HarnessSettings) -> LoadedRoleCandidates {
    let path = resolve_read_role_candidates_path(None);
    load_role_candidates_from(Some(&path), settings)
}

/// Loads effective role candidates, preferring an explicit server `main_agent` JSON path if given.
pub fn load_effective_role_candidates_with_override(
    explicit_path: Option<&Path>,
    settings: &HarnessSettings,
) -> LoadedRoleCandidates {
    let path = resolve_read_role_candidates_path(explicit_path);
    load_role_candidates_from(Some(&path), settings)
}

/// Reads the raw JSON map at `path` for mutation. Returns an empty map when the file does not
/// exist yet, and returns an error (never silently overwrites) when the file is corrupt or a
/// symlink.
pub fn load_role_candidates_file_map(path: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "refusing to read/write role candidates through symlink: {}",
                path.display()
            );
        }
        Ok(_) => {}
    }
    read_and_parse_map(path)
}

/// Atomically writes `map` to `path` as pretty JSON with `0600` permissions (Unix), refusing
/// symlinks on the target path.
pub fn save_role_candidates_to(path: &Path, map: &BTreeMap<String, Vec<String>>) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!(
            "refusing to write role candidates through symlink: {}",
            path.display()
        );
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }

    let normalized = normalize_map(map.clone());
    let mut json =
        serde_json::to_string_pretty(&normalized).context("failed to serialize role candidates")?;
    json.push('\n');

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(harness_core::paths::ROLE_CANDIDATES_FILE);
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> Result<()> {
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
        file.write_all(json.as_bytes())
            .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync temp file {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to atomically replace {} with {}",
                path.display(),
                tmp_path.display()
            )
        });
    }
    Ok(())
}

/// True when `args` targets a candidate-list subcommand (`<role> list|add|remove|move|clear` or
/// `migrate`) rather than the legacy per-backend single-model `/role <role> <backend> <model>`.
pub fn is_role_candidate_list_subcommand(args: &str) -> bool {
    let mut parts = args.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    if first.eq_ignore_ascii_case("migrate") {
        return true;
    }
    let Some(second) = parts.next() else {
        return false;
    };
    matches!(
        second.to_ascii_lowercase().as_str(),
        "list" | "add" | "remove" | "move" | "clear"
    )
}

/// Applies a role-candidate subcommand directly against the Main Agent JSON file at `path`.
///
/// Returns `(message, wrote_file)`.
pub fn apply_role_candidates_file_command(
    path: &Path,
    settings: &HarnessSettings,
    args: &str,
) -> Result<(String, bool)> {
    const USAGE: &str = "Usage: role <main|coder|designer|fast|advisor|research|user> <list|add <entry> [--at N]|remove <N|entry>|move <from> <to>|clear> | role migrate [--force]";
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.is_empty() {
        bail!(USAGE);
    }

    if parts[0].eq_ignore_ascii_case("migrate") {
        let force = match parts.as_slice() {
            [_] => false,
            [_, "--force"] => true,
            _ => bail!("Usage: role migrate [--force]"),
        };
        let msg = migrate_role_candidates_to_file(settings, path, force)?;
        return Ok((msg, true));
    }

    if parts.len() < 2 {
        bail!(USAGE);
    }
    let role = parts[0].to_ascii_lowercase();
    if !is_configurable_role_candidate(&role) {
        bail!("unknown or non-configurable role `{}`. {USAGE}", parts[0]);
    }

    match parts[1].to_ascii_lowercase().as_str() {
        "list" => {
            if parts.len() != 2 {
                bail!("Usage: role {role} list");
            }
            let loaded = load_role_candidates_from(Some(path), settings);
            let cands =
                crate::tools::roles::role_candidates_for_with_source(&role, settings, &loaded)?;
            let role_source = if loaded.for_role(&role).is_some() {
                loaded.source.label()
            } else {
                "default".to_string()
            };
            let mut lines = vec![format!("{role} candidates ({role_source}):")];
            if let Some(warn) = &loaded.warning {
                lines.push(format!("  warning: {warn}"));
            }
            for (idx, c) in cands.iter().enumerate() {
                lines.push(format!("  {}. {c}", idx + 1));
            }
            if cands.is_empty() && role == USER_ROLE {
                lines.push("  not set, worker default".to_string());
            }
            if loaded.should_suggest_migration(settings) {
                lines.push(format!(
                    "  hint: run `mini_harness role migrate` to move role_candidates to {}",
                    path.display()
                ));
            }
            Ok((lines.join("\n"), false))
        }
        "clear" => {
            if parts.len() != 2 {
                bail!("Usage: role {role} clear");
            }
            let mut map = load_role_candidates_file_map(path)?;
            map.remove(&role);
            save_role_candidates_to(path, &map)?;
            let fallback = if role == USER_ROLE {
                "not set, worker default"
            } else {
                "using defaults"
            };
            Ok((
                format!(
                    "{role} candidate list cleared in {} ({fallback})",
                    path.display()
                ),
                true,
            ))
        }
        "add" => {
            if parts.len() != 3 && !(parts.len() == 5 && parts[3] == "--at") {
                bail!("Usage: role {role} add <backend[/model[-level]]> [--at N]");
            }
            let parsed = parse_role_candidate_for(&role, parts[2])?;
            let canonical = parsed.to_string();
            let mut map = load_role_candidates_file_map(path)?;
            let list = map.entry(role.clone()).or_default();
            if list.iter().any(|e| e.eq_ignore_ascii_case(&canonical)) {
                bail!("candidate `{canonical}` is already in `{role}`");
            }
            let msg = if parts.len() == 5 {
                let pos: usize = parts[4]
                    .parse()
                    .with_context(|| format!("invalid position `{}` (expected 1..)", parts[4]))?;
                if pos == 0 || pos > list.len() + 1 {
                    bail!(
                        "position {pos} out of range (expected 1..={})",
                        list.len() + 1
                    );
                }
                list.insert(pos - 1, canonical.clone());
                format!("added `{canonical}` to `{role}` at position {pos}")
            } else {
                list.push(canonical.clone());
                format!("added `{canonical}` to `{role}` (position {})", list.len())
            };
            save_role_candidates_to(path, &map)?;
            Ok((msg, true))
        }
        "remove" => {
            if parts.len() != 3 {
                bail!("Usage: role {role} remove <N|entry>");
            }
            let mut map = load_role_candidates_file_map(path)?;
            let Some(list) = map.get_mut(&role) else {
                bail!(
                    "no configured candidate list for `{role}` in {}",
                    path.display()
                );
            };
            let removed = if let Ok(pos) = parts[2].parse::<usize>() {
                if pos == 0 || pos > list.len() {
                    bail!("position {pos} out of range (expected 1..={})", list.len());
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
                map.remove(&role);
            }
            save_role_candidates_to(path, &map)?;
            Ok((format!("removed `{removed}` from `{role}`"), true))
        }
        "move" => {
            if parts.len() != 4 {
                bail!("Usage: role {role} move <from> <to>");
            }
            let mut map = load_role_candidates_file_map(path)?;
            let Some(list) = map.get_mut(&role) else {
                bail!(
                    "no configured candidate list for `{role}` in {}",
                    path.display()
                );
            };
            let from: usize = parts[2]
                .parse()
                .with_context(|| format!("invalid position `{}`", parts[2]))?;
            let to: usize = parts[3]
                .parse()
                .with_context(|| format!("invalid position `{}`", parts[3]))?;
            if from == 0 || from > list.len() || to == 0 || to > list.len() {
                bail!("positions must be in 1..={}", list.len());
            }
            let item = list.remove(from - 1);
            list.insert(to - 1, item.clone());
            save_role_candidates_to(path, &map)?;
            Ok((
                format!("moved `{item}` in `{role}` from {from} to {to}"),
                true,
            ))
        }
        _ => bail!(USAGE),
    }
}

/// One-time helper copying `settings.role_candidates` to `target_path` without modifying or
/// deleting `settings.json`.
pub fn migrate_role_candidates_to_file(
    settings: &HarnessSettings,
    target_path: &Path,
    force: bool,
) -> Result<String> {
    if settings.role_candidates.is_empty() {
        bail!("settings.json has no `role_candidates` entries to migrate");
    }
    if target_path.exists() && !force {
        bail!(
            "{} already exists (pass `--force` to overwrite)",
            target_path.display()
        );
    }
    // Validate every entry before writing so we never write a broken file.
    for (role, entries) in &settings.role_candidates {
        let role_key = role.trim().to_ascii_lowercase();
        if !is_configurable_role_candidate(&role_key) {
            bail!("settings.json contains unsupported role `{role}` in `role_candidates`");
        }
        for entry in entries {
            parse_role_candidate_for(&role_key, entry)?;
        }
    }
    save_role_candidates_to(target_path, &settings.role_candidates)?;
    Ok(format!(
        "migrated {} role(s) from settings.json to {} (settings.json was not modified)",
        settings.role_candidates.len(),
        target_path.display()
    ))
}

fn fallback_with_warning(settings: &HarnessSettings, warning: String) -> LoadedRoleCandidates {
    if !settings.role_candidates.is_empty() {
        LoadedRoleCandidates {
            map: normalize_map(settings.role_candidates.clone()),
            source: RoleCandidatesSource::SettingsJson,
            warning: Some(warning),
        }
    } else {
        LoadedRoleCandidates {
            map: BTreeMap::new(),
            source: RoleCandidatesSource::Default,
            warning: Some(warning),
        }
    }
}

fn read_and_parse_map(path: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let parsed: BTreeMap<String, Vec<String>> = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    Ok(normalize_map(parsed))
}

fn normalize_map(raw: BTreeMap<String, Vec<String>>) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for (role, entries) in raw {
        let key = role.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let cleaned: Vec<String> = entries
            .into_iter()
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty())
            .collect();
        if !cleaned.is_empty() {
            out.insert(key, cleaned);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_role_validator_guards_every_write_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("role_candidates.json");
        let settings = HarnessSettings::default();
        for bad in ["agy/sonnet", "codex/sol-high", "claude@work/opus"] {
            let add = format!("user add {bad}");
            assert!(apply_role_candidates_file_command(&path, &settings, &add).is_err());
            let mut s = HarnessSettings::default();
            assert!(crate::settings::apply_role_command(&mut s, &add).is_err());
            assert!(s.role_candidates.get(USER_ROLE).is_none_or(Vec::is_empty));
            let mut legacy = HarnessSettings::default();
            legacy
                .role_candidates
                .insert(USER_ROLE.into(), vec![bad.to_string()]);
            assert!(migrate_role_candidates_to_file(&legacy, &path, false).is_err());
        }
        assert!(
            crate::settings::apply_role_command(&mut settings.clone(), "user claude opus").is_err()
        );
        assert!(!path.exists());
        apply_role_candidates_file_command(&path, &settings, "user add claude/opus-high").unwrap();
        assert_eq!(
            load_role_candidates_file_map(&path).unwrap()[USER_ROLE],
            ["claude/opus-high"]
        );
    }

    #[test]
    fn user_role_has_no_default_pool_and_ignores_hand_edited_entries() {
        let settings = HarnessSettings::default();
        let resolve = |loaded: &LoadedRoleCandidates| {
            crate::tools::roles::role_candidates_for_with_source(USER_ROLE, &settings, loaded)
                .unwrap()
        };
        let mut loaded = LoadedRoleCandidates::default();
        assert!(resolve(&loaded).is_empty());
        let report =
            crate::tools::roles::format_role_candidates_report(&settings, &loaded, |_, _, _| {
                crate::tools::roles::BackendHealth::Ready
            });
        assert!(report.contains("not set, worker default"), "{report}");

        loaded.map.insert(
            USER_ROLE.into(),
            vec![
                "agy/sonnet".into(),
                "garbage".into(),
                "claude@work/opus".into(),
                "claude/sonnet".into(),
            ],
        );
        let cands = resolve(&loaded);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].to_string(), "claude/sonnet");
    }

    #[test]
    fn user_is_not_a_subagent_role() {
        assert!(!crate::settings::SUBAGENT_ROLES.contains(&USER_ROLE));
        assert!(crate::tools::roles::SubagentRole::parse(USER_ROLE).is_err());
        let err = crate::tools::roles::resolve_role_with(
            Some(USER_ROLE),
            None,
            None,
            None,
            false,
            &HarnessSettings::default(),
            |_| crate::tools::roles::BackendHealth::Ready,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown subagent role"), "{err}");
    }

    #[test]
    fn precedence_main_agent_json_over_settings_over_default() {
        let dir = tempfile::tempdir().unwrap();
        let rc_path = dir.path().join("server/main_agent/role_candidates.json");

        // 1. Neither file nor settings -> Default.
        let empty = HarnessSettings::default();
        let loaded = load_role_candidates_from(Some(&rc_path), &empty);
        assert_eq!(loaded.source, RoleCandidatesSource::Default);
        assert!(loaded.warning.is_none());
        assert!(loaded.map.is_empty());

        // 2. Settings only -> SettingsJson + migration hint.
        let mut with_settings = HarnessSettings::default();
        with_settings
            .role_candidates
            .insert("coder".into(), vec!["claude/sonnet-high".into()]);
        let loaded = load_role_candidates_from(Some(&rc_path), &with_settings);
        assert_eq!(loaded.source, RoleCandidatesSource::SettingsJson);
        assert!(loaded.should_suggest_migration(&with_settings));
        assert_eq!(
            loaded.for_role("coder"),
            Some(&["claude/sonnet-high".to_string()][..])
        );

        // 3. Main Agent JSON present -> takes precedence over settings.json.
        let mut json_map = BTreeMap::new();
        json_map.insert(
            "coder".into(),
            vec!["agy/sonnet-high".into(), "codex/sol-high".into()],
        );
        save_role_candidates_to(&rc_path, &json_map).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&rc_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "role_candidates.json must be 0600");
        }
        let loaded = load_role_candidates_from(Some(&rc_path), &with_settings);
        assert_eq!(
            loaded.source,
            RoleCandidatesSource::MainAgentJson(rc_path.clone())
        );
        assert!(loaded.warning.is_none());
        assert!(!loaded.should_suggest_migration(&with_settings));
        assert_eq!(
            loaded.for_role("coder"),
            Some(&["agy/sonnet-high".to_string(), "codex/sol-high".to_string()][..])
        );
    }

    #[test]
    fn corrupt_json_fails_open_with_visible_warning() {
        let dir = tempfile::tempdir().unwrap();
        let rc_path = dir.path().join("role_candidates.json");
        std::fs::write(&rc_path, "{ not valid json").unwrap();

        let empty = HarnessSettings::default();
        let loaded = load_role_candidates_from(Some(&rc_path), &empty);
        assert_eq!(loaded.source, RoleCandidatesSource::Default);
        assert!(
            loaded
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("failed to load role candidates")),
            "expected parse warning, got {:?}",
            loaded.warning
        );

        // Mutation refuses to overwrite a corrupt file.
        assert!(
            apply_role_candidates_file_command(&rc_path, &empty, "coder add agy/sonnet-high")
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_role_candidates_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.json");
        std::fs::write(&target, r#"{"coder":["agy/sonnet-high"]}"#).unwrap();
        let link = dir.path().join("role_candidates.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let empty = HarnessSettings::default();
        let loaded = load_role_candidates_from(Some(&link), &empty);
        assert_eq!(loaded.source, RoleCandidatesSource::Default);
        assert!(
            loaded
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("symlink"))
        );

        assert!(save_role_candidates_to(&link, &BTreeMap::new()).is_err());
    }

    #[test]
    fn file_commands_and_migrate_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let rc_path = dir.path().join("server/main_agent/role_candidates.json");
        let mut settings = HarnessSettings::default();
        settings.role_candidates.insert(
            "coder".into(),
            vec!["agy/sonnet-high".into(), "claude/sonnet-high".into()],
        );

        // Migrate from settings.json without modifying settings.
        let (msg, wrote) =
            apply_role_candidates_file_command(&rc_path, &settings, "migrate").unwrap();
        assert!(wrote);
        assert!(msg.contains("migrated 1 role(s)"));
        assert_eq!(settings.role_candidates["coder"].len(), 2);

        // Refuses overwrite without --force.
        assert!(apply_role_candidates_file_command(&rc_path, &settings, "migrate").is_err());

        // Add, move, remove, list, clear.
        let (_, wrote) = apply_role_candidates_file_command(
            &rc_path,
            &settings,
            "coder add codex/sol-high --at 2",
        )
        .unwrap();
        assert!(wrote);
        let (listed, wrote) =
            apply_role_candidates_file_command(&rc_path, &settings, "coder list").unwrap();
        assert!(!wrote);
        assert!(listed.contains("main_agent json"));
        assert!(listed.contains("2. codex/sol-high"));

        apply_role_candidates_file_command(&rc_path, &settings, "coder move 3 1").unwrap();
        let map = load_role_candidates_file_map(&rc_path).unwrap();
        assert_eq!(
            map["coder"],
            vec!["claude/sonnet-high", "agy/sonnet-high", "codex/sol-high"]
        );

        apply_role_candidates_file_command(&rc_path, &settings, "coder remove 2").unwrap();
        let map = load_role_candidates_file_map(&rc_path).unwrap();
        assert_eq!(map["coder"], vec!["claude/sonnet-high", "codex/sol-high"]);

        apply_role_candidates_file_command(&rc_path, &settings, "coder clear").unwrap();
        let map = load_role_candidates_file_map(&rc_path).unwrap();
        assert!(!map.contains_key("coder"));
    }

    #[test]
    fn main_candidate_defaults_use_primary_backend_ids() {
        let settings = HarnessSettings::default();
        for (adapter, primary, expected) in [
            (
                BackendPreset::Gemini,
                BackendPreset::Agy,
                "agy/gemini-4-neon-high",
            ),
            (
                BackendPreset::ClaudeAdapter,
                BackendPreset::Claude,
                "claude/sonnet-high",
            ),
        ] {
            assert_eq!(
                default_main_candidate_for_backend(adapter).as_deref(),
                Some(expected)
            );
            let pool = default_main_candidates_for_backend(adapter, &settings);
            assert_eq!(pool.first().map(String::as_str), Some(expected));
            assert_eq!(
                pool,
                default_main_candidates_for_backend(primary, &settings)
            );
        }
        assert_eq!(
            default_main_candidate_for_backend(BackendPreset::Custom),
            None
        );
        assert!(default_main_candidates_for_backend(BackendPreset::Custom, &settings).is_empty());
    }

    #[test]
    fn main_role_persisted_loaded_and_editable_via_commands() {
        let dir = tempfile::tempdir().unwrap();
        let rc_path = dir.path().join("server/main_agent/role_candidates.json");
        let mut settings = HarnessSettings::default();
        settings
            .role_candidates
            .insert("coder".into(), vec!["agy/sonnet-high".into()]);

        // Custom backend never seeds disk.
        assert!(
            !ensure_main_role_candidate_persisted(&rc_path, &settings, BackendPreset::Custom)
                .unwrap()
        );
        assert!(!rc_path.exists());

        // Seeding creates role_candidates.json with the full dynamic "main" pool (starting with
        // the configured fallback backend) while preserving legacy settings roles.
        assert!(
            ensure_main_role_candidate_persisted(&rc_path, &settings, BackendPreset::Claude)
                .unwrap()
        );
        let map = load_role_candidates_file_map(&rc_path).unwrap();
        assert_eq!(map["main"][0], "claude/sonnet-high");
        assert!(
            map["main"].iter().any(|e| e == "agy/gemini-4-neon-high"),
            "seeded main pool should include agy gemini: {:?}",
            map["main"]
        );
        assert!(
            map["main"].iter().any(|e| e == "agy/sonnet-high"),
            "seeded main pool should include agy claude/gpt: {:?}",
            map["main"]
        );
        assert!(
            map["main"].iter().any(|e| e.starts_with("codex/")),
            "seeded main pool should include codex: {:?}",
            map["main"]
        );
        assert_eq!(map["coder"], vec!["agy/sonnet-high"]);

        // Calling again when "main" already has a multi-candidate pool is a no-op.
        assert!(
            !ensure_main_role_candidate_persisted(&rc_path, &settings, BackendPreset::Agy).unwrap()
        );
        let map_after = load_role_candidates_file_map(&rc_path).unwrap();
        assert_eq!(map_after["main"], map["main"]);

        // Legacy single-candidate auto-seeded pin is upgraded to the full dynamic pool.
        let mut legacy_pin = BTreeMap::new();
        legacy_pin.insert("main".into(), vec!["agy/gemini-4-neon-high".into()]);
        save_role_candidates_to(&rc_path, &legacy_pin).unwrap();
        assert!(
            ensure_main_role_candidate_persisted(&rc_path, &settings, BackendPreset::Agy).unwrap()
        );
        let upgraded = load_role_candidates_file_map(&rc_path).unwrap();
        assert!(upgraded["main"].len() > 1, "{:?}", upgraded["main"]);
        assert_eq!(upgraded["main"][0], "agy/gemini-4-neon-high");

        // CLI/REPL/Telegram file commands support `main`.
        let mut two = BTreeMap::new();
        two.insert("main".into(), vec!["claude/sonnet-high".into()]);
        save_role_candidates_to(&rc_path, &two).unwrap();
        let (_, wrote) = apply_role_candidates_file_command(
            &rc_path,
            &settings,
            "main add agy/gemini-4-neon-high --at 1",
        )
        .unwrap();
        assert!(wrote);
        let (listed, wrote) =
            apply_role_candidates_file_command(&rc_path, &settings, "main list").unwrap();
        assert!(!wrote);
        assert!(listed.contains("1. agy/gemini-4-neon-high"));
        assert!(listed.contains("2. claude/sonnet-high"));

        apply_role_candidates_file_command(&rc_path, &settings, "main move 2 1").unwrap();
        let map = load_role_candidates_file_map(&rc_path).unwrap();
        assert_eq!(
            map["main"],
            vec!["claude/sonnet-high", "agy/gemini-4-neon-high"]
        );

        // Corrupt JSON is never overwritten by ensure_main_role_candidate_persisted.
        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, "{ broken").unwrap();
        assert!(
            ensure_main_role_candidate_persisted(&corrupt, &settings, BackendPreset::Agy).is_err()
        );
        assert_eq!(std::fs::read_to_string(&corrupt).unwrap(), "{ broken");
    }

    #[test]
    fn advisor_role_candidates_persist_and_reorder_in_json() {
        let dir = tempfile::tempdir().unwrap();
        let rc_path = dir.path().join("main_agent/role_candidates.json");
        let settings = HarnessSettings::default();

        assert!(is_configurable_role_candidate("advisor"));

        let (msg, wrote) =
            apply_role_candidates_file_command(&rc_path, &settings, "advisor add claude/opus-high")
                .unwrap();
        assert!(wrote);
        assert!(msg.contains("claude/opus-high"));

        let (_, wrote) = apply_role_candidates_file_command(
            &rc_path,
            &settings,
            "advisor add agy/gemini-4-neon-high --at 1",
        )
        .unwrap();
        assert!(wrote);

        let (listed, wrote) =
            apply_role_candidates_file_command(&rc_path, &settings, "advisor list").unwrap();
        assert!(!wrote);
        assert!(listed.contains("1. agy/gemini-4-neon-high"), "{listed}");
        assert!(listed.contains("2. claude/opus-high"), "{listed}");

        let loaded = load_role_candidates_from(Some(&rc_path), &settings);
        assert_eq!(
            loaded.for_role("advisor"),
            Some(
                &[
                    "agy/gemini-4-neon-high".to_string(),
                    "claude/opus-high".to_string()
                ][..]
            )
        );

        apply_role_candidates_file_command(&rc_path, &settings, "advisor move 2 1").unwrap();
        let map = load_role_candidates_file_map(&rc_path).unwrap();
        assert_eq!(
            map["advisor"],
            vec!["claude/opus-high", "agy/gemini-4-neon-high"]
        );

        apply_role_candidates_file_command(&rc_path, &settings, "advisor clear").unwrap();
        let map = load_role_candidates_file_map(&rc_path).unwrap();
        assert!(!map.contains_key("advisor"));
    }

    #[test]
    fn effective_role_candidates_respects_explicit_and_stays_hermetic() {
        let dir = tempfile::tempdir().unwrap();
        let rc_path = dir.path().join("main_agent/role_candidates.json");
        let empty = HarnessSettings::default();

        // Missing explicit path in unit tests returns Default (never reads host config).
        let initial = load_effective_role_candidates_with_override(Some(&rc_path), &empty);
        assert_eq!(initial.source, RoleCandidatesSource::Default);
        assert!(initial.map.is_empty());

        // Creating the explicit path loads it cleanly.
        let mut map = BTreeMap::new();
        map.insert("coder".into(), vec!["claude/sonnet-high".into()]);
        save_role_candidates_to(&rc_path, &map).unwrap();
        let loaded = load_effective_role_candidates_with_override(Some(&rc_path), &empty);
        assert_eq!(loaded.source, RoleCandidatesSource::MainAgentJson(rc_path));
        assert_eq!(
            loaded.for_role("coder"),
            Some(&["claude/sonnet-high".to_string()][..])
        );
    }
}
