use std::path::{Path, PathBuf};

use anyhow::Context;

use super::is_executable_file;

use crate::backends::{BackendProvider, CatalogModel};
use crate::config::{BackendPreset, split_command_line};

/// OpenCode exposes reasoning effort as a session config option with values
/// `minimal|low|medium|high|xhigh|max|default` (see `opencode acp` `session/new`
/// `configOptions` entry `effort`, category `thought_level`).
pub const OPENCODE_REASONING_LEVELS: &[&str] = &[
    "default", "minimal", "low", "medium", "high", "xhigh", "max",
];

/// Fallback catalog for the picker when no live `configOptions` list is available.
/// Model ids use OpenCode's `provider/model` format; the live list from the agent
/// (via `session/new` configOptions) always takes precedence.
pub const OPENCODE_MODELS: &[CatalogModel] = &[
    CatalogModel {
        id: "opencode/big-pickle",
        name: "Big Pickle",
        description: "OpenCode free flagship coding model",
        reasoning_levels: OPENCODE_REASONING_LEVELS,
    },
    CatalogModel {
        id: "opencode/beam-free",
        name: "Beam Free",
        description: "OpenCode free balanced model",
        reasoning_levels: OPENCODE_REASONING_LEVELS,
    },
    CatalogModel {
        id: "opencode/deepseek-v4.1-flash-free",
        name: "DeepSeek V4.1 Flash Free",
        description: "Fast free DeepSeek model",
        reasoning_levels: OPENCODE_REASONING_LEVELS,
    },
    CatalogModel {
        id: "opencode/flint-40b-free",
        name: "Flint 40B Free",
        description: "Compact free 40B model",
        reasoning_levels: OPENCODE_REASONING_LEVELS,
    },
    CatalogModel {
        id: "opencode/mimo-v2.6-flash-free",
        name: "MiMo-V2.6-Flash Free",
        description: "Low-latency free MiMo model",
        reasoning_levels: OPENCODE_REASONING_LEVELS,
    },
    CatalogModel {
        id: "opencode/nemotron-3.5-super-vl-free",
        name: "Nemotron 3.5 Super VL Free",
        description: "Vision-language free Nemotron model",
        reasoning_levels: OPENCODE_REASONING_LEVELS,
    },
    CatalogModel {
        id: "opencode/seaglass-alpha-free",
        name: "Seaglass Alpha Free",
        description: "OpenCode free preview model",
        reasoning_levels: OPENCODE_REASONING_LEVELS,
    },
];

pub struct OpenCodeBackend;

pub static OPENCODE_BACKEND: OpenCodeBackend = OpenCodeBackend;

impl BackendProvider for OpenCodeBackend {
    fn preset(&self) -> BackendPreset {
        BackendPreset::OpenCode
    }

    fn id(&self) -> &'static str {
        "opencode"
    }

    fn display_name(&self) -> &'static str {
        "OpenCode ACP (opencode)"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["opencode", "opencode-acp"]
    }

    fn default_models(&self) -> &'static [CatalogModel] {
        OPENCODE_MODELS
    }

    fn default_reasoning_levels(&self) -> &'static [&'static str] {
        OPENCODE_REASONING_LEVELS
    }

    fn reasoning_levels_for_model(&self, model_id: Option<&str>) -> &'static [&'static str] {
        let _ = model_id;
        OPENCODE_REASONING_LEVELS
    }

    fn resolve_command(&self) -> anyhow::Result<(String, Vec<String>)> {
        let opencode_acp_cmd = std::env::var("OPENCODE_ACP_CMD").ok();
        let path_env = std::env::var_os("PATH");
        resolve_opencode_command_with_env(opencode_acp_cmd.as_deref(), path_env.as_deref())
    }
}

/// Resolves the `opencode acp` launch command.
///
/// `OPENCODE_ACP_CMD` overrides the whole command line; otherwise the `opencode`
/// binary is located on `PATH` or in a well-known home-relative install location
/// (the official installer writes to `~/.opencode/bin/opencode`), and is launched
/// with the `acp` subcommand, which starts an Agent Client Protocol stdio server.
pub(crate) fn resolve_opencode_command_with_env(
    opencode_acp_cmd: Option<&str>,
    path_env: Option<&std::ffi::OsStr>,
) -> anyhow::Result<(String, Vec<String>)> {
    if cfg!(test) {
        return resolve_opencode_command_with_parts(opencode_acp_cmd, None, None);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_opencode_command_with_parts(opencode_acp_cmd, path_env, home.as_deref())
}

/// [`resolve_opencode_command_with_env`] with an injectable home directory so tests stay
/// independent of the machine's real `$HOME` install state.
pub(crate) fn resolve_opencode_command_with_parts(
    opencode_acp_cmd: Option<&str>,
    path_env: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> anyhow::Result<(String, Vec<String>)> {
    if let Some(cmd) = opencode_acp_cmd
        && !cmd.trim().is_empty()
    {
        return split_command_line(cmd).context("invalid OPENCODE_ACP_CMD");
    }
    if find_binary("opencode", path_env) {
        return Ok(("opencode".into(), vec!["acp".into()]));
    }
    match home_install_binary(home, is_executable_file) {
        Some(path) => Ok((path.to_string_lossy().into_owned(), vec!["acp".into()])),
        None => Ok(("opencode".into(), vec!["acp".into()])),
    }
}

/// Well-known home-relative install locations for the `opencode` binary, checked when
/// it is not on `PATH`. Returns the first executable match.
fn home_install_binary(
    home: Option<&Path>,
    is_executable: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let home = home?;
    [
        ".bun/bin/opencode",
        ".opencode/bin/opencode",
        ".local/bin/opencode",
        ".opencode/bin/opencode.exe",
    ]
    .iter()
    .map(|rel| home.join(rel))
    .find(|path| is_executable(path))
}

fn find_binary(binary: &str, path_env: Option<&std::ffi::OsStr>) -> bool {
    if let Some(path_val) = path_env {
        for dir in std::env::split_paths(path_val) {
            if is_executable_file(&dir.join(binary)) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_and_env_override() {
        // No override and no opencode on PATH/home still resolves the plain command
        // (spawn-time failure surfaces a startup error, like the agy backend). Home is
        // injected as None so the test is independent of the machine's install state.
        let (prog, args) = resolve_opencode_command_with_parts(None, None, None).unwrap();
        assert_eq!(prog, "opencode");
        assert_eq!(args, vec!["acp"]);

        let (prog, args) =
            resolve_opencode_command_with_parts(Some("opencode acp --log-level none"), None, None)
                .unwrap();
        assert_eq!(prog, "opencode");
        assert_eq!(args, vec!["acp", "--log-level", "none"]);

        let (prog, args) = resolve_opencode_command_with_parts(
            Some("  /usr/local/bin/opencode acp  "),
            None,
            None,
        )
        .unwrap();
        assert_eq!(prog, "/usr/local/bin/opencode");
        assert_eq!(args, vec!["acp"]);

        // Blank override falls back to the default command.
        let (prog, args) = resolve_opencode_command_with_parts(Some("   "), None, None).unwrap();
        assert_eq!(prog, "opencode");
        assert_eq!(args, vec!["acp"]);
    }

    #[test]
    fn home_fallback_prefers_bun_then_official_then_local_install() {
        let home = Path::new("home");
        let bun = home.join(".bun/bin/opencode");
        let official = home.join(".opencode/bin/opencode");
        let local = home.join(".local/bin/opencode");

        assert_eq!(home_install_binary(Some(home), |_| true), Some(bun.clone()));
        assert_eq!(
            home_install_binary(Some(home), |path| path != bun.as_path()),
            Some(official.clone())
        );
        assert_eq!(
            home_install_binary(Some(home), |path| {
                path != bun.as_path() && path != official.as_path()
            }),
            Some(local)
        );
    }

    #[test]
    fn home_fallback_finds_opencode_installs() {
        // Empty home -> no fallback candidate.
        assert!(home_install_binary(None, is_executable_file).is_none());

        // Home without an opencode install -> no fallback candidate.
        let empty_home = tempfile::tempdir().unwrap();
        assert!(home_install_binary(Some(empty_home.path()), is_executable_file).is_none());

        // The official installer location (~/.opencode/bin/opencode) is found and
        // returned as an absolute path.
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".opencode/bin/opencode");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
        }
        let found = home_install_binary(Some(home.path()), is_executable_file)
            .expect("installer location found");
        assert_eq!(found, bin);
    }

    #[test]
    fn finds_binary_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("opencode");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
        }
        assert!(find_binary("opencode", Some(dir.path().as_os_str())));

        let empty = tempfile::tempdir().unwrap();
        assert!(!find_binary("opencode", Some(empty.path().as_os_str())));
    }

    #[test]
    fn catalog_and_reasoning_levels() {
        assert!(
            OPENCODE_MODELS
                .iter()
                .all(|m| m.id.starts_with("opencode/"))
        );
        assert_eq!(
            OPENCODE_REASONING_LEVELS,
            &[
                "default", "minimal", "low", "medium", "high", "xhigh", "max"
            ]
        );
        // Every model reports the same effort levels (live configOptions override).
        for model in OPENCODE_MODELS {
            assert_eq!(
                OPENCODE_BACKEND.reasoning_levels_for_model(Some(model.id)),
                OPENCODE_REASONING_LEVELS
            );
        }
        assert_eq!(
            OPENCODE_BACKEND.reasoning_levels_for_model(Some("maya-tailscale/glm-5.3-flash")),
            OPENCODE_REASONING_LEVELS
        );
        assert_eq!(OPENCODE_BACKEND.id(), "opencode");
        assert_eq!(OPENCODE_BACKEND.preset(), BackendPreset::OpenCode);
        assert!(OPENCODE_BACKEND.aliases().contains(&"opencode-acp"));
    }
}
