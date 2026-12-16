//! Concise, high-signal CLI reference tailored for AI agents invoking `mini_harness`.

use std::fmt::Write as _;
use std::sync::OnceLock;

use clap::ValueEnum as _;
use harness_core::tools::{
    CORE_WORKSPACE_TOOLS, ToolGroup, Toolset, WorkspaceSurface, workspace_tool_descriptor,
    workspace_tool_names,
};
use mini_harness::backends::selection::agent_help_ids;
use mini_harness::backends::{account_family, auto_backends, preset_id, provider_for};
use mini_harness::config::BackendPreset;
use mini_harness::settings::{CONFIGURABLE_ROLE_CANDIDATES, SUBAGENT_ROLES, default_role_model};
use mini_harness::tools::roles::ROLE_CUSTOM;
use mini_harness::tools::{EXTRA_TOOL_NAMES, HARNESS_TOOL_NAMES, INBOX_TOOL, SubagentAction};

/// Returns `true` if `args` (including `argv[0]`) requests the agent help guide.
///
/// Recognized forms:
/// - `mini_harness -h agent` / `mini_harness -h agents`
/// - `mini_harness --help agent` / `mini_harness --help agents`
/// - `mini_harness help agent` / `mini_harness help agents`
/// - `mini_harness --help-agent`
pub fn is_agent_help_request(args: &[String]) -> bool {
    let rest = args.get(1..).unwrap_or(&[]);
    match rest {
        [flag] => flag == "--help-agent",
        [first, second] => {
            matches!(first.as_str(), "-h" | "--help" | "help")
                && matches!(second.to_ascii_lowercase().as_str(), "agent" | "agents")
        }
        _ => false,
    }
}

/// Prints the agent guide to stdout if requested and returns `true`.
pub fn maybe_print_agent_help(args: &[String]) -> bool {
    if is_agent_help_request(args) {
        print!("{}", agent_help());
        true
    } else {
        false
    }
}

struct AgentHelpInputs<'a> {
    cli_roles: &'a [&'a str],
    configurable_roles: &'a [&'a str],
    mcp_tools: &'a [&'a str],
    default_agent_tools: &'a [&'a str],
    extra_tools: &'a [&'a str],
    inbox_tool: &'a str,
    toolsets: &'a [&'a str],
    cli_tools: &'a [&'a str],
    read_only_tools: &'a [&'a str],
    subagent_tool: &'a str,
}

fn render_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for &(key, val) in vars {
        let needle = format!("{{{key}}}");
        debug_assert!(out.contains(&needle), "unused template var: {key}");
        out = out.replace(&needle, val);
    }
    debug_assert!(
        !out.contains('{') && !out.contains('}'),
        "unrendered template placeholder in agent help"
    );
    out
}

fn default_cli_roles() -> Vec<&'static str> {
    SUBAGENT_ROLES
        .iter()
        .copied()
        .filter(|&role| role != ROLE_CUSTOM)
        .collect()
}

fn default_agent_tools() -> Vec<&'static str> {
    HARNESS_TOOL_NAMES
        .iter()
        .copied()
        .filter(|name| !CORE_WORKSPACE_TOOLS.contains(name))
        .collect()
}

fn default_toolsets() -> Vec<&'static str> {
    Toolset::value_variants()
        .iter()
        .map(|toolset| toolset.as_str())
        .collect()
}

fn codex_role_defaults(backend: &str) -> String {
    let target = |role| {
        let defaults = default_role_model(role, backend).expect("Codex role default");
        match defaults.reasoning {
            Some(level) => format!("{} ({level})", defaults.model),
            None => defaults.model,
        }
    };
    let coder = target("coder");
    let designer = target("designer");
    let advisor = target("advisor");
    let design_roles = if designer == advisor {
        format!("designer/advisor={designer}")
    } else {
        format!("designer={designer}, advisor={advisor}")
    };
    let fast = target("fast");
    let research = target("research");
    format!("coder={coder}, {design_roles},\n  fast={fast}, research={research}")
}

fn format_agent_help_with(inputs: &AgentHelpInputs<'_>) -> String {
    let cli_roles = inputs.cli_roles.join("|");
    let backend_ids = agent_help_ids().join("|");
    let codex_backend = preset_id(BackendPreset::Codex);
    let codex_levels = provider_for(BackendPreset::Codex)
        .expect("Codex provider")
        .default_reasoning_levels()
        .join(", ");
    let codex_defaults = codex_role_defaults(codex_backend);
    let codex_family = account_family(BackendPreset::Codex)
        .expect("Codex account family")
        .label();
    let mut help = render_template(
        AGENT_HELP_INTRO,
        &[
            ("cli_roles", &cli_roles),
            ("backend_ids", &backend_ids),
            ("codex_backend", codex_backend),
            ("codex_levels", &codex_levels),
            ("codex_defaults", &codex_defaults),
            ("subagent_tool", inputs.subagent_tool),
        ],
    );
    for action in SubagentAction::ALL {
        writeln!(
            help,
            "  - action=\"{}\"  {}",
            action.as_str(),
            action.description()
        )
        .unwrap();
    }
    let default_mcp_tools = inputs
        .mcp_tools
        .iter()
        .chain(inputs.default_agent_tools.iter())
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    let extra_tools = inputs.extra_tools.join(", ");
    let toolsets = inputs.toolsets.join("|");
    let cli_tools = inputs.cli_tools.join("|");
    let read_only_tools = inputs.read_only_tools.join(",");
    let configurable_role_candidates = inputs
        .configurable_roles
        .iter()
        .map(|role| format!("`{role}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut families = Vec::new();
    for family in auto_backends()
        .into_iter()
        .filter_map(|provider| account_family(provider.preset()))
    {
        if !families.contains(&family) {
            families.push(family);
        }
    }
    let provider_families = families
        .into_iter()
        .map(|family| {
            let label = family.label();
            if label == codex_family {
                format!("{label} (serves the {codex_backend} backend)")
            } else {
                label.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    help.push_str(&render_template(
        AGENT_HELP_REST,
        &[
            ("default_mcp_tools", &default_mcp_tools),
            ("extra_tools", &extra_tools),
            ("inbox_tool", inputs.inbox_tool),
            ("toolsets", &toolsets),
            ("read_only_tools", &read_only_tools),
            ("workspace_cli_tools", &cli_tools),
            ("provider_families", &provider_families),
            ("codex_family", codex_family),
            ("subagent_tool", inputs.subagent_tool),
            (
                "configurable_role_candidates",
                &configurable_role_candidates,
            ),
        ],
    ));
    help
}

fn format_agent_help(mcp_tools: &[&str], cli_tools: &[&str], read_only_tools: &[&str]) -> String {
    let cli_roles = default_cli_roles();
    let default_agent_tools = default_agent_tools();
    let toolsets = default_toolsets();
    format_agent_help_with(&AgentHelpInputs {
        cli_roles: &cli_roles,
        configurable_roles: CONFIGURABLE_ROLE_CANDIDATES,
        mcp_tools,
        default_agent_tools: &default_agent_tools,
        extra_tools: EXTRA_TOOL_NAMES,
        inbox_tool: INBOX_TOOL,
        toolsets: &toolsets,
        cli_tools,
        read_only_tools,
        subagent_tool: ToolGroup::Subagent.as_str(),
    })
}

fn render_agent_help() -> String {
    let mcp_tools: Vec<&str> = workspace_tool_names(WorkspaceSurface::LocalMcp).collect();
    let cli_tools: Vec<&str> = workspace_tool_names(WorkspaceSurface::Cli).collect();
    let read_only_tools: Vec<&str> = Toolset::ReadOnly
        .tool_names()
        .into_iter()
        .filter(|name| {
            workspace_tool_descriptor(name)
                .is_none_or(|entry| entry.supports(WorkspaceSurface::LocalMcp))
        })
        .collect();
    format_agent_help(&mcp_tools, &cli_tools, &read_only_tools)
}

fn agent_help() -> &'static str {
    static HELP: OnceLock<String> = OnceLock::new();
    HELP.get_or_init(render_agent_help).as_str()
}

const AGENT_HELP_INTRO: &str = r#"mini_harness — AI Agent Usage Guide
===================================

1. ONE-SHOT AUTOMATION (non-interactive)
----------------------------------------
Run a single autonomous task and exit:
  mini_harness --role coder --cwd /path/to/repo --permission auto-all \
    --output-filter clean --no-history -p "Your task prompt"
  mini_harness --backend claude --model sonnet --cwd /path/to/repo \
    --permission auto-all --output-filter clean --no-history \
    -p "Your task prompt"

Key flags:
  --role <{cli_roles}>
                                Resolve backend/model/reasoning from role defaults & settings
  --backend <{backend_ids}>
  --model <name>                Model override (or backend/model in advise)
  --reasoning <level>           Reasoning effort (alias: --effort)
                                Codex: {codex_levels}
  --account <name>              Select existing provider account (select-only)
  --permission <mode>           auto-read (default) | plan | ask | auto-all
  --output-filter <mode>        raw | clean (text+errors) | final (last answer only)
                                Shortcuts: --quiet-tools (=clean), --final-only (=final)
  --no-history                  Do not persist this run to session history
  -c / -r <id>                  Continue latest or resume specific session
  --allow-outside-workspace     Needed if shell commands must access paths outside --cwd
                                (e.g. ~/.cargo, ~/.rustup). Without it, bwrap hides $HOME.
  --dangerously-skip-permissions
                                HUMAN-ONLY (interactive/one-shot and `ui` only): sets
                                permission=auto-all, allow-outside-workspace, net=on, podman=on.
                                Refused in subagents (MINI_HARNESS_SUBAGENT_DEPTH > 0) and daemon
                                subcommands (`serve`, `worker`, `account`, `update`, etc.);
                                accounts hard-deny and secret redaction remain enforced.

  Codex backend defaults: {codex_defaults}. ChatGPT accounts serve {codex_backend}.

2. SUBAGENT ORCHESTRATION (`{subagent_tool}` MCP tool)
-----------------------------------------------
Inside a harness session (default MCP enabled), use the `{subagent_tool}` MCP tool to delegate tasks.
"#;

const AGENT_HELP_REST: &str = r#"

Tips:
  - For a new run, pass a prompt and select a role. You can also pass backend, model, cwd,
    and scope_grants.
  - Send a message with job_id and prompt. Queue is the default delivery mode. Steer delivers
    on the next tool result. Interrupt cancels the current turn and continues in the same session,
    or queues the message if the job is idle.
  - Assign disjoint file sets when spawning parallel subagents to avoid edit conflicts.
  - Pass account_policy="spread" to use other accounts' quota (default "auto" inherits the
    parent account while 5h and 7d quota remain >= 25%), or account="<name>" to pin an account.
  - Check configured roles & per-process session caps: `mini_harness settings`
  - Multiple subagents on the same backend share pooled ACP processes up to `session_cap`.

3. BUILT-IN HARNESS TOOLS & TOOLSETS
------------------------------------
MCP tools exposed to the agent by default:
  {default_mcp_tools} (+ {extra_tools})
  Optional per-session {inbox_tool} tool: {inbox_tool}(action="peek"|"read") inspects or drains queued/steer messages.

Restrict capabilities per run:
  --toolset <{toolsets}>
  --tools <spec>       Comma-separated tools/groups/toolsets (e.g. "{read_only_tools}")
  --no-mcp             Disable harness MCP server completely
  --allow-agent-tools  Also allow the backend's own native tools alongside harness MCP

Direct deterministic tool execution (no LLM turn):
  mini_harness tool <{workspace_cli_tools}|{subagent_tool}> [args...]

4. SPECIALIZED SUBCOMMANDS FOR AGENTS
-------------------------------------
  advise   One-shot consultation (tool-less by default; reads piped stdin):
           mini_harness advise --role designer "Review this architecture"
           cat plan.md | mini_harness advise --model claude/opus --fallback agy/claude-opus-5-5
           mini_harness advise --read-only "Audit crates/server/src/admin/auth.rs"

  connect  Run a remote ACP session (tools run on the client; the agent runs on the server
           under the server's isolated accounts via `cache_robin` routing):
           mini_harness connect <host> --tls --tls-ca server.crt --token mht_... \
             --role coder [--account NAME] --cwd ~/proj -p "..."
           `--account` only selects an existing server account (accounts stay human-only mutable).

  design   Multi-model architectural review loop (`design_loop`):
           mini_harness design --help

  docs check  Validate documentation freshness (`--root <path>`, `--strict`):
           mini_harness docs check

  fleet    Control remote worker nodes (requires server + ctl token):
           mini_harness fleet -s HOST:7878 --tls --tls-ca cert.pem list
           mini_harness fleet -s HOST:7878 exec tag:linux -- uname -a
           mini_harness fleet -s HOST:7878 prompt <worker> -p "Run tests"

  main     Attach to a server's Main Agent REPL:
           MINI_HARNESS_MAIN_TOKEN=... mini_harness main HOST:7878 --tls --tls-ca cert.pem

  settings View or configure defaults (roles, compact-model, advisor, session caps):
           mini_harness settings

  role     Inspect ordered role candidate lists ({configurable_role_candidates}) and
           their active source (`<config>/server/main_agent/role_candidates.json` ->
           `settings.json` -> defaults):
           mini_harness role                    # live ranking: tier, cache_robin score, health
           mini_harness role coder list         # read-only list for one role
           Mutations (`add`, `remove`, `move`, `clear`, `migrate`) are HUMAN-ONLY (refused
           inside subagents; `role_candidates.json` is write-protected by WorkspaceGuard).

  update   Self-update is HUMAN-ONLY: `update source|binary|rollback` refuse inside subagents
           and agents must not run them. `mini_harness update status` and `mini_harness version
           [--json]` are read-only. An agent that needs a new build must request it through the
           MainAgent `update_request` tool, which still requires human approval.

5. ENVIRONMENT & PERFORMANCE TIPS
---------------------------------
  CLAUDE_ACP_CMD               Path to pre-installed `claude-agent-acp` binary for instant
                               startup and to avoid parallel `npx` ETXTBSY races.
  MINI_HARNESS_SERVER          Default server HOST[:PORT]
  MINI_HARNESS_TOKEN           Client/ctl auth token
  MINI_HARNESS_TLS_CA          Custom CA PEM path
  MINI_HARNESS_MAIN_TOKEN      Main Agent token (for `main` / `ui --main`)
  MINI_HARNESS_ADMIN_TOKEN     Admin HTTP token (for `ui --admin-url`)
  Account management (`mini_harness account ...` / Telegram `/accounts`) is human-only; agents must not run it.
                               Human-only commands include: `mini_harness account add|enable|disable|tag|priority <name> <n>|remove`.
                               Provider families: {provider_families}. Register
                               with `mini_harness account add <name> --backend {codex_family}`; the device login
                               (`codex login --device-auth`) needs a local interactive terminal.
                               `account priority <name> <n>` sets failover order (lower runs first; default 100).

Run `mini_harness --help` for full CLI flags or `mini_harness <subcommand> --help` for details.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn matches_agent_help_invocations() {
        assert!(is_agent_help_request(&s(&["mini_harness", "-h", "agent"])));
        assert!(is_agent_help_request(&s(&[
            "mini_harness",
            "--help",
            "agent"
        ])));
        assert!(is_agent_help_request(&s(&[
            "mini_harness",
            "help",
            "agent"
        ])));
        assert!(is_agent_help_request(&s(&["mini_harness", "-h", "AGENTS"])));
        assert!(is_agent_help_request(&s(&["mini_harness", "--help-agent"])));
    }

    #[test]
    fn documented_subagent_actions_parse() {
        let help = agent_help();
        let (_, rest) = help.split_once("2. SUBAGENT ORCHESTRATION").unwrap();
        let (section, _) = rest.split_once("3. BUILT-IN HARNESS TOOLS").unwrap();
        let names: Vec<_> = section
            .split("action=\"")
            .skip(1)
            .map(|rest| rest.split_once('"').unwrap().0)
            .collect();
        assert_eq!(names.len(), SubagentAction::ALL.len());
        for action in SubagentAction::ALL {
            assert!(
                names.contains(&action.as_str()),
                "missing subagent action in agent help: {}",
                action.as_str()
            );
        }
        for name in names {
            assert!(
                SubagentAction::parse(name).is_ok(),
                "unsupported action in agent help: {name}"
            );
        }
    }

    #[test]
    fn documented_workspace_tools_match_surfaces_and_parse() {
        use harness_core::tools::{
            CORE_WORKSPACE_TOOLS, WORKSPACE_TOOL_DESCRIPTORS, parse_harness_tool_spec,
        };

        let help = agent_help();
        assert!(!help.contains('{'));
        assert!(!help.contains('}'));

        let (_, rest) = help.split_once("3. BUILT-IN HARNESS TOOLS").unwrap();
        let (section, _) = rest.split_once("4. SPECIALIZED SUBCOMMANDS").unwrap();

        let mcp_line = section
            .lines()
            .find(|line| line.contains(" (+ "))
            .expect("MCP tools line missing from agent help");
        let (default_mcp_part, extras_part) = mcp_line
            .trim()
            .split_once(" (+ ")
            .expect("MCP extra tools parenthetical missing");
        let extras_part = extras_part
            .strip_suffix(')')
            .expect("MCP extra tools closing paren missing");
        let documented_default: Vec<&str> = default_mcp_part.split(", ").collect();
        assert_eq!(documented_default, HARNESS_TOOL_NAMES);
        for &name in HARNESS_TOOL_NAMES {
            assert!(
                documented_default.contains(&name),
                "missing harness tool {name}"
            );
        }
        for &name in &documented_default {
            assert!(
                HARNESS_TOOL_NAMES.contains(&name),
                "unexpected default MCP tool in agent help: {name}"
            );
        }
        let documented_mcp: Vec<&str> = documented_default
            .iter()
            .copied()
            .filter(|name| CORE_WORKSPACE_TOOLS.contains(name))
            .collect();
        assert_eq!(documented_mcp, ["ls", "read", "edit", "shell", "search"]);
        for desc in WORKSPACE_TOOL_DESCRIPTORS {
            assert_eq!(
                documented_mcp.contains(&desc.meta.name),
                desc.supports(WorkspaceSurface::LocalMcp),
                "LocalMcp help mismatch for {}",
                desc.meta.name
            );
        }

        let documented_extras: Vec<&str> = extras_part.split(", ").collect();
        assert_eq!(documented_extras, EXTRA_TOOL_NAMES);
        for &name in EXTRA_TOOL_NAMES {
            assert!(
                documented_extras.contains(&name),
                "missing extra tool {name}"
            );
        }
        for &name in &documented_extras {
            assert!(
                EXTRA_TOOL_NAMES.contains(&name),
                "unexpected extra tool in agent help: {name}"
            );
        }
        assert!(section.contains(&format!("{INBOX_TOOL}(action=")));

        let toolset_line = section
            .lines()
            .find(|line| line.trim_start().starts_with("--toolset <"))
            .expect("toolset line missing from agent help");
        let toolset_spec = toolset_line
            .split_once("--toolset <")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .0;
        let documented_toolsets: Vec<&str> = toolset_spec.split('|').collect();
        let expected_toolsets: Vec<&str> = Toolset::value_variants()
            .iter()
            .map(|toolset| toolset.as_str())
            .collect();
        assert_eq!(documented_toolsets, expected_toolsets);
        for variant in Toolset::value_variants() {
            assert!(
                documented_toolsets.contains(&variant.as_str()),
                "missing toolset {}",
                variant.as_str()
            );
        }
        for &name in &documented_toolsets {
            let parsed = Toolset::parse(name).expect("documented toolset must parse");
            assert!(
                Toolset::value_variants().contains(&parsed),
                "toolset `{name}` is not a CLI ValueEnum variant"
            );
        }

        let cli_line = section
            .lines()
            .find(|line| line.contains("mini_harness tool <"))
            .expect("CLI tool line missing from agent help");
        let cli_spec = cli_line
            .split_once("mini_harness tool <")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .0;
        let subagent_suffix = format!("|{}", ToolGroup::Subagent.as_str());
        let cli_prefix = cli_spec.strip_suffix(&subagent_suffix).unwrap();
        let documented_cli: Vec<&str> = cli_prefix.split('|').collect();
        assert_eq!(documented_cli, ["ls", "read", "edit", "shell", "search"]);
        for desc in WORKSPACE_TOOL_DESCRIPTORS {
            assert_eq!(
                documented_cli.contains(&desc.meta.name),
                desc.supports(WorkspaceSurface::Cli),
                "Cli help mismatch for {}",
                desc.meta.name
            );
        }
        assert!(
            documented_cli
                .iter()
                .all(|name| CORE_WORKSPACE_TOOLS.contains(name))
        );

        let tools_example = section
            .split_once("(e.g. \"")
            .unwrap()
            .1
            .split_once('"')
            .unwrap()
            .0;
        assert_eq!(tools_example, "ls,read,search");
        assert_eq!(
            parse_harness_tool_spec(tools_example).unwrap(),
            Toolset::ReadOnly.harness_tools()
        );
    }

    #[test]
    fn documented_backends_and_codex_metadata_match_registries() {
        use mini_harness::config::parse_backend_name;

        let help = agent_help();

        let backend_line = help
            .lines()
            .find(|line| line.trim_start().starts_with("--backend <"))
            .expect("--backend line missing from agent help");
        let backend_spec = backend_line
            .split_once("--backend <")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .0;
        let documented_backends: Vec<&str> = backend_spec.split('|').collect();
        let expected_backends = agent_help_ids();
        assert_eq!(documented_backends, expected_backends);
        for &id in &expected_backends {
            assert!(
                documented_backends.contains(&id),
                "missing backend in agent help: {id}"
            );
        }
        for &id in &documented_backends {
            assert!(
                expected_backends.contains(&id),
                "unexpected backend in agent help: {id}"
            );
            assert!(
                parse_backend_name(id).is_ok(),
                "documented backend `{id}` does not parse"
            );
        }

        let codex_backend = preset_id(BackendPreset::Codex);
        let codex_levels_line = help
            .lines()
            .find(|line| line.trim_start().starts_with("Codex: "))
            .expect("Codex reasoning levels line missing from agent help");
        let levels_spec = codex_levels_line
            .trim_start()
            .strip_prefix("Codex: ")
            .unwrap();
        let documented_levels: Vec<&str> = levels_spec.split(", ").collect();
        let expected_levels = provider_for(BackendPreset::Codex)
            .expect("Codex provider")
            .default_reasoning_levels();
        assert_eq!(documented_levels.as_slice(), expected_levels);
        for &lvl in expected_levels {
            assert!(
                documented_levels.contains(&lvl),
                "missing Codex reasoning level in agent help: {lvl}"
            );
        }
        for &lvl in &documented_levels {
            assert!(
                expected_levels.contains(&lvl),
                "unexpected Codex reasoning level in agent help: {lvl}"
            );
        }

        let (_, after_codex_defaults) = help
            .split_once("Codex backend defaults: ")
            .expect("Codex backend defaults line missing from agent help");
        let (defaults_spec, after_defaults_sentence) = after_codex_defaults
            .split_once(". ChatGPT accounts serve ")
            .expect("ChatGPT accounts suffix missing from agent help");
        let (served_backend, _) = after_defaults_sentence
            .split_once('.')
            .expect("ChatGPT accounts period missing");
        assert_eq!(served_backend, codex_backend);

        let expected_cli_roles = default_cli_roles();
        let normalized_defaults = defaults_spec.replace(",\n  ", ", ");
        let mut documented_roles = Vec::new();
        for entry in normalized_defaults.split(", ") {
            let (roles_part, model_spec) = entry
                .split_once('=')
                .expect("Codex default entry missing '='");
            for role in roles_part.split('/') {
                assert!(
                    expected_cli_roles.contains(&role),
                    "unexpected role in Codex defaults: {role}"
                );
                let defaults = default_role_model(role, codex_backend).expect("Codex default");
                let expected_spec = match defaults.reasoning {
                    Some(level) => format!("{} ({level})", defaults.model),
                    None => defaults.model,
                };
                assert_eq!(
                    model_spec,
                    expected_spec.as_str(),
                    "Codex default mismatch for role `{role}`"
                );
                documented_roles.push(role);
            }
        }
        for &role in &expected_cli_roles {
            assert!(
                documented_roles.contains(&role),
                "missing role in Codex defaults: {role}"
            );
        }
        assert_eq!(documented_roles.len(), expected_cli_roles.len());

        let codex_family = account_family(BackendPreset::Codex)
            .expect("Codex account family")
            .label();
        let mut expected_families = Vec::new();
        for family in auto_backends()
            .into_iter()
            .filter_map(|provider| account_family(provider.preset()))
        {
            if !expected_families.contains(&family) {
                expected_families.push(family);
            }
        }
        let expected_family_entries: Vec<String> = expected_families
            .iter()
            .map(|family| {
                let label = family.label();
                if label == codex_family {
                    format!("{label} (serves the {codex_backend} backend)")
                } else {
                    label.to_owned()
                }
            })
            .collect();
        let (_, after_families) = help
            .split_once("Provider families: ")
            .expect("Provider families missing from agent help");
        let (families_spec, _) = after_families
            .split_once('.')
            .expect("Provider families period missing");
        let documented_families: Vec<&str> = families_spec.split(", ").collect();
        let expected_family_refs: Vec<&str> =
            expected_family_entries.iter().map(String::as_str).collect();
        assert_eq!(documented_families, expected_family_refs);
        assert!(help.contains(&format!("--backend {codex_family}")));
    }

    #[test]
    fn documented_roles_and_candidates_match_registries() {
        use mini_harness::tools::roles::SubagentRole;

        let help = agent_help();
        let role_line = help
            .lines()
            .find(|line| line.trim_start().starts_with("--role <"))
            .expect("--role line missing from agent help");
        let role_spec = role_line
            .split_once("--role <")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .0;
        let documented_roles: Vec<&str> = role_spec.split('|').collect();
        let expected_cli_roles = default_cli_roles();
        assert_eq!(documented_roles, expected_cli_roles);
        for &role in SUBAGENT_ROLES.iter().filter(|r| **r != ROLE_CUSTOM) {
            assert!(documented_roles.contains(&role), "missing CLI role {role}");
        }
        for &role in &documented_roles {
            assert!(
                SUBAGENT_ROLES.contains(&role) && role != ROLE_CUSTOM,
                "unexpected CLI role in agent help: {role}"
            );
            assert!(
                SubagentRole::parse(role).is_ok(),
                "documented CLI role `{role}` does not parse"
            );
        }

        let cand_line = help
            .lines()
            .find(|line| line.contains("Inspect ordered role candidate lists ("))
            .expect("role candidates line missing from agent help");
        let cand_spec = cand_line
            .split_once("Inspect ordered role candidate lists (")
            .unwrap()
            .1
            .split_once(')')
            .unwrap()
            .0;
        let documented_candidates: Vec<&str> = cand_spec
            .split(", ")
            .map(|item| item.trim_matches('`'))
            .collect();
        assert_eq!(documented_candidates, CONFIGURABLE_ROLE_CANDIDATES);
        for &role in CONFIGURABLE_ROLE_CANDIDATES {
            assert!(
                documented_candidates.contains(&role),
                "missing configurable role {role}"
            );
        }
        for &role in &documented_candidates {
            assert!(
                CONFIGURABLE_ROLE_CANDIDATES.contains(&role),
                "unexpected configurable role in agent help: {role}"
            );
        }
    }

    #[test]
    fn format_agent_help_reflects_custom_descriptor_surface_lists() {
        let help = format_agent_help(
            &["ls", "read", "read_extra"],
            &["ls", "read"],
            &["ls", "read", "read_extra"],
        );
        assert!(help.contains("  ls, read, read_extra, subagent, fleet (+"));
        assert!(help.contains("mini_harness tool <ls|read|subagent>"));
        assert!(help.contains("(e.g. \"ls,read,read_extra\")"));
    }

    #[test]
    fn format_agent_help_with_reflects_custom_registries() {
        let help = format_agent_help_with(&AgentHelpInputs {
            cli_roles: &["alpha", "beta"],
            configurable_roles: &["main", "alpha"],
            mcp_tools: &["ls"],
            default_agent_tools: &["subagent", "fleet_x"],
            extra_tools: &["extra_one", "extra_two"],
            inbox_tool: "custom_inbox",
            toolsets: &["mini", "full"],
            cli_tools: &["ls"],
            read_only_tools: &["ls"],
            subagent_tool: "subagent_x",
        });
        assert!(help.contains("  --role <alpha|beta>"));
        assert!(help.contains("2. SUBAGENT ORCHESTRATION (`subagent_x` MCP tool)"));
        assert!(help.contains("  ls, subagent, fleet_x (+ extra_one, extra_two)"));
        assert!(help.contains("  Optional per-session custom_inbox tool: custom_inbox(action="));
        assert!(help.contains("  --toolset <mini|full>"));
        assert!(help.contains("mini_harness tool <ls|subagent_x>"));
        assert!(help.contains("Inspect ordered role candidate lists (`main`, `alpha`) and"));
        assert!(!help.contains('{'));
        assert!(!help.contains('}'));
    }

    #[test]
    fn agent_help_is_deterministic_and_placeholder_free() {
        let first = render_agent_help();
        let second = render_agent_help();
        assert_eq!(first, second);
        assert_eq!(agent_help(), first);
        assert!(!first.contains('{'));
        assert!(!first.contains('}'));
        assert!(!first.contains('\r'));
    }

    #[test]
    fn ignores_non_agent_help_invocations() {
        assert!(!is_agent_help_request(&s(&["mini_harness"])));
        assert!(!is_agent_help_request(&s(&["mini_harness", "-h"])));
        assert!(!is_agent_help_request(&s(&["mini_harness", "--help"])));
        assert!(!is_agent_help_request(&s(&[
            "mini_harness",
            "help",
            "serve"
        ])));
        assert!(!is_agent_help_request(&s(&[
            "mini_harness",
            "serve",
            "-h",
            "agent"
        ])));
    }
}
