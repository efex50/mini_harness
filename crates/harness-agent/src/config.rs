#[cfg(test)]
use std::ffi::OsStr;
use std::fmt;
use std::path::PathBuf;

use anyhow::{Context, bail};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum BackendPreset {
    Agy,
    Gemini,
    Claude,
    ClaudeAdapter,
    OpenCode,
    #[value(name = "codex", alias = "codex-acp")]
    Codex,
    Custom,
}

impl fmt::Display for BackendPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Agy => "agy",
            Self::Gemini => "gemini",
            Self::Claude => "claude",
            Self::ClaudeAdapter => "claude-adapter",
            Self::OpenCode => "opencode",
            Self::Codex => "codex",
            Self::Custom => "custom",
        };
        f.write_str(s)
    }
}

pub fn parse_backend_name(s: &str) -> anyhow::Result<BackendPreset> {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("custom") {
        return Ok(BackendPreset::Custom);
    }
    if let Some(provider) = crate::backends::find_backend(trimmed) {
        return Ok(provider.preset());
    }
    let other = trimmed.to_ascii_lowercase();
    bail!(
        "unknown backend `{other}` (expected one of: agy, gemini, claude, claude-adapter, opencode, codex, custom)"
    )
}

pub use crate::permission::PermissionMode;

#[derive(Debug, Clone)]
pub struct HarnessConfig {
    pub backend: BackendPreset,
    pub custom_cmd: Option<String>,
    pub cwd: PathBuf,
    pub permission: PermissionMode,
    pub allow_agent_tools: bool,
    pub allow_outside_workspace: bool,
    pub show_thoughts: bool,
    pub disable_mcp: bool,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub resume_session: Option<String>,
    pub persist_history: bool,
    pub allowed_tools: Option<Vec<String>>,
    /// Pinned account name (`claude@<account>`); `None` lets the default account apply.
    pub account: Option<String>,
    /// Role name (`coder` | `designer` | `fast`) enabling live catalog fallback when the
    /// role's configured/default model is not advertised by the backend. `None` fails closed.
    pub role_fallback: Option<String>,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            backend: BackendPreset::Agy,
            custom_cmd: None,
            cwd: PathBuf::from("."),
            permission: PermissionMode::AutoRead,
            allow_agent_tools: false,
            allow_outside_workspace: false,
            show_thoughts: false,
            disable_mcp: false,
            model: None,
            reasoning: None,
            resume_session: None,
            persist_history: true,
            allowed_tools: None,
            account: None,
            role_fallback: None,
        }
    }
}

impl HarnessConfig {
    pub fn resolve_agent_command(&self) -> anyhow::Result<(String, Vec<String>)> {
        resolve_backend_command(self.backend, self.custom_cmd.as_deref())
    }

    pub fn with_toolset(mut self, toolset: crate::tools::Toolset) -> Self {
        self.allowed_tools = Some(toolset.harness_tools());
        self
    }

    pub fn with_allowed_tools(mut self, tools: Option<Vec<String>>) -> Self {
        self.allowed_tools = tools;
        self
    }

    pub fn canonical_allowed_tools(&self) -> Option<Vec<String>> {
        use crate::tools::{HARNESS_TOOL_NAMES, canonical_acp_tool_name};

        let list = self.allowed_tools.as_ref()?;
        let selected: Vec<_> = list
            .iter()
            .filter_map(|name| canonical_acp_tool_name(&name.trim().to_ascii_lowercase()))
            .collect();
        let canonical = HARNESS_TOOL_NAMES
            .iter()
            .copied()
            .filter(|name| selected.contains(name))
            .map(str::to_string)
            .collect();
        Some(canonical)
    }
}

pub fn resolve_backend_command(
    backend: BackendPreset,
    custom_cmd: Option<&str>,
) -> anyhow::Result<(String, Vec<String>)> {
    if let Some(cmd) = custom_cmd {
        return split_command_line(cmd).context("invalid custom command");
    }

    match crate::backends::provider_for(backend) {
        Some(provider) => provider.resolve_command(),
        None => bail!("custom backend requires a non-empty custom command"),
    }
}

#[cfg(test)]
fn resolve_backend_command_with_env(
    backend: BackendPreset,
    custom_cmd: Option<&str>,
    gemini_acp_cmd: Option<&str>,
    claude_acp_cmd: Option<&str>,
    path_env: Option<&OsStr>,
    opencode_acp_cmd: Option<&str>,
) -> anyhow::Result<(String, Vec<String>)> {
    use crate::backends::BackendProvider;

    if let Some(cmd) = custom_cmd {
        return split_command_line(cmd).context("invalid custom command");
    }

    match backend {
        BackendPreset::Custom => {
            bail!("custom backend requires a non-empty custom command")
        }
        BackendPreset::Agy => crate::backends::gemini::AGY_BACKEND.resolve_command(),
        BackendPreset::Gemini => {
            crate::backends::gemini::resolve_gemini_command_with_env(gemini_acp_cmd)
        }
        BackendPreset::Claude => {
            crate::backends::claude::resolve_claude_command_with_env(claude_acp_cmd, path_env, None)
        }
        BackendPreset::ClaudeAdapter => {
            crate::backends::claude::resolve_claude_adapter_command_with_path(path_env, None)
        }
        BackendPreset::Codex => {
            crate::backends::codex::resolve_codex_command_with_parts(None, path_env, None)
        }
        BackendPreset::OpenCode => {
            crate::backends::opencode::resolve_opencode_command_with_parts(
                opencode_acp_cmd,
                path_env,
                // Deterministic: tests must not depend on a real `~/.opencode` install.
                None,
            )
        }
    }
}

pub fn split_command_line(input: &str) -> anyhow::Result<(String, Vec<String>)> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote = Quote::None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Quote::None => match ch {
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\'' => {
                    quote = Quote::Single;
                    in_token = true;
                }
                '"' => {
                    quote = Quote::Double;
                    in_token = true;
                }
                '\\' => {
                    let Some(escaped) = chars.next() else {
                        bail!("trailing backslash escape in command line");
                    };
                    current.push(escaped);
                    in_token = true;
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
            Quote::Single => {
                if ch == '\'' {
                    quote = Quote::None;
                } else {
                    current.push(ch);
                }
            }
            Quote::Double => match ch {
                '"' => {
                    quote = Quote::None;
                }
                '\\' => {
                    let Some(next) = chars.next() else {
                        bail!("unclosed double quote in command line");
                    };
                    match next {
                        '"' | '\\' | '$' | '`' => current.push(next),
                        '\n' => {}
                        other => {
                            current.push('\\');
                            current.push(other);
                        }
                    }
                }
                _ => current.push(ch),
            },
        }
    }

    if quote != Quote::None {
        bail!("unclosed quote in command line");
    }

    if in_token {
        tokens.push(current);
    }

    if tokens.is_empty() {
        bail!("command line cannot be empty");
    }

    let program = tokens.remove(0);
    if program.is_empty() {
        bail!("command program cannot be empty");
    }

    Ok((program, tokens))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_formats() {
        assert_eq!(BackendPreset::Agy.to_string(), "agy");
        assert_eq!(BackendPreset::Gemini.to_string(), "gemini");
        assert_eq!(BackendPreset::Claude.to_string(), "claude");
        assert_eq!(BackendPreset::ClaudeAdapter.to_string(), "claude-adapter");
        assert_eq!(BackendPreset::OpenCode.to_string(), "opencode");
        assert_eq!(BackendPreset::Custom.to_string(), "custom");

        assert_eq!(PermissionMode::AutoRead.to_string(), "auto-read");
        assert_eq!(PermissionMode::Plan.to_string(), "plan");
        assert_eq!(PermissionMode::Ask.to_string(), "ask");
        assert_eq!(PermissionMode::AutoAll.to_string(), "auto-all");
    }

    #[test]
    fn parses_backend_names() {
        assert_eq!(parse_backend_name("agy").unwrap(), BackendPreset::Agy);
        assert_eq!(parse_backend_name("AGY").unwrap(), BackendPreset::Agy);
        assert_eq!(parse_backend_name("gemini").unwrap(), BackendPreset::Gemini);
        assert_eq!(
            parse_backend_name("gemini-acp").unwrap(),
            BackendPreset::Gemini
        );
        assert_eq!(parse_backend_name("claude").unwrap(), BackendPreset::Claude);
        assert_eq!(
            parse_backend_name("Claude-ACP").unwrap(),
            BackendPreset::Claude
        );
        assert_eq!(
            parse_backend_name("claude-adapter").unwrap(),
            BackendPreset::ClaudeAdapter
        );
        assert_eq!(parse_backend_name("custom").unwrap(), BackendPreset::Custom);
        assert_eq!(
            parse_backend_name("opencode").unwrap(),
            BackendPreset::OpenCode
        );
        assert_eq!(
            parse_backend_name("OpenCode-ACP").unwrap(),
            BackendPreset::OpenCode
        );
        assert!(parse_backend_name("unknown").is_err());
        assert!(
            parse_backend_name("unknown")
                .unwrap_err()
                .to_string()
                .contains("opencode")
        );
    }

    #[test]
    fn split_command_line_basic_and_quotes() {
        let (prog, args) = split_command_line("agy acp --stdio").unwrap();
        assert_eq!(prog, "agy");
        assert_eq!(args, vec!["acp", "--stdio"]);

        let (prog, args) =
            split_command_line(r#"  "my bin/agent" --flag 'hello world' "a\"b\\c" esc\ arg  "#)
                .unwrap();
        assert_eq!(prog, "my bin/agent");
        assert_eq!(args, vec!["--flag", "hello world", r#"a"b\c"#, "esc arg"]);

        let (prog, args) = split_command_line(r#"cmd "" 'x'"#).unwrap();
        assert_eq!(prog, "cmd");
        assert_eq!(args, vec!["", "x"]);
    }

    #[test]
    fn split_command_line_errors() {
        assert!(split_command_line("").is_err());
        assert!(split_command_line("   \t\n  ").is_err());
        assert!(split_command_line(r#""" hello"#).is_err());
        assert!(split_command_line(r#"cmd "unclosed"#).is_err());
        assert!(split_command_line("cmd 'unclosed").is_err());
        assert!(split_command_line(r"cmd trailing\").is_err());
        assert!(split_command_line(r#"cmd "trailing\"#).is_err());
    }

    #[test]
    fn resolve_backend_commands() {
        let (p, a) =
            resolve_backend_command_with_env(BackendPreset::Agy, None, None, None, None, None)
                .unwrap();
        assert_eq!(p, "agy");
        assert_eq!(a, vec!["acp", "--stdio"]);

        let (p, a) =
            resolve_backend_command_with_env(BackendPreset::Gemini, None, None, None, None, None)
                .unwrap();
        assert_eq!(p, "agy");
        assert_eq!(a, vec!["acp", "--stdio"]);

        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::Gemini,
            None,
            Some("gemini-cli --experimental-acp"),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, "gemini-cli");
        assert_eq!(a, vec!["--experimental-acp"]);

        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::Gemini,
            None,
            Some("  "),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, "agy");
        assert_eq!(a, vec!["acp", "--stdio"]);

        let (p, a) =
            resolve_backend_command_with_env(BackendPreset::Claude, None, None, None, None, None)
                .unwrap();
        assert_eq!(p, "npx");
        assert_eq!(a, vec!["-y", "@agentclientprotocol/claude-agent-acp"]);

        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::Claude,
            None,
            None,
            Some("custom-claude --acp --stdio"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, "custom-claude");
        assert_eq!(a, vec!["--acp", "--stdio"]);

        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::Claude,
            None,
            None,
            Some("   "),
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, "npx");
        assert_eq!(a, vec!["-y", "@agentclientprotocol/claude-agent-acp"]);

        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::Custom,
            Some("my-acp --stdio"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, "my-acp");
        assert_eq!(a, vec!["--stdio"]);

        assert!(
            resolve_backend_command_with_env(BackendPreset::Custom, None, None, None, None, None)
                .is_err()
        );

        let (p, a) =
            resolve_backend_command_with_env(BackendPreset::OpenCode, None, None, None, None, None)
                .unwrap();
        assert_eq!(p, "opencode");
        assert_eq!(a, vec!["acp"]);

        // Custom command overrides preset.
        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::OpenCode,
            Some("opencode acp --log-level none"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, "opencode");
        assert_eq!(a, vec!["acp", "--log-level", "none"]);

        // Custom command overrides preset.
        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::Agy,
            Some("override-bin --flag"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, "override-bin");
        assert_eq!(a, vec!["--flag"]);
    }

    #[test]
    fn resolve_claude_adapter_from_path() {
        let dir = tempfile::tempdir().unwrap();
        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::ClaudeAdapter,
            None,
            None,
            None,
            Some(dir.path().as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(p, "npx");
        assert_eq!(a, vec!["-y", "@agentclientprotocol/claude-agent-acp"]);

        let bin = dir.path().join("claude-agent-acp");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
        }

        let (p, a) = resolve_backend_command_with_env(
            BackendPreset::ClaudeAdapter,
            None,
            None,
            None,
            Some(dir.path().as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(p, "claude-agent-acp");
        assert!(a.is_empty());
    }

    #[test]
    fn allowed_tools_helpers_canonicalize_and_preserve_empty() {
        let default_cfg = HarnessConfig::default();
        assert_eq!(default_cfg.allowed_tools, None);
        assert_eq!(default_cfg.canonical_allowed_tools(), None);

        let ro_cfg = HarnessConfig::default().with_toolset(crate::tools::Toolset::ReadOnly);
        assert_eq!(
            ro_cfg.canonical_allowed_tools(),
            Some(vec!["ls".into(), "read".into(), "search".into()])
        );

        let custom = HarnessConfig::default().with_allowed_tools(Some(vec![
            " FLEET ".into(),
            " SHELL ".into(),
            "unknown_tool".into(),
            " SUBAGENT ".into(),
            crate::tools::INBOX_TOOL.into(),
            " READ ".into(),
            "read".into(),
        ]));
        assert_eq!(
            custom.canonical_allowed_tools(),
            Some(vec![
                "read".into(),
                "shell".into(),
                "subagent".into(),
                "fleet".into()
            ])
        );

        let empty = HarnessConfig::default().with_allowed_tools(Some(Vec::new()));
        assert_eq!(empty.canonical_allowed_tools(), Some(Vec::new()));
    }
}
