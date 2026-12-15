//! Concise, high-signal CLI reference tailored for AI agents invoking `mini_harness`.

use std::fmt::Write as _;

use harness_core::tools::{WorkspaceSurface, workspace_tool_names};
use mini_harness::tools::SubagentAction;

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

fn agent_help() -> String {
    let mut help = String::from(AGENT_HELP_INTRO);
    for action in SubagentAction::ALL {
        writeln!(
            help,
            "  - action=\"{}\"  {}",
            action.as_str(),
            action.description()
        )
        .unwrap();
    }
    let mcp_tools = workspace_tool_names(WorkspaceSurface::LocalMcp)
        .collect::<Vec<_>>()
        .join(", ");
    let cli_tools = workspace_tool_names(WorkspaceSurface::Cli)
        .collect::<Vec<_>>()
        .join("|");
    help.push_str(
        &AGENT_HELP_REST
            .replace("{workspace_mcp_tools}", &mcp_tools)
            .replace("{workspace_cli_tools}", &cli_tools),
    );
    help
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
  --role <fast|coder|designer|research>
                                Resolve backend/model/reasoning from role defaults & settings
  --backend <agy|claude|claude-adapter|opencode|codex|gemini|custom>
  --model <name>                Model override (or backend/model in advise)
  --reasoning <level>           Reasoning effort (alias: --effort)
                                Codex: low, medium, high, xhigh, max, ultra, persistent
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

  Codex backend defaults: coder=gpt-6.2-sol (high), designer/advisor=gpt-6.3-astra (high),
  fast=gpt-6-luna (medium), research=gpt-6.3-astra (medium). ChatGPT accounts serve codex.

2. SUBAGENT ORCHESTRATION (`subagent` MCP tool)
-----------------------------------------------
Inside a harness session (default MCP enabled), use the `subagent` MCP tool to delegate tasks.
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
  {workspace_mcp_tools}, subagent (+ scope_request, skill_read, design_review)
  Optional per-session inbox tool: inbox(action="peek"|"read") inspects or drains queued/steer messages.

Restrict capabilities per run:
  --toolset <read-only|worker|cli|interactive|all>
  --tools <spec>       Comma-separated tools/groups/toolsets (e.g. "ls,read,search")
  --no-mcp             Disable harness MCP server completely
  --allow-agent-tools  Also allow the backend's own native tools alongside harness MCP

Direct deterministic tool execution (no LLM turn):
  mini_harness tool <{workspace_cli_tools}|subagent> [args...]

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

  role     Inspect ordered role candidate lists (`coder`, `designer`, `fast`, `research`) and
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
                               Provider families: claude, agy, chatgpt (serves the codex backend). Register
                               with `mini_harness account add <name> --backend chatgpt`; the device login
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
        assert!(names.contains(&"run"));
        for name in names {
            assert!(
                SubagentAction::parse(name).is_ok(),
                "unsupported action in agent help: {name}"
            );
        }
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
