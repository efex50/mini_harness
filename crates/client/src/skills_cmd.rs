//! Shared `/skills` listing and safe reading helpers for the REPL and Neovim bridge.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use harness_agent::settings::{HarnessSettings, RepoSkillsMode, load_settings_from};
use harness_agent::skills::{
    SESSION_READ_BUDGET, SkillEntry, SkillIndex, SkillRead, SkillTier, discover_dir,
    is_valid_skill_name, repo_skills, trust_key, user_skills_dir,
};
use harness_core::fleet::redact::redact_secrets;
use repl_core::reducer::strip_controls;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RepoTrustStatus {
    NoRepoSkills,
    DisabledByPolicy {
        disk_count: usize,
    },
    EnabledByPolicy {
        loaded_count: usize,
    },
    AskTrusted {
        loaded_count: usize,
    },
    AskUntrusted {
        disk_count: usize,
        digest_changed: bool,
    },
}

pub(crate) struct WorkspaceSkills {
    pub(crate) settings: HarnessSettings,
    pub(crate) index: SkillIndex,
    pub(crate) repo_status: RepoTrustStatus,
    repo_disk: Vec<SkillEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkillsAction<'a> {
    List,
    Read(&'a str),
}

pub(crate) fn user_skills_dir_for(settings_path: &Path) -> PathBuf {
    settings_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(user_skills_dir, |dir| dir.join("skills"))
}

fn clean_inline(text: &str) -> String {
    redact_secrets(&strip_controls(&text.replace(['\n', '\r', '\t'], " ")))
}

fn repo_mode_str(mode: RepoSkillsMode) -> &'static str {
    match mode {
        RepoSkillsMode::Ask => "ask",
        RepoSkillsMode::On => "on",
        RepoSkillsMode::Off => "off",
    }
}

fn repo_status_summary(status: &RepoTrustStatus) -> String {
    match status {
        RepoTrustStatus::NoRepoSkills => "no repo skills in .mini_harness/skills".to_string(),
        RepoTrustStatus::DisabledByPolicy { disk_count } => {
            format!("disabled by skills_repo=off ({disk_count} repo skill(s) not loaded)")
        }
        RepoTrustStatus::EnabledByPolicy { loaded_count } => {
            format!("enabled by skills_repo=on ({loaded_count} repo skill(s) loaded)")
        }
        RepoTrustStatus::AskTrusted { loaded_count } => {
            format!("trusted ({loaded_count} repo skill(s) loaded)")
        }
        RepoTrustStatus::AskUntrusted {
            disk_count,
            digest_changed: true,
        } => {
            format!("untrusted: changed since approval ({disk_count} repo skill(s) not loaded)")
        }
        RepoTrustStatus::AskUntrusted {
            disk_count,
            digest_changed: false,
        } => {
            format!("untrusted: awaiting approval ({disk_count} repo skill(s) not loaded)")
        }
    }
}

pub(crate) fn load_workspace_skills(cwd: &Path, settings_path: &Path) -> WorkspaceSkills {
    let settings = load_settings_from(settings_path);
    let mut entries = discover_dir(&user_skills_dir_for(settings_path), SkillTier::User);
    let repo_found = repo_skills(cwd);
    let mut repo_disk = Vec::new();

    let repo_status = match settings.skills_repo {
        RepoSkillsMode::Off => match repo_found {
            None => RepoTrustStatus::NoRepoSkills,
            Some((repo, _)) => {
                let disk_count = repo.len();
                repo_disk = repo;
                RepoTrustStatus::DisabledByPolicy { disk_count }
            }
        },
        RepoSkillsMode::On => match repo_found {
            None => RepoTrustStatus::NoRepoSkills,
            Some((repo, _)) => {
                let loaded_count = repo.len();
                entries.extend(repo);
                RepoTrustStatus::EnabledByPolicy { loaded_count }
            }
        },
        RepoSkillsMode::Ask => match repo_found {
            None => RepoTrustStatus::NoRepoSkills,
            Some((repo, digest)) => {
                let key = trust_key(cwd);
                match settings.trusted_skill_dirs.get(&key) {
                    Some(saved) if saved == &digest => {
                        let loaded_count = repo.len();
                        entries.extend(repo);
                        RepoTrustStatus::AskTrusted { loaded_count }
                    }
                    Some(_) => {
                        let disk_count = repo.len();
                        repo_disk = repo;
                        RepoTrustStatus::AskUntrusted {
                            disk_count,
                            digest_changed: true,
                        }
                    }
                    None => {
                        let disk_count = repo.len();
                        repo_disk = repo;
                        RepoTrustStatus::AskUntrusted {
                            disk_count,
                            digest_changed: false,
                        }
                    }
                }
            }
        },
    };

    WorkspaceSkills {
        settings,
        index: SkillIndex::new(entries),
        repo_status,
        repo_disk,
    }
}

pub(crate) fn parse_skills_args(args: &str) -> Result<SkillsAction<'_>> {
    let mut words = args.split_whitespace();
    let Some(first) = words.next() else {
        return Ok(SkillsAction::List);
    };
    if !first.eq_ignore_ascii_case("read") {
        bail!("usage: /skills [read <name>]");
    }
    let Some(target) = words.next() else {
        bail!("usage: /skills read <name>");
    };
    if words.next().is_some() {
        bail!("usage: /skills read <name>");
    }
    Ok(SkillsAction::Read(target))
}

fn entry_trust_label(tier: SkillTier, repo_status: &RepoTrustStatus) -> &'static str {
    match tier {
        SkillTier::User => "trusted (user)",
        SkillTier::Repo => match repo_status {
            RepoTrustStatus::AskTrusted { .. } => "dir-trusted (untrusted_skill)",
            RepoTrustStatus::EnabledByPolicy { .. } => "mode=on (untrusted_skill)",
            _ => "untrusted_skill",
        },
        SkillTier::Main => "main",
        SkillTier::Project => "project",
    }
}

pub(crate) fn format_skills_list(ws: &WorkspaceSkills, is_remote: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "repo mode: {}", repo_mode_str(ws.settings.skills_repo));
    let _ = writeln!(out, "repo trust: {}", repo_status_summary(&ws.repo_status));
    if is_remote {
        let _ = writeln!(
            out,
            "note: remote session uses server-managed project skills; showing local workspace skills"
        );
    }

    if ws.index.is_empty() {
        out.push_str("(no loaded skills)");
        return out;
    }

    let _ = writeln!(out, "loaded skills ({}):", ws.index.entries().len());
    for entry in ws.index.entries() {
        let tier = entry.tier.as_str();
        let trust = entry_trust_label(entry.tier, &ws.repo_status);
        let desc = clean_inline(&entry.meta.description);
        let _ = write!(
            out,
            "- {}  [tier={tier}, name={}, trust={trust}]  {desc}",
            entry.id, entry.meta.name
        );
        if !entry.meta.roles.is_empty() {
            let _ = write!(out, "  [roles: {}]", entry.meta.roles.join(", "));
        }
        if !entry.meta.tools.is_empty() {
            let _ = write!(out, "  [tools: {}]", entry.meta.tools.join(", "));
        }
        out.push('\n');
    }
    out.trim_end_matches('\n').to_string()
}

fn resolve_skill_id(ws: &WorkspaceSkills, target: &str) -> Result<String> {
    if let Some((tier, name)) = target.split_once(':') {
        if !matches!(tier, "user" | "repo") || !is_valid_skill_name(name) {
            bail!("invalid skill id `{target}` (expected user:<name> or repo:<name>)");
        }
        if ws.index.entries().iter().any(|e| e.id == target) {
            return Ok(target.to_string());
        }
        if tier == "repo" && ws.repo_disk.iter().any(|e| e.meta.name == name) {
            bail!(
                "repo skill `{target}` is not loaded ({})",
                repo_status_summary(&ws.repo_status)
            );
        }
        bail!("unknown skill `{target}`");
    }

    if !is_valid_skill_name(target) {
        bail!(
            "invalid skill name `{target}` (expected [a-z0-9][a-z0-9-]{{0,47}} or <user|repo>:<name>)"
        );
    }

    let matches: Vec<&SkillEntry> = ws
        .index
        .entries()
        .iter()
        .filter(|e| e.meta.name == target)
        .collect();
    match matches.as_slice() {
        [] => {
            if ws.repo_disk.iter().any(|e| e.meta.name == target) {
                bail!(
                    "repo skill `repo:{target}` is not loaded ({})",
                    repo_status_summary(&ws.repo_status)
                );
            }
            bail!("unknown skill `{target}`");
        }
        [only] => Ok(only.id.clone()),
        _ => {
            let ids: Vec<&str> = matches.iter().map(|e| e.id.as_str()).collect();
            bail!("ambiguous skill `{target}`; specify {}", ids.join(" or "));
        }
    }
}

pub(crate) fn read_workspace_skill(ws: &WorkspaceSkills, target: &str) -> Result<String> {
    let id = resolve_skill_id(ws, target)?;
    let entry = ws
        .index
        .entries()
        .iter()
        .find(|e| e.id == id)
        .with_context(|| format!("unknown skill `{id}`"))?;

    let mut budget = SESSION_READ_BUDGET;
    let read: SkillRead = ws.index.read_skill(&id, &mut budget)?;
    let trust = entry_trust_label(read.tier, &ws.repo_status);

    let mut out = String::new();
    let _ = writeln!(out, "id: {}", read.id);
    let _ = writeln!(out, "tier: {}", read.tier.as_str());
    let _ = writeln!(out, "trust: {trust}");
    let _ = writeln!(out, "sha256: {}", read.sha256);
    let _ = writeln!(
        out,
        "description: {}",
        clean_inline(&entry.meta.description)
    );
    if !entry.meta.roles.is_empty() {
        let _ = writeln!(out, "roles: {}", entry.meta.roles.join(", "));
    }
    if !entry.meta.tools.is_empty() {
        let _ = writeln!(out, "tools: {}", entry.meta.tools.join(", "));
    }
    if read.truncated {
        let _ = writeln!(out, "note: body truncated to size cap");
    }
    if read.changed_since_index {
        let _ = writeln!(out, "note: file changed on disk since indexing");
    }
    let _ = writeln!(out);
    out.push_str(&read.body);
    Ok(out)
}

pub(crate) fn run_skills_command(
    cwd: &Path,
    settings_path: &Path,
    args: &str,
    is_remote: bool,
) -> Result<String> {
    let action = parse_skills_args(args)?;
    let ws = load_workspace_skills(cwd, settings_path);
    match action {
        SkillsAction::List => Ok(format_skills_list(&ws, is_remote)),
        SkillsAction::Read(target) => read_workspace_skill(&ws, target),
    }
}
