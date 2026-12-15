use std::fmt;
use std::sync::OnceLock;

use anyhow::bail;

use super::workspace::{
    CORE_WORKSPACE_TOOLS, canonical_workspace_tool_name, workspace_tool_group,
    workspace_with_defaults,
};

/// Escalation tool, offered only when a decider exists. Not part of [`HARNESS_TOOL_NAMES`].
pub const SCOPE_REQUEST_TOOL: &str = "scope_request";
/// Design-loop panelist verdict tool. Not part of [`HARNESS_TOOL_NAMES`].
pub const DESIGN_REVIEW_TOOL: &str = "design_review";
/// Design-loop chair edit tool. Not part of [`HARNESS_TOOL_NAMES`].
pub const DESIGN_EDIT_TOOL: &str = "design_edit";
/// Skill read tool. Not part of [`HARNESS_TOOL_NAMES`].
pub const SKILL_READ_TOOL: &str = "skill_read";

const ADMIN_TOOL_NAMES: &[&str] = &["admin_tokens", "admin_connections"];
const SUBAGENT_TOOL_NAME: &str = "subagent";
const FLEET_TOOL_NAME: &str = "fleet";
pub(super) const RESERVED_WORKSPACE_NAMES: &[&str] = &[SUBAGENT_TOOL_NAME, FLEET_TOOL_NAME];

/// Logical grouping of built-in harness and admin tools.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum ToolGroup {
    WorkspaceRead,
    WorkspaceWrite,
    Exec,
    Subagent,
    Fleet,
    Admin,
    DesignReview,
    DesignEdit,
    /// Opt-in only: never part of a [`Toolset`] preset (explicit `@telegram` spec).
    Telegram,
}

impl ToolGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceRead => "workspace-read",
            Self::WorkspaceWrite => "workspace-write",
            Self::Exec => "exec",
            Self::Subagent => SUBAGENT_TOOL_NAME,
            Self::Fleet => FLEET_TOOL_NAME,
            Self::Admin => "admin",
            Self::DesignReview => "design-review",
            Self::DesignEdit => "design-edit",
            Self::Telegram => "telegram",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "workspace-read" | "fs-read" => Some(Self::WorkspaceRead),
            "workspace-write" | "fs-write" => Some(Self::WorkspaceWrite),
            "exec" => Some(Self::Exec),
            SUBAGENT_TOOL_NAME => Some(Self::Subagent),
            FLEET_TOOL_NAME => Some(Self::Fleet),
            "admin" => Some(Self::Admin),
            "telegram" => Some(Self::Telegram),
            _ => None,
        }
    }

    pub fn tools(self) -> &'static [&'static str] {
        match self {
            Self::WorkspaceRead => workspace_group_tools(self, &WORKSPACE_READ_TOOLS),
            Self::WorkspaceWrite => workspace_group_tools(self, &WORKSPACE_WRITE_TOOLS),
            Self::Exec => workspace_group_tools(self, &EXEC_TOOLS),
            Self::Subagent => &[SUBAGENT_TOOL_NAME],
            Self::Fleet => &[FLEET_TOOL_NAME],
            Self::Admin => ADMIN_TOOL_NAMES,
            Self::DesignReview => &[DESIGN_REVIEW_TOOL],
            Self::DesignEdit => &[DESIGN_EDIT_TOOL],
            Self::Telegram => &["telegram"],
        }
    }
}

/// Historical harness names for toolset parsing and diagnostics, in canonical order.
pub const HARNESS_TOOL_NAMES: &[&str] = &workspace_with_defaults::<
    { CORE_WORKSPACE_TOOLS.len() + RESERVED_WORKSPACE_NAMES.len() },
>(RESERVED_WORKSPACE_NAMES);

static WORKSPACE_READ_TOOLS: OnceLock<Vec<&'static str>> = OnceLock::new();
static WORKSPACE_WRITE_TOOLS: OnceLock<Vec<&'static str>> = OnceLock::new();
static EXEC_TOOLS: OnceLock<Vec<&'static str>> = OnceLock::new();

fn workspace_group_tools(
    group: ToolGroup,
    cache: &'static OnceLock<Vec<&'static str>>,
) -> &'static [&'static str] {
    cache.get_or_init(|| {
        CORE_WORKSPACE_TOOLS
            .iter()
            .copied()
            .filter(|name| workspace_tool_group(name) == Some(group))
            .collect()
    })
}

impl fmt::Display for ToolGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Named per-agent toolset presets built from [`ToolGroup`]s.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Toolset {
    Worker,
    Admin,
    Cli,
    Interactive,
    ReadOnly,
    All,
    /// Panelist sessions: [`Toolset::ReadOnly`] plus `design_review`. Harness-assigned only.
    #[value(skip)]
    DesignReview,
    /// Chair sessions: [`Toolset::ReadOnly`] plus `design_edit`. Harness-assigned only.
    #[value(skip)]
    DesignEdit,
}

impl Toolset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Admin => "admin",
            Self::Cli => "cli",
            Self::Interactive => "interactive",
            Self::ReadOnly => "read-only",
            Self::All => "all",
            Self::DesignReview => "design-review",
            Self::DesignEdit => "design-edit",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "worker" | "worker-agent" => Some(Self::Worker),
            "admin" | "admin-agent" => Some(Self::Admin),
            "cli" | "cli-agent" => Some(Self::Cli),
            "interactive" | "user" | "ui" => Some(Self::Interactive),
            "read-only" | "readonly" => Some(Self::ReadOnly),
            "all" => Some(Self::All),
            "design-review" => Some(Self::DesignReview),
            "design-edit" => Some(Self::DesignEdit),
            _ => None,
        }
    }

    pub fn groups(self) -> &'static [ToolGroup] {
        match self {
            Self::Worker => &[
                ToolGroup::WorkspaceRead,
                ToolGroup::WorkspaceWrite,
                ToolGroup::Exec,
                ToolGroup::Subagent,
            ],
            Self::Admin => &[ToolGroup::Admin, ToolGroup::Fleet],
            Self::Cli => &[
                ToolGroup::WorkspaceRead,
                ToolGroup::WorkspaceWrite,
                ToolGroup::Exec,
                ToolGroup::Subagent,
            ],
            Self::Interactive => &[
                ToolGroup::WorkspaceRead,
                ToolGroup::WorkspaceWrite,
                ToolGroup::Exec,
                ToolGroup::Subagent,
                ToolGroup::Fleet,
            ],
            Self::ReadOnly => &[ToolGroup::WorkspaceRead],
            Self::DesignReview => &[ToolGroup::WorkspaceRead, ToolGroup::DesignReview],
            Self::DesignEdit => &[ToolGroup::WorkspaceRead, ToolGroup::DesignEdit],
            Self::All => &[
                ToolGroup::WorkspaceRead,
                ToolGroup::WorkspaceWrite,
                ToolGroup::Exec,
                ToolGroup::Subagent,
                ToolGroup::Fleet,
            ],
        }
    }

    /// Deduplicated tool names in group order.
    pub fn tool_names(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for group in self.groups() {
            for &tool in group.tools() {
                if !out.contains(&tool) {
                    out.push(tool);
                }
            }
        }
        out
    }

    /// The design-loop tool this toolset adds, which [`Toolset::harness_tools`] omits.
    pub fn design_tool(self) -> Option<&'static str> {
        match self {
            Self::DesignReview => Some(DESIGN_REVIEW_TOOL),
            Self::DesignEdit => Some(DESIGN_EDIT_TOOL),
            _ => None,
        }
    }

    /// Subset of tools present in [`HARNESS_TOOL_NAMES`], in [`HARNESS_TOOL_NAMES`] order.
    pub fn harness_tools(self) -> Vec<String> {
        let names = self.tool_names();
        HARNESS_TOOL_NAMES
            .iter()
            .copied()
            .filter(|t| names.contains(t))
            .map(str::to_string)
            .collect()
    }
}

impl fmt::Display for Toolset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validates and canonicalizes a list of harness tool names into [`HARNESS_TOOL_NAMES`] order.
///
/// Trims and lowercases each entry, rejects unknown tool names, and deduplicates.
/// An empty input slice returns `Ok(Vec::new())`.
pub fn canonicalize_harness_tools(names: &[String]) -> anyhow::Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut selected = Vec::new();
    for raw in names {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        let canonical = canonical_workspace_tool_name(&lower).or_else(|| {
            HARNESS_TOOL_NAMES
                .iter()
                .copied()
                .find(|&name| name == lower)
        });
        let Some(canonical) = canonical else {
            bail!(
                "unknown harness tool `{}`; valid tools: {}",
                raw.trim(),
                HARNESS_TOOL_NAMES.join(", ")
            );
        };
        if !selected.contains(&canonical) {
            selected.push(canonical);
        }
    }
    Ok(HARNESS_TOOL_NAMES
        .iter()
        .copied()
        .filter(|t| selected.contains(t))
        .map(str::to_string)
        .collect())
}

fn push_unique(out: &mut Vec<String>, item: &str) {
    if !out.iter().any(|existing| existing == item) {
        out.push(item.to_string());
    }
}

fn push_group(out: &mut Vec<String>, group: ToolGroup) {
    for &tool in group.tools() {
        push_unique(out, tool);
    }
}

fn is_known_tool(name: &str) -> bool {
    HARNESS_TOOL_NAMES.contains(&name) || ADMIN_TOOL_NAMES.contains(&name)
}

/// Parses a comma-separated tool specification into deduplicated tool names in deterministic order.
///
/// Each token may be:
/// - a [`Toolset`] name (or alias),
/// - a [`ToolGroup`] name (or alias, or `"workspace"` / `"fs"` expanding to read + write),
/// - or a known tool name (`HARNESS_TOOL_NAMES` or `admin_tokens` / `admin_connections`).
///
/// Tokens prefixed with `@` resolve group / toolset names (with `@admin` resolving to [`ToolGroup::Admin`]).
pub fn parse_tool_spec(spec: &str) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut any_token = false;

    for raw in spec.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        any_token = true;
        let lower = token.to_ascii_lowercase();

        if let Some(group_tok) = lower.strip_prefix('@') {
            if let Some(group) = ToolGroup::parse(group_tok) {
                push_group(&mut out, group);
            } else if matches!(group_tok, "workspace" | "fs") {
                push_group(&mut out, ToolGroup::WorkspaceRead);
                push_group(&mut out, ToolGroup::WorkspaceWrite);
            } else if let Some(toolset) = Toolset::parse(group_tok) {
                for name in toolset.tool_names() {
                    push_unique(&mut out, name);
                }
            } else {
                bail!("unknown tool group or toolset `{token}`");
            }
            continue;
        }

        if let Some(toolset) = Toolset::parse(&lower) {
            for name in toolset.tool_names() {
                push_unique(&mut out, name);
            }
        } else if let Some(group) = ToolGroup::parse(&lower) {
            push_group(&mut out, group);
        } else if matches!(lower.as_str(), "workspace" | "fs") {
            push_group(&mut out, ToolGroup::WorkspaceRead);
            push_group(&mut out, ToolGroup::WorkspaceWrite);
        } else if let Some(name) = canonical_workspace_tool_name(&lower) {
            push_unique(&mut out, name);
        } else if is_known_tool(&lower) {
            push_unique(&mut out, &lower);
        } else {
            bail!("unknown tool, group, or toolset `{token}`");
        }
    }

    if !any_token {
        bail!("tool spec cannot be empty");
    }

    Ok(out)
}

/// Parses a comma-separated tool specification and validates all resulting tools are in [`HARNESS_TOOL_NAMES`],
/// returning them in canonical [`HARNESS_TOOL_NAMES`] order.
pub fn parse_harness_tool_spec(spec: &str) -> anyhow::Result<Vec<String>> {
    let parsed = parse_tool_spec(spec)?;
    canonicalize_harness_tools(&parsed)
}

/// Retains items in `base` that exist in `allowed`, preserving `base` order.
pub fn intersect_tools(base: &[String], allowed: &[String]) -> Vec<String> {
    base.iter()
        .filter(|tool| allowed.iter().any(|a| a == *tool))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_group_parse_and_tools() {
        assert_eq!(
            ToolGroup::parse("workspace-read"),
            Some(ToolGroup::WorkspaceRead)
        );
        assert_eq!(
            ToolGroup::parse(" FS-READ "),
            Some(ToolGroup::WorkspaceRead)
        );
        assert_eq!(
            ToolGroup::parse("workspace-write"),
            Some(ToolGroup::WorkspaceWrite)
        );
        assert_eq!(
            ToolGroup::parse("fs-write"),
            Some(ToolGroup::WorkspaceWrite)
        );
        assert_eq!(ToolGroup::parse("exec"), Some(ToolGroup::Exec));
        assert_eq!(ToolGroup::parse("subagent"), Some(ToolGroup::Subagent));
        assert_eq!(ToolGroup::parse("fleet"), Some(ToolGroup::Fleet));
        assert_eq!(ToolGroup::parse("admin"), Some(ToolGroup::Admin));
        assert_eq!(ToolGroup::parse("unknown"), None);

        assert_eq!(ToolGroup::WorkspaceRead.tools(), &["ls", "read", "search"]);
        assert_eq!(ToolGroup::WorkspaceWrite.tools(), &["edit"]);
        assert_eq!(ToolGroup::Exec.tools(), &["shell"]);
        assert_eq!(ToolGroup::Subagent.tools(), &["subagent"]);
        assert_eq!(ToolGroup::Fleet.tools(), &["fleet"]);
        assert_eq!(
            ToolGroup::Admin.tools(),
            &["admin_tokens", "admin_connections"]
        );

        assert_eq!(ToolGroup::WorkspaceRead.as_str(), "workspace-read");
        assert_eq!(ToolGroup::WorkspaceWrite.as_str(), "workspace-write");
        assert_eq!(ToolGroup::Exec.as_str(), "exec");
        assert_eq!(ToolGroup::Subagent.as_str(), "subagent");
        assert_eq!(ToolGroup::Fleet.as_str(), "fleet");
        assert_eq!(ToolGroup::Admin.as_str(), "admin");
    }

    #[test]
    fn toolset_parse_display_and_tools() {
        assert_eq!(Toolset::parse("worker"), Some(Toolset::Worker));
        assert_eq!(Toolset::parse("worker-agent"), Some(Toolset::Worker));
        assert_eq!(Toolset::parse("admin"), Some(Toolset::Admin));
        assert_eq!(Toolset::parse("admin-agent"), Some(Toolset::Admin));
        assert_eq!(Toolset::parse("cli"), Some(Toolset::Cli));
        assert_eq!(Toolset::parse("cli-agent"), Some(Toolset::Cli));
        assert_eq!(Toolset::parse("interactive"), Some(Toolset::Interactive));
        assert_eq!(Toolset::parse("user"), Some(Toolset::Interactive));
        assert_eq!(Toolset::parse("ui"), Some(Toolset::Interactive));
        assert_eq!(Toolset::parse("read-only"), Some(Toolset::ReadOnly));
        assert_eq!(Toolset::parse("readonly"), Some(Toolset::ReadOnly));
        assert_eq!(Toolset::parse("all"), Some(Toolset::All));
        assert_eq!(Toolset::parse("nope"), None);

        assert_eq!(Toolset::ReadOnly.to_string(), "read-only");
        assert_eq!(Toolset::Interactive.to_string(), "interactive");

        assert_eq!(
            Toolset::Worker.tool_names(),
            vec!["ls", "read", "search", "edit", "shell", "subagent"]
        );
        assert_eq!(
            Toolset::Worker.harness_tools(),
            vec!["ls", "read", "edit", "shell", "search", "subagent"]
        );
        assert_eq!(
            Toolset::Admin.tool_names(),
            vec!["admin_tokens", "admin_connections", "fleet"]
        );
        assert_eq!(Toolset::Admin.harness_tools(), vec!["fleet"]);
        assert_eq!(
            Toolset::Interactive.harness_tools(),
            vec!["ls", "read", "edit", "shell", "search", "subagent", "fleet"]
        );
        assert_eq!(
            Toolset::ReadOnly.harness_tools(),
            vec!["ls", "read", "search"]
        );
        assert_eq!(
            Toolset::All.harness_tools(),
            Toolset::Interactive.harness_tools()
        );
    }

    #[test]
    fn canonicalize_harness_tools_orders_dedups_and_validates() {
        assert_eq!(
            canonicalize_harness_tools(&[]).unwrap(),
            Vec::<String>::new()
        );

        let out = canonicalize_harness_tools(&[
            " SHELL ".into(),
            "read".into(),
            "ls".into(),
            "Read".into(),
        ])
        .unwrap();
        assert_eq!(out, vec!["ls", "read", "shell"]);

        let err = canonicalize_harness_tools(&["read".into(), "admin_tokens".into()])
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "unknown harness tool `admin_tokens`; valid tools: ls, read, edit, shell, search, subagent, fleet"
        );
    }

    #[test]
    fn parse_tool_spec_expands_groups_toolsets_and_tools() {
        assert_eq!(
            parse_tool_spec("@workspace-read, edit").unwrap(),
            vec!["ls", "read", "search", "edit"]
        );
        assert_eq!(
            parse_tool_spec("@fs, exec, @fs-read").unwrap(),
            vec!["ls", "read", "search", "edit", "shell"]
        );
        assert_eq!(
            parse_tool_spec("workspace").unwrap(),
            vec!["ls", "read", "search", "edit"]
        );
        assert_eq!(
            parse_tool_spec("@admin").unwrap(),
            vec!["admin_tokens", "admin_connections"]
        );
        assert_eq!(
            parse_tool_spec("admin").unwrap(),
            vec!["admin_tokens", "admin_connections", "fleet"]
        );
        assert_eq!(
            parse_tool_spec("read-only, subagent, ls").unwrap(),
            vec!["ls", "read", "search", "subagent"]
        );
        assert_eq!(
            parse_tool_spec("admin_tokens, read").unwrap(),
            vec!["admin_tokens", "read"]
        );

        assert!(parse_tool_spec("").is_err());
        assert!(parse_tool_spec("   ,  ").is_err());
        assert!(parse_tool_spec("@read").is_err());
        assert!(parse_tool_spec("nonexistent").is_err());
    }

    #[test]
    fn parse_harness_tool_spec_canonicalizes_and_rejects_admin_tools() {
        assert_eq!(
            parse_harness_tool_spec("exec, @workspace-read").unwrap(),
            vec!["ls", "read", "shell", "search"]
        );
        assert_eq!(
            parse_harness_tool_spec("cli").unwrap(),
            vec!["ls", "read", "edit", "shell", "search", "subagent"]
        );
        assert!(parse_harness_tool_spec("@admin").is_err());
        assert!(parse_harness_tool_spec("admin_connections").is_err());
        assert!(parse_harness_tool_spec("").is_err());
    }

    #[test]
    fn intersect_tools_preserves_base_order() {
        let base = vec![
            "ls".to_string(),
            "read".to_string(),
            "edit".to_string(),
            "shell".to_string(),
        ];
        let allowed = vec!["shell".to_string(), "read".to_string(), "fleet".to_string()];
        assert_eq!(intersect_tools(&base, &allowed), vec!["read", "shell"]);
        assert_eq!(intersect_tools(&base, &[]), Vec::<String>::new());
    }
}
