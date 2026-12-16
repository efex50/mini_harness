use std::ffi::OsStr;

use anyhow::Context;

use crate::backends::{BackendProvider, CatalogModel};
use crate::config::{BackendPreset, split_command_line};

macro_rules! claude_id {
    () => {
        "claude"
    };
}

pub const CLAUDE_ID: &str = claude_id!();
pub const CLAUDE_CLI_EXAMPLES: &str = concat!("`", claude_id!(), " -p`");

pub const CLAUDE_FULL_REASONING_LEVELS: &[&str] =
    &["default", "low", "medium", "high", "xhigh", "max"];
pub const CLAUDE_LEGACY_REASONING_LEVELS: &[&str] = &["default", "low", "medium", "high", "max"];

pub const CLAUDE_MODELS: &[CatalogModel] = &[
    CatalogModel {
        id: "opus",
        name: "Opus 5.5",
        description: "For complex work and everyday tasks",
        reasoning_levels: CLAUDE_FULL_REASONING_LEVELS,
    },
    CatalogModel {
        id: "sonnet",
        name: "Sonnet 5.5",
        description: "Most efficient for simpler tasks",
        reasoning_levels: CLAUDE_FULL_REASONING_LEVELS,
    },
    CatalogModel {
        id: "fable",
        name: "Fable 5.2",
        description: "For your toughest challenges",
        reasoning_levels: CLAUDE_FULL_REASONING_LEVELS,
    },
    CatalogModel {
        id: "haiku",
        name: "Haiku 5.5",
        description: "Fastest for quick answers",
        reasoning_levels: CLAUDE_FULL_REASONING_LEVELS,
    },
    CatalogModel {
        id: "default",
        name: "Default (recommended)",
        description: "Opus 5.5",
        reasoning_levels: CLAUDE_FULL_REASONING_LEVELS,
    },
];

pub fn claude_reasoning_levels_for_model(model_id: Option<&str>) -> &'static [&'static str] {
    let Some(raw) = model_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return CLAUDE_FULL_REASONING_LEVELS;
    };
    if let Some(model) = CLAUDE_MODELS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(raw))
    {
        return model.reasoning_levels;
    }
    let lower = raw.to_ascii_lowercase();
    if lower == "claude-haiku-4-5-20251001" || lower.starts_with("claude-haiku-4") {
        return &[];
    }
    if matches!(lower.as_str(), "claude-opus-4-6" | "claude-sonnet-4-6") {
        return CLAUDE_LEGACY_REASONING_LEVELS;
    }
    CLAUDE_FULL_REASONING_LEVELS
}

pub struct ClaudeBackend;
pub struct ClaudeAdapterBackend;

pub static CLAUDE_BACKEND: ClaudeBackend = ClaudeBackend;
pub static CLAUDE_ADAPTER_BACKEND: ClaudeAdapterBackend = ClaudeAdapterBackend;

impl BackendProvider for ClaudeBackend {
    fn preset(&self) -> BackendPreset {
        BackendPreset::Claude
    }

    fn id(&self) -> &'static str {
        CLAUDE_ID
    }

    fn display_name(&self) -> &'static str {
        "Claude ACP (claude)"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &[CLAUDE_ID, "claude-acp"]
    }

    fn default_models(&self) -> &'static [CatalogModel] {
        CLAUDE_MODELS
    }

    fn default_reasoning_levels(&self) -> &'static [&'static str] {
        CLAUDE_FULL_REASONING_LEVELS
    }

    fn reasoning_levels_for_model(&self, model_id: Option<&str>) -> &'static [&'static str] {
        claude_reasoning_levels_for_model(model_id)
    }

    fn resolve_command(&self) -> anyhow::Result<(String, Vec<String>)> {
        let claude_acp_cmd = std::env::var("CLAUDE_ACP_CMD").ok();
        let path_env = std::env::var_os("PATH");
        let home_env = std::env::var_os("HOME");
        resolve_claude_command_with_env(
            claude_acp_cmd.as_deref(),
            path_env.as_deref(),
            home_env.as_deref(),
        )
    }
}

impl BackendProvider for ClaudeAdapterBackend {
    fn preset(&self) -> BackendPreset {
        BackendPreset::ClaudeAdapter
    }

    fn id(&self) -> &'static str {
        "claude-adapter"
    }

    fn display_name(&self) -> &'static str {
        "Claude Adapter (claude-agent-acp)"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["claude-adapter", "claude-agent-acp"]
    }

    fn default_models(&self) -> &'static [CatalogModel] {
        CLAUDE_MODELS
    }

    fn default_reasoning_levels(&self) -> &'static [&'static str] {
        CLAUDE_FULL_REASONING_LEVELS
    }

    fn reasoning_levels_for_model(&self, model_id: Option<&str>) -> &'static [&'static str] {
        claude_reasoning_levels_for_model(model_id)
    }

    fn resolve_command(&self) -> anyhow::Result<(String, Vec<String>)> {
        let path_env = std::env::var_os("PATH");
        let home_env = std::env::var_os("HOME");
        resolve_claude_adapter_command_with_path(path_env.as_deref(), home_env.as_deref())
    }
}

pub(crate) fn resolve_claude_command_with_env(
    claude_acp_cmd: Option<&str>,
    path_env: Option<&OsStr>,
    home_env: Option<&OsStr>,
) -> anyhow::Result<(String, Vec<String>)> {
    if let Some(cmd) = claude_acp_cmd
        && !cmd.trim().is_empty()
    {
        return split_command_line(cmd).context("invalid CLAUDE_ACP_CMD");
    }
    resolve_claude_adapter_command_with_path(path_env, home_env)
}

pub(crate) fn resolve_claude_adapter_command_with_path(
    path_env: Option<&OsStr>,
    home_env: Option<&OsStr>,
) -> anyhow::Result<(String, Vec<String>)> {
    if let Some(found) = find_binary("claude-agent-acp", path_env, home_env) {
        Ok((found, Vec::new()))
    } else if let Some(found) = find_binary("claude-code-acp", path_env, home_env) {
        Ok((found, Vec::new()))
    } else {
        Ok((
            "npx".into(),
            vec!["-y".into(), "@agentclientprotocol/claude-agent-acp".into()],
        ))
    }
}

fn find_binary(binary: &str, path_env: Option<&OsStr>, home_env: Option<&OsStr>) -> Option<String> {
    if let Some(path_val) = path_env
        && std::env::split_paths(path_val).any(|dir| is_executable_file(&dir.join(binary)))
    {
        return Some(binary.to_string());
    }
    if let Some(home) = home_env {
        let home_path = std::path::PathBuf::from(home);
        for rel in [".bun/bin", ".local/bin", ".npm-global/bin"] {
            let candidate = home_path.join(rel).join(binary);
            if is_executable_file(&candidate) {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}
