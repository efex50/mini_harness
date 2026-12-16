use std::ffi::OsStr;
use std::path::Path;

use anyhow::Context;

use crate::backends::{BackendProvider, CatalogModel};
use crate::config::{BackendPreset, split_command_line};

mod sandbox;

#[allow(unused_imports)]
pub(crate) use sandbox::confine_codex;

macro_rules! codex_id {
    () => {
        "codex"
    };
}

pub const CODEX_ID: &str = codex_id!();
pub const CODEX_CLI_EXAMPLES: &str = concat!("`", codex_id!(), " -p`, `", codex_id!(), " exec`");

pub const CODEX_DEFAULT_MODEL: &str = "gpt-6.3-astra";
pub const CODEX_DEFAULT_EFFORT: &str = "medium";
pub const CODEX_REASONING_LEVELS: &[&str] = &[
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

const fn model(id: &'static str) -> CatalogModel {
    CatalogModel {
        id,
        name: id,
        description: "OpenAI Codex",
        reasoning_levels: CODEX_REASONING_LEVELS,
    }
}

pub const CODEX_MODELS: &[CatalogModel] = &[
    model(CODEX_DEFAULT_MODEL),
    model("gpt-6.2-sol"),
    model("gpt-6.1-terra"),
    model("gpt-6.1-sol"),
    model("gpt-6-astra"),
    model("gpt-6-sol"),
    model("gpt-6-luna"),
    model("gpt-5.6-luna"),
];

pub struct CodexBackend;

pub static CODEX_BACKEND: CodexBackend = CodexBackend;

impl BackendProvider for CodexBackend {
    fn preset(&self) -> BackendPreset {
        BackendPreset::Codex
    }

    fn id(&self) -> &'static str {
        CODEX_ID
    }

    fn display_name(&self) -> &'static str {
        "OpenAI Codex (ACP)"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &[CODEX_ID, "codex-acp"]
    }

    fn default_models(&self) -> &'static [CatalogModel] {
        CODEX_MODELS
    }

    fn default_reasoning_levels(&self) -> &'static [&'static str] {
        CODEX_REASONING_LEVELS
    }

    fn resolve_command(&self) -> anyhow::Result<(String, Vec<String>)> {
        if cfg!(test) {
            return resolve_codex_command_with_parts(None, None, None);
        }
        resolve_codex_command_with_parts(
            std::env::var("CODEX_ACP_CMD").ok().as_deref(),
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("HOME").as_deref().map(Path::new),
        )
    }
}

pub(crate) fn resolve_codex_command_with_parts(
    cmd: Option<&str>,
    path: Option<&OsStr>,
    home: Option<&Path>,
) -> anyhow::Result<(String, Vec<String>)> {
    if let Some(cmd) = cmd.filter(|s| !s.trim().is_empty()) {
        return split_command_line(cmd).context("invalid CODEX_ACP_CMD");
    }
    let binary = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .chain(home.map(|h| h.join(".local/bin")))
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("codex-acp"))
        .find(|p| super::is_executable_file(p))
        .context("codex-acp not found. Install with npm i -g @agentclientprotocol/codex-acp")?;
    Ok((binary.to_string_lossy().into_owned(), Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_round_trip() {
        for name in ["codex", "codex-acp"] {
            let preset = crate::config::parse_backend_name(name).unwrap();
            assert_eq!(preset, BackendPreset::Codex);
            assert_eq!(preset.to_string(), "codex");
            assert_eq!(
                crate::config::parse_backend_name(&preset.to_string()).unwrap(),
                preset
            );
        }
    }

    #[test]
    fn command_precedence() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let path = home.join("bin");
        let local = home.join(".local/bin/codex-acp");
        let installed = path.join("codex-acp");
        let resolve = |cmd: Option<&str>| {
            resolve_codex_command_with_parts(cmd, Some(path.as_os_str()), Some(home))
        };
        assert!(resolve(None).unwrap_err().to_string().contains("npm i -g"));
        for file in [&local, &installed] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            assert_eq!(
                resolve(Some(" ")).unwrap(),
                (file.display().to_string(), vec![])
            );
        }
        assert_eq!(
            resolve(Some("wrapper --flag")).unwrap(),
            ("wrapper".to_string(), vec!["--flag".to_string()])
        );
        assert_eq!(
            crate::config::resolve_backend_command(BackendPreset::Codex, Some("explicit")).unwrap(),
            ("explicit".to_string(), vec![])
        );
    }
}
