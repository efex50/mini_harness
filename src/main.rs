#[cfg(any(feature = "client", feature = "server"))]
mod account_cli;
mod agent_help;
mod docs_cli;
mod sessions_cli;
#[cfg(feature = "server")]
mod skills_cli;
#[cfg(feature = "server")]
mod update_cli;

#[cfg(not(any(feature = "worker", feature = "client", feature = "server")))]
compile_error!("enable at least one of: worker, client, server");

#[cfg(feature = "client")]
use std::io::{self, IsTerminal, Read, Write};
#[cfg(feature = "client")]
use std::path::Path;
use std::path::PathBuf;

#[cfg(feature = "client")]
use anyhow::Context;
use anyhow::bail;
use clap::{Args, Parser, Subcommand, ValueEnum};

#[cfg(feature = "client")]
use harness_core::net_policy::{NetPolicy, PodmanPolicy};
#[cfg(feature = "client")]
use mini_harness::acp::AcpSession;
#[cfg(feature = "client")]
use mini_harness::acp::callbacks::{HarnessEvent, PermissionDecision};
#[cfg(feature = "client")]
use mini_harness::backends::{cli_ids, codex::CODEX_ID, preset_id, provider_for};
#[cfg(any(feature = "client", feature = "worker"))]
use mini_harness::config::PermissionMode;
#[cfg(feature = "client")]
use mini_harness::config::{BackendPreset, HarnessConfig, parse_backend_name};
#[cfg(feature = "client")]
use mini_harness::fleet::ctl::{
    EXIT_CTL_ERR, OutputFormat, parse_duration_arg, parse_octal_mode, run_fleet_cancel,
    run_fleet_cp, run_fleet_exec, run_fleet_forward, run_fleet_list, run_fleet_ls,
    run_fleet_prompt, run_fleet_pull, run_fleet_push, run_fleet_tool,
};
#[cfg(feature = "client")]
use mini_harness::fleet::profiles::{
    FleetProfile, default_profiles_path, load_profiles, remove_profile, resolve_connection,
    upsert_profile,
};
#[cfg(feature = "client")]
use mini_harness::fleet::proto::AdvisorPolicy;
#[cfg(feature = "worker")]
use mini_harness::fleet::worker::run_worker;
#[cfg(feature = "client")]
use mini_harness::history::HistoryStore;
use mini_harness::mcp::{run_mcp_proxy_stdio_with_tools, run_mcp_stdio_server};
#[cfg(feature = "client")]
use mini_harness::repl::run_repl;
#[cfg(feature = "server")]
use mini_harness::serve_cli::{self, ServeArgs, serve_has_flags};
#[cfg(feature = "client")]
use mini_harness::session::{
    OutputFilter, SessionSwitcher, emit_remote_oneshot_status, parse_remote_account_arg,
    parse_remote_role_arg, resolve_allowed_tools, resolve_remote_role_and_backend, run_oneshot,
};
use mini_harness::settings::{
    HarnessSettings, default_settings_path, format_advisor_model_setting,
    format_compact_model_setting, load_settings, parse_model_spec, save_settings,
};
#[cfg(any(feature = "client", feature = "worker"))]
use mini_harness::tls::TlsClientOptions;
#[cfg(feature = "server")]
use mini_harness::tls::generate_self_signed_cert;
#[cfg(feature = "client")]
use mini_harness::tools::Toolset;
#[cfg(feature = "client")]
use mini_harness::tools::roles::{self, BackendHealth, ModelSource, SubagentRole};
use mini_harness::tools::subagent::{SubagentArgs, run_subagent};
use mini_harness::tools::{WorkspaceGuard, parse_harness_tool_spec};
#[cfg(feature = "worker")]
use mini_harness::worker_cli::{WorkerArgs, WorkerSubcommand};

#[cfg(feature = "client")]
fn cli_backend_parser() -> impl clap::builder::TypedValueParser<Value = BackendPreset> {
    use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};

    let codex_aliases = provider_for(BackendPreset::Codex)
        .expect("Codex provider")
        .aliases();
    PossibleValuesParser::new(cli_ids().into_iter().map(|id| {
        let value = PossibleValue::new(id);
        if id == CODEX_ID {
            value.aliases(codex_aliases.iter().copied().filter(|&alias| alias != id))
        } else {
            value
        }
    }))
    .try_map(|id| parse_backend_name(&id))
}

#[cfg(feature = "client")]
fn advise_backend_help() -> &'static str {
    static HELP: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("Backend preset ({})", cli_ids().join(", ")));
    HELP.as_str()
}

#[cfg(any(feature = "client", feature = "worker"))]
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPermission {
    #[value(name = "auto-read")]
    AutoRead,
    Plan,
    Ask,
    #[value(name = "auto-all")]
    AutoAll,
}

#[cfg(any(feature = "client", feature = "worker"))]
impl From<CliPermission> for PermissionMode {
    fn from(value: CliPermission) -> Self {
        match value {
            CliPermission::AutoRead => PermissionMode::AutoRead,
            CliPermission::Plan => PermissionMode::Plan,
            CliPermission::Ask => PermissionMode::Ask,
            CliPermission::AutoAll => PermissionMode::AutoAll,
        }
    }
}

#[cfg(feature = "client")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliNetPolicy {
    Off,
    Ask,
    On,
}

#[cfg(feature = "client")]
impl From<CliNetPolicy> for NetPolicy {
    fn from(value: CliNetPolicy) -> Self {
        match value {
            CliNetPolicy::Off => NetPolicy::Off,
            CliNetPolicy::Ask => NetPolicy::Ask,
            CliNetPolicy::On => NetPolicy::On,
        }
    }
}

#[cfg(feature = "client")]
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliOutputFormat {
    Block,
    Prefix,
    Json,
}

#[cfg(feature = "client")]
impl From<CliOutputFormat> for OutputFormat {
    fn from(value: CliOutputFormat) -> Self {
        match value {
            CliOutputFormat::Block => OutputFormat::Block,
            CliOutputFormat::Prefix => OutputFormat::Prefix,
            CliOutputFormat::Json => OutputFormat::Json,
        }
    }
}

#[cfg(any(feature = "client", feature = "worker"))]
#[derive(Args, Debug, Clone, Default)]
struct TlsClientArgs {
    /// Enable TLS for server connection
    #[arg(long, global = true, env = "MINI_HARNESS_TLS", default_value_t = false)]
    tls: bool,

    /// Custom CA certificate PEM for self-signed/private servers
    #[arg(
        long = "tls-ca",
        global = true,
        value_name = "PATH",
        env = "MINI_HARNESS_TLS_CA"
    )]
    tls_ca: Option<PathBuf>,

    /// Override TLS SNI hostname
    #[arg(
        long = "tls-server-name",
        global = true,
        value_name = "HOST",
        env = "MINI_HARNESS_TLS_SERVER_NAME"
    )]
    tls_server_name: Option<String>,

    /// Skip TLS certificate verification (dev/testing only)
    #[arg(
        long = "tls-insecure",
        global = true,
        env = "MINI_HARNESS_TLS_INSECURE",
        default_value_t = false
    )]
    tls_insecure: bool,
}

#[cfg(any(feature = "client", feature = "worker"))]
impl TlsClientArgs {
    fn into_options(self) -> Option<TlsClientOptions> {
        let opts = TlsClientOptions {
            enabled: self.tls,
            ca_cert: self.tls_ca,
            server_name: self.tls_server_name,
            insecure_skip_verify: self.tls_insecure,
        };
        if opts.is_enabled() { Some(opts) } else { None }
    }
}

#[cfg(feature = "client")]
type OutputFilterArg = OutputFilter;

#[derive(Parser, Debug)]
#[command(
    name = "mini_harness",
    version,
    about = "Minimal ACP CLI harness",
    after_help = "Agent Guide:\n  Run 'mini_harness -h agent' (or 'mini_harness help agent' / '--help-agent') for an AI-agent guide covering one-shot automation, subagents, toolsets, sandbox, and fleet.\n\nExamples:\n  mini_harness --backend agy\n  mini_harness --role coder -p \"Implement the feature\"\n  mini_harness --backend claude --model sonnet --reasoning high --repl\n  mini_harness advise -p \"Review this architecture\"\n  mini_harness advise --role designer \"Review this architecture\"\n  cat design.md | mini_harness advise --model agy/claude-opus-5-5 --fallback claude/opus\n  mini_harness advise --read-only \"Audit crates/server/src/admin/auth.rs\"\n  mini_harness tls-keygen --out-dir ./certs --san 127.0.0.1 --san myhost\n  mini_harness serve --listen 0.0.0.0:7878 --token secret --worker-token wsec --ctl-token csec --tls-cert ./certs/server.crt --tls-key ./certs/server.key\n  mini_harness connect 127.0.0.1:7878 --token secret --tls-ca ./certs/server.crt --reasoning medium\n  mini_harness worker 127.0.0.1:7878 --token wsec --tls-ca ./certs/server.crt --tag gpu --cwd /path/to/repo\n  mini_harness fleet -s 127.0.0.1:7878 --token csec --tls-ca ./certs/server.crt list\n  mini_harness fleet -s 127.0.0.1:7878 exec all -- uname -a\n  mini_harness fleet -s 127.0.0.1:7878 prompt tag:gpu --reasoning high -p \"check gpu status\"\n  mini_harness settings compact-model claude/haiku\n  mini_harness history && mini_harness -c"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Role preset (`fast`, `coder`, `designer`, `research`) resolving backend, model, and reasoning
    #[cfg(feature = "client")]
    #[arg(long, value_name = "ROLE", value_parser = SubagentRole::parse)]
    role: Option<SubagentRole>,

    /// Backend preset (defaults to agy, or resolved from --role when --role is given)
    #[cfg(feature = "client")]
    #[arg(long, value_parser = cli_backend_parser())]
    backend: Option<BackendPreset>,

    /// Pinned account name (select-only)
    #[cfg(feature = "client")]
    #[arg(long, value_name = "NAME", value_parser = parse_remote_account_arg)]
    account: Option<String>,

    #[cfg(feature = "client")]
    #[arg(long)]
    cmd: Option<String>,

    #[cfg(feature = "client")]
    #[arg(long)]
    model: Option<String>,

    #[cfg(feature = "client")]
    #[arg(long, alias = "effort")]
    reasoning: Option<String>,

    #[cfg(feature = "client")]
    #[arg(long, default_value = ".")]
    cwd: PathBuf,

    #[cfg(feature = "client")]
    #[arg(short = 'p', long)]
    prompt: Option<String>,

    #[cfg(feature = "client")]
    #[arg(long, value_enum, default_value_t = CliPermission::AutoRead)]
    permission: CliPermission,

    #[cfg(feature = "client")]
    #[arg(long, default_value_t = false)]
    allow_agent_tools: bool,

    /// Restrict available harness tools to a named toolset
    #[cfg(feature = "client")]
    #[arg(long, value_enum)]
    toolset: Option<Toolset>,

    /// Comma-separated list of harness tools, groups, or toolsets
    #[cfg(feature = "client")]
    #[arg(long, value_name = "SPEC")]
    tools: Option<String>,

    #[cfg(feature = "client")]
    #[arg(long, default_value_t = false)]
    allow_outside_workspace: bool,

    /// Network policy for local sessions (`off`, `ask`, `on`)
    #[cfg(feature = "client")]
    #[arg(long, value_enum)]
    net: Option<CliNetPolicy>,

    /// Bypass all permission and sandbox prompts (human-only; interactive/one-shot & `ui` only)
    #[cfg(feature = "client")]
    #[arg(long, default_value_t = false)]
    dangerously_skip_permissions: bool,

    #[cfg(feature = "client")]
    #[arg(long, default_value_t = false)]
    show_thoughts: bool,

    #[cfg(feature = "client")]
    #[arg(long, default_value_t = false)]
    no_mcp: bool,

    /// Use interactive REPL (now the default interactive mode; kept for compatibility)
    #[cfg(feature = "client")]
    #[arg(long, default_value_t = false)]
    repl: bool,

    /// Resume a previous session by ID or unique prefix
    #[cfg(feature = "client")]
    #[arg(short = 'r', long = "resume")]
    resume: Option<String>,

    /// Continue the most recent session for this workspace
    #[cfg(feature = "client")]
    #[arg(short = 'c', long = "continue", default_value_t = false)]
    continue_last: bool,

    /// Do not save session history to disk
    #[cfg(feature = "client")]
    #[arg(long = "no-history", default_value_t = false)]
    no_history: bool,

    /// One-shot output detail: raw | clean | final
    #[cfg(feature = "client")]
    #[arg(long, value_enum, default_value_t = OutputFilter::Raw)]
    output_filter: OutputFilter,

    /// Print only the final assistant text (same as --output-filter final)
    #[cfg(feature = "client")]
    #[arg(long = "final-only", default_value_t = false)]
    final_only: bool,

    /// Suppress status/tool/preview lines (same as --output-filter clean)
    #[cfg(feature = "client")]
    #[arg(long = "quiet-tools", default_value_t = false)]
    quiet_tools: bool,

    /// Condense shell output through rtk when available
    #[cfg(feature = "client")]
    #[arg(long = "rtk", default_value_t = false)]
    rtk: bool,

    /// Disable rtk shell output condensing
    #[cfg(feature = "client")]
    #[arg(long = "no-rtk", default_value_t = false)]
    no_rtk: bool,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Open the isolated Neovim UI: `ui [bridge options] [-- nvim args]`
    #[cfg(feature = "client")]
    #[command(disable_help_flag = true)]
    Ui {
        /// Bypass all permission and sandbox prompts (human-only)
        #[arg(long, default_value_t = false)]
        dangerously_skip_permissions: bool,

        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// JSON-RPC stdio bridge used by the Neovim UI
    #[cfg(feature = "client")]
    #[command(name = "nvim-bridge", disable_help_flag = true)]
    NvimBridge {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Start remote ACP bridge server (or manage server skills via `serve skills`)
    #[cfg(feature = "server")]
    #[command(
        after_help = "Examples:\n  mini_harness serve init --profile lan --tls\n  mini_harness serve\n  mini_harness serve --listen 0.0.0.0:7878 --backend agy --token secret\n  mini_harness serve --profile dev --admin-listen 127.0.0.1:7879\n  mini_harness serve skills list"
    )]
    Serve(ServeCli),

    /// Connect to a remote mini_harness server
    #[cfg(feature = "client")]
    #[command(
        after_help = "Examples:\n  mini_harness connect 127.0.0.1:7878\n  mini_harness connect localhost --token secret --cwd /local/repo\n  mini_harness connect --server myserver:7878 --backend claude --repl"
    )]
    Connect {
        /// Server address as host[:port] (port defaults to 7878)
        #[arg(value_name = "HOST[:PORT]", conflicts_with = "server_flag")]
        server_pos: Option<String>,

        /// Server address as host[:port] (alias for positional HOST[:PORT])
        #[arg(
            short = 's',
            long = "server",
            value_name = "HOST[:PORT]",
            env = "MINI_HARNESS_SERVER"
        )]
        server_flag: Option<String>,

        #[arg(long, env = "MINI_HARNESS_TOKEN")]
        token: Option<String>,

        #[command(flatten)]
        tls: TlsClientArgs,

        #[arg(long, value_parser = cli_backend_parser())]
        backend: Option<BackendPreset>,

        /// Role preset (`fast`, `coder`, `designer`, `research`, `middle-manager`, or `role/backend`) resolved by the server
        #[arg(long, value_name = "ROLE", value_parser = parse_remote_role_arg)]
        role: Option<String>,

        /// Pinned server account name (select-only)
        #[arg(long, value_name = "NAME", value_parser = parse_remote_account_arg)]
        account: Option<String>,

        #[arg(long)]
        model: Option<String>,

        #[arg(long, alias = "effort")]
        reasoning: Option<String>,

        #[arg(long, default_value = ".")]
        cwd: PathBuf,

        #[arg(short = 'p', long)]
        prompt: Option<String>,

        #[arg(long, value_enum, default_value_t = CliPermission::AutoRead)]
        permission: CliPermission,

        #[arg(long, default_value_t = false)]
        allow_agent_tools: bool,

        /// Restrict available harness tools to a named toolset
        #[arg(long, value_enum)]
        toolset: Option<Toolset>,

        /// Comma-separated list of harness tools, groups, or toolsets
        #[arg(long, value_name = "SPEC")]
        tools: Option<String>,

        #[arg(long, default_value_t = false)]
        allow_outside_workspace: bool,

        #[arg(long, default_value_t = false)]
        show_thoughts: bool,

        /// Use interactive REPL (now the default interactive mode; kept for compatibility)
        #[arg(long, default_value_t = false)]
        repl: bool,

        /// Resume a previous session by ID or unique prefix
        #[arg(short = 'r', long = "resume")]
        resume: Option<String>,

        /// Continue the most recent session for this workspace
        #[arg(short = 'c', long = "continue", default_value_t = false)]
        continue_last: bool,

        /// Do not save session history to disk
        #[arg(long = "no-history", default_value_t = false)]
        no_history: bool,

        /// One-shot output detail: raw | clean | final
        #[arg(long, value_enum, default_value_t = OutputFilter::Raw)]
        output_filter: OutputFilter,

        /// Print only the final assistant text (same as --output-filter final)
        #[arg(long = "final-only", default_value_t = false)]
        final_only: bool,

        /// Suppress status/tool/preview lines (same as --output-filter clean)
        #[arg(long = "quiet-tools", default_value_t = false)]
        quiet_tools: bool,

        /// Condense shell output through rtk when available
        #[arg(long = "rtk", default_value_t = false)]
        rtk: bool,

        /// Disable rtk shell output condensing
        #[arg(long = "no-rtk", default_value_t = false)]
        no_rtk: bool,
    },

    /// Attach to the Main Agent on a server
    #[cfg(feature = "client")]
    Main {
        /// Server address as host[:port]
        #[arg(value_name = "HOST[:PORT]")]
        server: String,

        #[arg(long, env = "MINI_HARNESS_MAIN_TOKEN", hide_env_values = true)]
        token: Option<String>,

        #[command(flatten)]
        tls: TlsClientArgs,
    },

    /// Run a design panel on a brief
    #[cfg(feature = "client")]
    Design {
        /// What to design
        #[arg(value_name = "BRIEF", conflicts_with = "prompt")]
        brief: Vec<String>,

        /// What to design (alternative to positional BRIEF)
        #[arg(short = 'p', long)]
        prompt: Option<String>,

        /// Panel from `design.panels` in settings.json
        #[arg(long)]
        panel: Option<String>,

        /// Reviewer as `[id=]backend/model`; repeat to replace the panel's reviewers
        #[arg(long = "panelist", value_name = "[ID=]TARGET")]
        panelists: Vec<String>,

        /// Chair/editor: `backend/model`, or the id of a panelist
        #[arg(long)]
        chair: Option<String>,

        /// Let reviewers read the workspace in plan mode
        #[arg(long)]
        read_only: bool,

        #[arg(long)]
        max_rounds: Option<u32>,

        #[arg(long)]
        budget_usd: Option<f64>,

        /// Copy the approved plan here once you adopt it (inside the workspace)
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,

        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },

    /// List saved conversation sessions
    #[cfg(feature = "client")]
    History {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Consult an advisor model (one-shot, reads piped stdin as one prompt, tool-less by default)
    #[cfg(feature = "client")]
    Advise(AdviseArgs),

    /// Run local MCP stdio server rooted at --root
    #[command(name = "mcp-serve")]
    McpServe {
        #[arg(long)]
        root: PathBuf,

        #[arg(long, default_value_t = false)]
        allow_outside_workspace: bool,

        /// Only expose these tools (comma-separated; default: all). Filtered-out tools are
        /// hidden from tools/list and rejected on tools/call.
        #[arg(long, value_delimiter = ',', env = "MINI_HARNESS_MCP_TOOLS")]
        tools: Option<Vec<String>>,
    },

    /// Proxy MCP stdio to a remote TCP MCP bridge
    #[command(name = "mcp-proxy")]
    McpProxy {
        #[arg(long)]
        connect: String,

        /// Only expose these tools (comma-separated; supports tool names, groups, or toolsets)
        #[arg(long, value_delimiter = ',', env = "MINI_HARNESS_MCP_TOOLS")]
        tools: Option<Vec<String>>,
    },

    /// Internal MCP stdio server for the Admin agent
    #[cfg(feature = "server")]
    #[command(name = "admin-mcp", hide = true)]
    AdminMcp {
        #[arg(long)]
        connect: String,
        #[arg(long = "telegram-safe", default_value_t = false)]
        telegram_safe: bool,
        #[arg(long = "with-ask-human", default_value_t = false)]
        with_ask_human: bool,
    },

    /// Connect to a fleet server as a worker node
    #[cfg(feature = "worker")]
    Worker {
        #[command(flatten)]
        args: WorkerArgs,

        #[command(subcommand)]
        action: Option<WorkerSubcommand>,
    },

    /// Control connected fleet workers
    #[cfg(feature = "client")]
    Fleet(FleetCli),

    /// Generate a self-signed TLS certificate and private key
    #[cfg(feature = "server")]
    #[command(name = "tls-keygen")]
    TlsKeygen {
        #[arg(long, default_value = ".")]
        out_dir: PathBuf,
        #[arg(long = "san")]
        sans: Vec<String>,
    },

    /// View or update persistent harness settings
    Settings {
        #[command(subcommand)]
        action: Option<SettingsSubcommand>,
    },

    /// Inspect or edit Main Agent role candidate lists (`role_candidates.json`; mutations are human-only)
    Role {
        /// Subcommand args, e.g. `coder list`, `coder add agy/sonnet-high [--at 1]`, `coder remove 2`, `coder move 2 1`, `coder clear`, `migrate [--force]`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Manage isolated provider accounts (human-only; refused inside subagents)
    #[cfg(any(feature = "client", feature = "server"))]
    Account {
        #[command(subcommand)]
        action: account_cli::AccountCommand,
    },

    /// Manage tracked agy sessions (list, show, export, pin, prune)
    Sessions {
        #[command(subcommand)]
        action: sessions_cli::SessionsCommand,
    },

    /// Validate documentation (e.g. `docs check` for stale docs)
    Docs {
        #[command(subcommand)]
        action: DocsCommand,
    },

    /// Self-update the installed binaries (human-only; refused inside subagents)
    #[cfg(feature = "server")]
    Update(update_cli::UpdateArgs),

    /// Print the build version (`--json` for machine-readable output)
    #[cfg(feature = "server")]
    Version {
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Direct local tool execution for testing
    Tool(ToolCli),
}

#[cfg(feature = "server")]
#[derive(Debug)]
enum ServeCli {
    Server(Box<ServeArgs>),
    Skills(Box<skills_cli::SkillsArgs>),
}

#[cfg(feature = "server")]
impl clap::FromArgMatches for ServeCli {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        if let Some(("skills", sub)) = matches.subcommand() {
            let mut skills =
                <skills_cli::SkillsArgs as clap::FromArgMatches>::from_arg_matches(sub)?;
            if skills.config.is_none()
                && let Ok(Some(cfg)) = matches.try_get_one::<PathBuf>("config")
            {
                skills.config = Some(cfg.clone());
            }
            if skills.token_store.is_none()
                && let Ok(Some(ts)) = matches.try_get_one::<PathBuf>("token_store")
            {
                skills.token_store = Some(ts.clone());
            }
            return Ok(Self::Skills(Box::new(skills)));
        }
        Ok(Self::Server(Box::new(
            <ServeArgs as clap::FromArgMatches>::from_arg_matches(matches)?,
        )))
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

#[cfg(feature = "server")]
impl clap::Args for ServeCli {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        let skills_cmd = <skills_cli::SkillsArgs as clap::Args>::augment_args(
            clap::Command::new("skills").about("Manage Main Agent and project skills"),
        );
        <ServeArgs as clap::Args>::augment_args(cmd).subcommand(skills_cmd)
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        let skills_cmd = <skills_cli::SkillsArgs as clap::Args>::augment_args_for_update(
            clap::Command::new("skills").about("Manage Main Agent and project skills"),
        );
        <ServeArgs as clap::Args>::augment_args_for_update(cmd).subcommand(skills_cmd)
    }
}

#[cfg(feature = "client")]
#[derive(Args, Debug)]
#[command(
    after_help = "Modes:\n  Tool-less (default): No MCP or built-in tools; answers directly from prompt and stdin.\n  --read-only:         Mounts read-only harness tools (ls, read, search) in plan mode.\n\nInput & Fallback:\n  Reads piped stdin as a single prompt (appended to -p or positional words when both are provided).\n  Use --role <fast|coder|designer|research> to resolve backend/model/reasoning and healthy fallback targets.\n  Use --fallback <backend>/<model>,... to try backup targets if the primary fails, times out, or returns empty.\n\nExamples:\n  mini_harness advise -p \"Review this architecture\"\n  mini_harness advise --role designer \"Review this architecture\"\n  cat design.md | mini_harness advise --model agy/claude-opus-5-5 --fallback claude/opus\n  mini_harness advise --read-only \"Audit crates/server/src/admin/auth.rs\""
)]
struct AdviseArgs {
    /// Role preset (`fast`, `coder`, `designer`, `research`) resolving backend, model, reasoning, and healthy fallbacks
    #[arg(long, value_name = "ROLE", value_parser = SubagentRole::parse)]
    role: Option<SubagentRole>,

    #[arg(short = 'b', long, value_parser = parse_backend_name, help = advise_backend_help())]
    backend: Option<BackendPreset>,

    /// Model name or <backend>/<model> (e.g. claude/opus, agy/claude-opus-5-5)
    #[arg(short = 'm', long)]
    model: Option<String>,

    /// Reasoning effort level (defaults to role effort, otherwise medium for Codex and high for others)
    #[arg(long)]
    reasoning: Option<String>,

    /// Comma-separated fallback targets (<backend>/<model> or <backend>)
    #[arg(long, value_delimiter = ',')]
    fallback: Vec<String>,

    /// Allow read-only workspace inspection tools (ls, read, search) in plan mode
    #[arg(long, alias = "inspect")]
    read_only: bool,

    /// Working directory for the session
    #[arg(long, default_value = ".")]
    cwd: PathBuf,

    /// Custom ACP command
    #[arg(long)]
    cmd: Option<String>,

    /// Show agent thoughts on stderr (with --output-filter raw)
    #[arg(long)]
    show_thoughts: bool,

    /// Per-target timeout in seconds (0 disables timeout)
    #[arg(long, default_value_t = 300)]
    timeout_secs: u64,

    /// One-shot output detail: raw | clean | final
    #[arg(long, value_enum, default_value_t = OutputFilterArg::Final)]
    output_filter: OutputFilterArg,

    /// Prompt text (if omitted, reads positional words and/or piped stdin)
    #[arg(short = 'p', long)]
    prompt: Option<String>,

    /// Trailing positional prompt words (joined with spaces if -p is omitted)
    prompt_words: Vec<String>,
}

#[derive(Subcommand, Debug)]
enum DocsCommand {
    /// Check documentation freshness and report exit code
    Check {
        /// Workspace root to scan (defaults to the current directory)
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Treat stale docs as failures
        #[arg(long, default_value_t = false)]
        strict: bool,
    },
}

#[derive(Subcommand, Debug)]
enum SettingsSubcommand {
    /// Show current persistent settings
    Show,
    /// Set or clear the compaction model (<backend>/<model>, <model>, or default/clear)
    CompactModel { spec: String },
    /// Set or clear the compaction reasoning level (e.g. low, medium, high, or default/clear)
    CompactReasoning { level: String },
    /// Set or clear the advisor model (<backend>/<model>, <model>, or default/clear)
    AdvisorModel { spec: String },
    /// Reset all persistent settings to defaults
    Reset,
}

#[cfg(feature = "client")]
#[derive(Args, Debug)]
struct FleetCli {
    /// Fleet server address as host[:port] (falls back to the selected profile)
    #[arg(
        short = 's',
        long = "server",
        global = true,
        value_name = "HOST[:PORT]",
        env = "MINI_HARNESS_SERVER"
    )]
    server: Option<String>,

    #[arg(long, global = true, env = "MINI_HARNESS_CTL_TOKEN")]
    token: Option<String>,

    /// Named login profile (default: the store's default profile)
    #[arg(long, global = true)]
    profile: Option<String>,

    #[command(flatten)]
    tls: TlsClientArgs,

    #[command(subcommand)]
    subcommand: FleetSubcommand,
}

#[cfg(feature = "client")]
#[derive(Subcommand, Debug)]
enum FleetSubcommand {
    /// Save a fleet server/token as a named login profile
    Login {
        /// Read the controller token from a file instead of --token
        #[arg(long = "token-file", value_name = "PATH")]
        token_file: Option<PathBuf>,
        /// CA certificate to remember for this profile (implies TLS)
        #[arg(long = "ca-cert", value_name = "PATH")]
        ca_cert: Option<PathBuf>,
        /// Make this the default profile
        #[arg(long = "set-default", default_value_t = false)]
        set_default: bool,
    },
    /// List saved fleet login profiles
    Profiles,
    /// Forget a saved profile (default: the selected/default profile)
    Logout,
    /// List connected workers
    List {
        selector: Option<String>,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Execute a shell command across matched workers
    Exec {
        selector: String,
        #[arg(long, default_value = "30s")]
        timeout: String,
        #[arg(long, default_value_t = 64)]
        parallel: usize,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long, value_enum, default_value_t = CliOutputFormat::Block)]
        format: CliOutputFormat,
        #[arg(required = true, num_args = 1.., trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Invoke a harness tool across matched workers
    Tool {
        selector: String,
        name: String,
        #[arg(long, conflicts_with = "args_file")]
        args: Option<String>,
        #[arg(long)]
        args_file: Option<PathBuf>,
        #[arg(long, default_value = "30s")]
        timeout: String,
        #[arg(long, default_value_t = 64)]
        parallel: usize,
        #[arg(long, value_enum, default_value_t = CliOutputFormat::Block)]
        format: CliOutputFormat,
    },
    /// Run a prompt on a matched worker
    Prompt {
        selector: String,
        #[arg(short = 'p', long)]
        prompt: Option<String>,
        #[arg(long)]
        backend: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, alias = "effort")]
        reasoning: Option<String>,
        /// Task timeout duration (e.g. 30m, 1800s; 0 disables timeout)
        #[arg(long, default_value = "30m")]
        timeout: String,
        #[arg(long, default_value = "30s")]
        queue: String,
        #[arg(long, default_value_t = false)]
        show_thoughts: bool,
        #[arg(long, default_value_t = false)]
        json: bool,
        #[arg(long, default_value_t = false)]
        advisor: bool,
        #[arg(long, value_name = "SPEC")]
        advisor_model: Option<String>,
        #[arg(long, value_name = "N", default_value_t = 3)]
        advisor_max_calls: usize,
        #[arg(long, value_name = "SESSION_ID")]
        resume_session: Option<String>,
    },
    /// Cancel an active fleet prompt task
    Cancel { task_id: String },
    /// Forward a local port to 127.0.0.1:<remote_port> on a worker (worker --allow-port-forward)
    Forward {
        worker: String,
        #[arg(value_parser = clap::value_parser!(u16).range(1..))]
        remote_port: u16,
        /// Local port on 127.0.0.1 (default: same as the remote port; 0 = any free port)
        #[arg(long, value_name = "PORT")]
        local: Option<u16>,
    },
    /// List a directory in one worker's workspace
    Ls {
        worker: String,
        path: Option<String>,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Copy a file directly between two workers: <src_worker>:<path> <dst_worker>:<path>
    Cp {
        src: String,
        dst: String,
        /// Overwrite an existing destination file
        #[arg(long, default_value_t = false)]
        overwrite: bool,
        /// Create missing destination parent directories
        #[arg(long, default_value_t = false)]
        mkdir: bool,
    },
    /// Download a file from a worker: <worker>:<remote_path> [local_path]
    Pull {
        remote: String,
        local: Option<PathBuf>,
        /// Overwrite an existing local file
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Upload a file to a worker (needs worker --allow-remote-upload): <local_path> <worker>:<remote_path>
    Push {
        local: PathBuf,
        remote: String,
        /// Overwrite an existing remote file
        #[arg(long, default_value_t = false)]
        overwrite: bool,
        /// Create missing remote parent directories
        #[arg(long, default_value_t = false)]
        mkdir: bool,
        /// Permission bits for the uploaded file (octal, e.g. 0644)
        #[arg(long, value_parser = parse_octal_mode, value_name = "MODE")]
        mode: Option<u32>,
    },
}

#[derive(Args, Debug)]
struct ToolCli {
    #[arg(long, default_value = ".")]
    cwd: PathBuf,

    #[arg(long, default_value_t = false)]
    allow_outside_workspace: bool,

    #[command(subcommand)]
    subcommand: ToolSubcommand,
}

#[derive(Subcommand, Debug)]
enum ToolSubcommand {
    #[command(flatten)]
    Workspace(harness_core::tools::WorkspaceCommand),
    /// Run a one-shot subagent
    Subagent {
        /// Backend (default `gemini`, or the role's default backend when --role is given)
        #[arg(long)]
        backend: Option<String>,
        /// Role: coder | designer | fast | custom (also `role/backend`, e.g. coder/claude)
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, alias = "effort")]
        reasoning: Option<String>,
        #[arg(long)]
        permission: Option<String>,
        #[arg(long)]
        cmd: Option<String>,
        #[arg(long, value_name = "ID")]
        worker: Option<String>,
        #[arg(long, default_value_t = false)]
        advisor: bool,
        #[arg(long, value_name = "SPEC")]
        advisor_model: Option<String>,
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(feature = "server")]
    server::update::set_build_identity(
        env!("CARGO_PKG_VERSION"),
        option_env!("MINI_HARNESS_GIT_SHA").unwrap_or("unknown"),
    );
    let result = real_main().await;
    // Subagent ACP processes parked in the idle pool must not outlive the harness.
    mini_harness::tools::subagent_pool::shutdown_session_pool().await;
    // A turn that ended with only an in-band quota warning is not a success: exit with a
    // distinct code so orchestrators can detect it and retry later or elsewhere.
    if let Err(err) = &result
        && err
            .downcast_ref::<mini_harness::accounts::InBandQuotaError>()
            .is_some()
    {
        eprintln!("Error: {err:#}");
        std::process::exit(mini_harness::accounts::QUOTA_EXIT_CODE);
    }
    result
}

async fn real_main() -> anyhow::Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();
    if agent_help::maybe_print_agent_help(&raw_args) {
        return Ok(());
    }
    let cli = Cli::parse();
    #[cfg(feature = "client")]
    {
        ensure_not_subagent_for_skip_permissions(cli.dangerously_skip_permissions)?;
        validate_root_skip_permissions(cli.dangerously_skip_permissions, cli.command.as_ref())?;
    }
    #[cfg(feature = "client")]
    mini_harness::diag::init_global();
    #[cfg(feature = "client")]
    {
        apply_rtk_preference(cli.rtk, cli.no_rtk);
    }
    #[cfg(feature = "client")]
    let cli_output_filter =
        resolve_output_filter(cli.output_filter, cli.final_only, cli.quiet_tools);

    match cli.command {
        #[cfg(feature = "server")]
        Some(Commands::Serve(ServeCli::Server(args))) => {
            serve_cli::run(*args, serve_has_flags(std::env::args_os())).await
        }
        #[cfg(feature = "server")]
        Some(Commands::Serve(ServeCli::Skills(args))) => skills_cli::run(*args),
        #[cfg(feature = "client")]
        Some(Commands::Connect {
            server_pos,
            server_flag,
            token,
            tls,
            backend,
            role,
            account,
            model,
            reasoning,
            cwd,
            prompt,
            permission,
            allow_agent_tools,
            toolset,
            tools,
            allow_outside_workspace,
            show_thoughts,
            repl,
            resume,
            continue_last,
            no_history,
            output_filter,
            final_only,
            quiet_tools,
            rtk,
            no_rtk,
        }) => {
            apply_rtk_preference(rtk, no_rtk);
            let output_filter = resolve_output_filter(output_filter, final_only, quiet_tools);
            let raw_server = server_pos
                .or(server_flag)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing server address (usage: mini_harness connect <host[:port]> or --server <host[:port]>)"
                    )
                })?;
            let server = normalize_server_addr(&raw_server);
            let remote_tls = tls.into_options();
            let guard = WorkspaceGuard::new(cwd, allow_outside_workspace)?;
            let resume_session = resolve_resume_arg(resume, continue_last, guard.root())?;
            let backend_label = backend
                .map(preset_id)
                .map(str::to_owned)
                .or_else(|| role.as_ref().map(|r| format!("role:{r}")))
                .unwrap_or_else(|| "remote-default".to_string());
            let (remote_role, remote_backend_override) =
                resolve_remote_role_and_backend(role, backend)?;
            let use_repl = should_use_repl(repl);
            let interactive = prompt.is_none()
                && (use_repl || (io::stdout().is_terminal() && io::stdin().is_terminal()));
            let default_toolset = if interactive {
                Toolset::Interactive
            } else {
                Toolset::Cli
            };
            let allowed_tools = resolve_allowed_tools(toolset, tools.as_deref(), default_toolset)?;
            let config = HarnessConfig {
                backend: remote_backend_override.unwrap_or(BackendPreset::Agy),
                custom_cmd: None,
                cwd: guard.root().to_path_buf(),
                model,
                reasoning,
                permission: permission.into(),
                allow_agent_tools,
                allow_outside_workspace,
                show_thoughts,
                disable_mcp: false,
                resume_session,
                persist_history: !no_history,
                allowed_tools: Some(allowed_tools),
                account,
                role_fallback: None,
            };
            let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
            let switcher = SessionSwitcher {
                base_config: config,
                remote_addr: Some(server.clone()),
                remote_token: token,
                remote_tls,
                remote_backend_override,
                remote_role,
                events_tx,
                interactive,
            };

            let retry_policy = OneshotQuotaRetry {
                role: None,
                explicit_backend: remote_backend_override.is_some(),
                explicit_model: switcher.base_config.model.is_some(),
                explicit_account: switcher.base_config.account.is_some(),
                explicit_reasoning: switcher.base_config.reasoning.clone(),
            };
            run_interactive_or_oneshot(
                switcher,
                guard,
                events_rx,
                prompt,
                backend_label,
                Some(server),
                show_thoughts,
                use_repl,
                output_filter,
                retry_policy,
            )
            .await
        }
        #[cfg(feature = "client")]
        Some(Commands::Main { server, token, tls }) => {
            mini_harness::main_client::run_main_repl(&server, token, tls.into_options()).await
        }
        #[cfg(feature = "client")]
        Some(Commands::Design {
            brief,
            prompt,
            panel,
            panelists,
            chair,
            read_only,
            max_rounds,
            budget_usd,
            out,
            cwd,
        }) => {
            let args = mini_harness::design::DesignArgs {
                brief: prompt.map_or(brief, |p| vec![p]),
                panel,
                panelists,
                chair,
                read_only,
                max_rounds,
                budget_usd,
                out,
            };
            mini_harness::design::run_design_cli(args, &cwd).await
        }
        #[cfg(feature = "client")]
        Some(Commands::History { cwd, limit }) => print_history_command(cwd, limit),
        #[cfg(feature = "client")]
        Some(Commands::Advise(args)) => run_advise_command(args).await,
        Some(Commands::McpServe {
            root,
            allow_outside_workspace,
            tools,
        }) => {
            let guard = WorkspaceGuard::new(root, allow_outside_workspace)?;
            let tools = expand_mcp_tools(tools)?;
            run_mcp_stdio_server(guard, tools).await
        }
        Some(Commands::McpProxy { connect, tools }) => {
            let tools = expand_mcp_tools(tools)?;
            run_mcp_proxy_stdio_with_tools(&connect, tools).await
        }
        #[cfg(feature = "server")]
        Some(Commands::AdminMcp {
            connect,
            telegram_safe,
            with_ask_human,
        }) => {
            mini_harness::admin::tools::run_admin_mcp_stdio_with_opts(
                &connect,
                mini_harness::admin::tools::AdminMcpOptions {
                    telegram_safe,
                    with_ask_human,
                },
            )
            .await
        }
        #[cfg(feature = "worker")]
        Some(Commands::Worker { args, action }) => {
            if let Some(action) = action {
                return run_worker_action(action);
            }
            let cfg = args.into_config()?;
            let code = run_worker(cfg).await?;
            if code != 0 {
                mini_harness::tools::subagent_pool::shutdown_session_pool().await;
                std::process::exit(code);
            }
            Ok(())
        }
        #[cfg(feature = "client")]
        Some(Commands::Fleet(fleet_cli)) => {
            let code = run_fleet_command(fleet_cli).await;
            if code != 0 {
                mini_harness::tools::subagent_pool::shutdown_session_pool().await;
                std::process::exit(code);
            }
            Ok(())
        }
        #[cfg(feature = "client")]
        Some(Commands::Ui {
            dangerously_skip_permissions,
            args,
        }) => {
            let (skip_permissions, effective_args) = prepare_ui_args(
                args,
                cli.dangerously_skip_permissions,
                dangerously_skip_permissions,
                std::env::args_os(),
            );
            ensure_not_subagent_for_skip_permissions(skip_permissions)?;
            if skip_permissions {
                eprintln!("{DANGEROUSLY_SKIP_PERMISSIONS_WARN}");
            }
            mini_harness::nvim_launcher::run_ui(&effective_args)
        }
        #[cfg(feature = "client")]
        Some(Commands::NvimBridge { args }) => {
            mini_harness::nvim_bridge::run_from_args(&args).await
        }
        #[cfg(feature = "server")]
        Some(Commands::TlsKeygen { out_dir, sans }) => run_tls_keygen(out_dir, sans),
        Some(Commands::Settings { action }) => run_settings_command(action),
        Some(Commands::Role { args }) => run_role_cli(&args),
        #[cfg(any(feature = "client", feature = "server"))]
        Some(Commands::Account { action }) => account_cli::run(action).await,
        Some(Commands::Sessions { action }) => sessions_cli::run(action),
        Some(Commands::Docs { action }) => {
            let code = match action {
                DocsCommand::Check { root, strict } => docs_cli::run_docs_check(&root, strict)?,
            };
            if code != 0 {
                mini_harness::tools::subagent_pool::shutdown_session_pool().await;
                std::process::exit(code);
            }
            Ok(())
        }
        #[cfg(feature = "server")]
        Some(Commands::Update(args)) => update_cli::run(args).await,
        #[cfg(feature = "server")]
        Some(Commands::Version { json }) => update_cli::print_version(json),
        Some(Commands::Tool(tool_cli)) => run_local_tool(tool_cli).await,
        None => {
            #[cfg(feature = "client")]
            {
                let effective_permission = if cli.dangerously_skip_permissions {
                    CliPermission::AutoAll
                } else {
                    cli.permission
                };
                let effective_allow_outside =
                    cli.allow_outside_workspace || cli.dangerously_skip_permissions;
                let guard = WorkspaceGuard::new(cli.cwd, effective_allow_outside)?;
                let net_policy =
                    resolve_local_net_policy(cli.net, cli.dangerously_skip_permissions);
                guard.scope().set_net_policy(net_policy);
                if cli.dangerously_skip_permissions {
                    guard.scope().set_podman_policy(PodmanPolicy::On);
                    eprintln!("{DANGEROUSLY_SKIP_PERMISSIONS_WARN}");
                }
                let resume_session =
                    resolve_resume_arg(cli.resume, cli.continue_last, guard.root())?;
                let settings = load_settings();
                let resolved = if cli.account.as_deref().is_some_and(|a| !a.trim().is_empty()) {
                    resolve_root_target_with(
                        cli.role,
                        cli.backend,
                        cli.cmd.as_deref(),
                        cli.model.as_deref(),
                        cli.reasoning.as_deref(),
                        &settings,
                        roles::local_backend_health,
                    )?
                } else {
                    resolve_root_target_with_eval(
                        cli.role,
                        cli.backend,
                        cli.cmd.as_deref(),
                        cli.model.as_deref(),
                        cli.reasoning.as_deref(),
                        &settings,
                        |b, m, a| roles::local_candidate_eval(&settings, b, m, a),
                    )?
                };
                if let Some(note) = &resolved.note {
                    eprintln!("[role] {note}");
                }
                let use_repl = should_use_repl(cli.repl);
                let interactive = cli.prompt.is_none()
                    && (use_repl || (io::stdout().is_terminal() && io::stdin().is_terminal()));
                let default_toolset = if interactive {
                    Toolset::Interactive
                } else {
                    Toolset::Cli
                };
                let allowed_tools =
                    resolve_allowed_tools(cli.toolset, cli.tools.as_deref(), default_toolset)?;
                let retry_policy = OneshotQuotaRetry {
                    role: cli.role,
                    explicit_backend: cli.backend.is_some(),
                    explicit_model: cli.model.is_some(),
                    explicit_account: cli.account.as_deref().is_some_and(|a| !a.trim().is_empty()),
                    explicit_reasoning: cli.reasoning.clone(),
                };
                let config = HarnessConfig {
                    backend: resolved.backend,
                    custom_cmd: cli.cmd,
                    cwd: guard.root().to_path_buf(),
                    model: resolved.model,
                    reasoning: resolved.reasoning,
                    permission: effective_permission.into(),
                    allow_agent_tools: cli.allow_agent_tools,
                    allow_outside_workspace: effective_allow_outside,
                    show_thoughts: cli.show_thoughts,
                    disable_mcp: cli.no_mcp,
                    resume_session,
                    persist_history: !cli.no_history,
                    allowed_tools: Some(allowed_tools),
                    account: cli.account.or(resolved.account),
                    role_fallback: resolved.role_fallback,
                };
                let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
                let switcher = SessionSwitcher {
                    base_config: config,
                    remote_addr: None,
                    remote_token: None,
                    remote_tls: None,
                    remote_backend_override: None,
                    remote_role: None,
                    events_tx,
                    interactive,
                };
                run_interactive_or_oneshot(
                    switcher,
                    guard,
                    events_rx,
                    cli.prompt,
                    resolved.backend_label,
                    None,
                    cli.show_thoughts,
                    use_repl,
                    cli_output_filter,
                    retry_policy,
                )
                .await
            }
            #[cfg(not(feature = "client"))]
            {
                bail!(
                    "this slim build does not include the interactive client; use `worker` subcommand or rebuild with --features client"
                )
            }
        }
    }
}

#[cfg(feature = "client")]
const DANGEROUSLY_SKIP_PERMISSIONS_WARN: &str = "[warn] --dangerously-skip-permissions active: permission=auto-all, allow_outside=true, net=on, podman=on (accounts hard-deny & secret redaction remain enforced)";

#[cfg(feature = "client")]
fn resolve_local_net_policy(net: Option<CliNetPolicy>, skip_permissions: bool) -> NetPolicy {
    if skip_permissions {
        NetPolicy::On
    } else {
        net.map_or(NetPolicy::Off, Into::into)
    }
}

#[cfg(feature = "client")]
fn check_skip_permissions_depth(skip: bool, depth_env: Option<&str>) -> anyhow::Result<()> {
    if skip
        && depth_env
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|d| d > 0)
    {
        bail!("--dangerously-skip-permissions cannot be enabled by a subagent");
    }
    Ok(())
}

#[cfg(feature = "client")]
fn ensure_not_subagent_for_skip_permissions(skip: bool) -> anyhow::Result<()> {
    let depth_env = std::env::var("MINI_HARNESS_SUBAGENT_DEPTH").ok();
    check_skip_permissions_depth(skip, depth_env.as_deref())
}

#[cfg(feature = "client")]
fn validate_root_skip_permissions(
    cli_skip: bool,
    command: Option<&Commands>,
) -> anyhow::Result<()> {
    if cli_skip && !matches!(command, None | Some(Commands::Ui { .. })) {
        bail!(
            "--dangerously-skip-permissions is only valid for interactive/one-shot agent sessions and `ui`"
        );
    }
    Ok(())
}

#[cfg(feature = "client")]
fn prepare_ui_args(
    args: Vec<String>,
    root_skip: bool,
    ui_skip: bool,
    raw_os_args: impl IntoIterator<Item = std::ffi::OsString>,
) -> (bool, Vec<String>) {
    let mut has_sep = false;
    let (raw_before, after): (Vec<String>, Vec<String>) =
        if let Some(split) = args.iter().position(|a| a == "--") {
            has_sep = true;
            (args[..split].to_vec(), args[split + 1..].to_vec())
        } else if ui_skip {
            // If `ui --dangerously-skip-permissions -- <nvim args>` was invoked, clap consumed
            // `--dangerously-skip-permissions` and `--` before collecting `args`, and
            // `nvim_launcher::restore_separator` only inspects the token right after `ui`.
            let mut raw = raw_os_args.into_iter().skip_while(|a| a != "ui").skip(1);
            for tok in &mut raw {
                if tok == "--dangerously-skip-permissions" {
                    continue;
                }
                if tok == "--" {
                    has_sep = true;
                }
                break;
            }
            if has_sep {
                (Vec::new(), args)
            } else {
                (args, Vec::new())
            }
        } else {
            (args, Vec::new())
        };

    let mut in_args_skip = false;
    let mut bridge_args = Vec::with_capacity(raw_before.len());
    for arg in raw_before {
        if arg == "--dangerously-skip-permissions" {
            in_args_skip = true;
        } else {
            bridge_args.push(arg);
        }
    }

    let skip = root_skip || ui_skip || in_args_skip;
    if skip {
        let mut filtered = Vec::with_capacity(bridge_args.len() + 3);
        let mut iter = bridge_args.into_iter();
        while let Some(arg) = iter.next() {
            if arg == "--permission" {
                let _ = iter.next();
            } else if arg.starts_with("--permission=") || arg == "--allow-outside-workspace" {
                continue;
            } else {
                filtered.push(arg);
            }
        }
        filtered.push("--permission".to_string());
        filtered.push("auto-all".to_string());
        filtered.push("--allow-outside-workspace".to_string());
        bridge_args = filtered;
    }

    if has_sep {
        bridge_args.push("--".to_string());
        bridge_args.extend(after);
    }
    (skip, bridge_args)
}

fn expand_mcp_tools(tools: Option<Vec<String>>) -> anyhow::Result<Option<Vec<String>>> {
    tools
        .map(|raw| parse_harness_tool_spec(&raw.join(",")))
        .transpose()
}

#[cfg(any(feature = "client", feature = "worker"))]
const DEFAULT_SERVER_PORT: u16 = 7878;

#[cfg(any(feature = "client", feature = "worker"))]
fn normalize_server_addr(raw: &str) -> String {
    normalize_port_addr(raw, DEFAULT_SERVER_PORT)
}

#[cfg(any(feature = "client", feature = "worker"))]
fn normalize_port_addr(raw: &str, default_port: u16) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return format!("127.0.0.1:{default_port}");
    }
    // Already bracketed IPv6 with port (`[::1]:7878`) or bare bracketed IPv6 (`[::1]`).
    if trimmed.starts_with('[') {
        if trimmed.contains("]:") {
            return trimmed.to_string();
        }
        return format!("{trimmed}:{default_port}");
    }
    // Unbracketed IPv6 (contains multiple colons) -> bracket and append default port.
    if trimmed.matches(':').count() > 1 {
        return format!("[{trimmed}]:{default_port}");
    }
    // Standard host:port vs bare host/IPv4.
    if trimmed.contains(':') {
        trimmed.to_string()
    } else {
        format!("{trimmed}:{default_port}")
    }
}

#[cfg(feature = "client")]
fn resolve_resume_arg(
    resume: Option<String>,
    continue_last: bool,
    cwd: &Path,
) -> anyhow::Result<Option<String>> {
    if let Some(id) = resume {
        return Ok(Some(id));
    }
    if continue_last {
        let latest = HistoryStore::default_store().latest_session_for_cwd(cwd)?;
        return match latest {
            Some(summary) => Ok(Some(summary.session_id)),
            None => {
                bail!("no saved session found to continue (run without -c to start a new session)")
            }
        };
    }
    Ok(None)
}

#[cfg(feature = "client")]
fn print_history_command(cwd: Option<PathBuf>, limit: usize) -> anyhow::Result<()> {
    let sessions = HistoryStore::default_store().list_sessions(cwd.as_deref(), limit)?;
    if sessions.is_empty() {
        println!("No saved sessions found.");
        return Ok(());
    }
    println!(
        "{:<18}  {:<10}  {:<20}  {:>5}  PREVIEW",
        "SESSION ID", "BACKEND", "MODEL", "TURNS"
    );
    for s in sessions {
        let model = s
            .model
            .as_deref()
            .filter(|m| !m.is_empty())
            .unwrap_or("default");
        let preview = compact_preview(&s.preview, 60);
        println!(
            "{:<18}  {:<10}  {:<20}  {:>5}  {}",
            s.session_id,
            s.backend,
            compact_preview(model, 20),
            s.turn_count,
            preview
        );
    }
    println!("\nResume with: mini_harness -r <session_id>  or  mini_harness -c");
    Ok(())
}

#[cfg(feature = "client")]
fn compact_preview(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = collapsed.chars().take(keep).collect();
    out.push_str("...");
    out
}

#[cfg(feature = "client")]
fn should_use_repl(flag: bool) -> bool {
    if flag {
        return true;
    }
    if std::env::var("MINI_HARNESS_UI")
        .map(|v| v.eq_ignore_ascii_case("repl"))
        .unwrap_or(false)
    {
        return true;
    }
    std::env::var("TERM")
        .map(|v| v.eq_ignore_ascii_case("dumb"))
        .unwrap_or(false)
}

#[cfg(feature = "client")]
fn resolve_output_filter(base: OutputFilter, final_only: bool, quiet_tools: bool) -> OutputFilter {
    if final_only {
        OutputFilter::Final
    } else if quiet_tools {
        OutputFilter::Clean
    } else {
        base
    }
}

#[cfg(feature = "client")]
fn apply_rtk_preference(enable: bool, disable: bool) {
    if enable {
        mini_harness::tools::shell::set_rtk_enabled(true);
    } else if disable {
        mini_harness::tools::shell::set_rtk_enabled(false);
    } else if load_settings().rtk_condense {
        mini_harness::tools::shell::set_rtk_enabled(true);
    }
}

#[cfg(feature = "client")]
struct OneshotQuotaRetry {
    role: Option<SubagentRole>,
    explicit_backend: bool,
    explicit_model: bool,
    explicit_account: bool,
    explicit_reasoning: Option<String>,
}

#[cfg(feature = "client")]
const MAX_ONESHOT_QUOTA_ATTEMPTS: usize = 4;

#[cfg(feature = "client")]
fn pick_failover_role_target<F>(
    role: Option<SubagentRole>,
    explicit_reasoning: Option<&str>,
    settings: &HarnessSettings,
    seen_accounts: &[String],
    eval_with_exclude: F,
) -> Option<(ResolvedCliTarget, Vec<String>)>
where
    F: Fn(
        &str,
        Option<&str>,
        Option<&str>,
        &[String],
    ) -> mini_harness::accounts::CandidateQuotaEval,
{
    // 1. Prefer a DIFFERENT healthy/usable account outside `seen_accounts` first.
    if !seen_accounts.is_empty()
        && let Ok(resolved) = resolve_root_target_with_eval(
            role,
            None,
            None,
            None,
            explicit_reasoning,
            settings,
            |b, m, a| eval_with_exclude(b, m, a, seen_accounts),
        )
    {
        let eval = eval_with_exclude(
            preset_id(resolved.backend),
            resolved.model.as_deref(),
            resolved.account.as_deref(),
            seen_accounts,
        );
        if eval.tier.is_usable() {
            return Some((resolved, seen_accounts.to_vec()));
        }
    }
    // 2. Fallback: no other healthy account exists; re-evaluate without account exclusion
    // (the hit `(account, quota_group)` remains marked session-exhausted).
    let resolved = resolve_root_target_with_eval(
        role,
        None,
        None,
        None,
        explicit_reasoning,
        settings,
        |b, m, a| eval_with_exclude(b, m, a, &[]),
    )
    .ok()?;
    let eval = eval_with_exclude(
        preset_id(resolved.backend),
        resolved.model.as_deref(),
        resolved.account.as_deref(),
        &[],
    );
    eval.tier.is_usable().then_some((resolved, Vec::new()))
}

#[cfg(feature = "client")]
#[allow(clippy::too_many_arguments)]
async fn run_oneshot_with_quota_failover(
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    prompt_text: String,
    remote_addr: Option<&str>,
    show_thoughts: bool,
    output_filter: OutputFilter,
    retry: OneshotQuotaRetry,
) -> anyhow::Result<()> {
    let mut cfg = switcher.base_config.clone();
    let mut seen_accounts: Vec<String> = Vec::new();
    let mut retry_exclude: Vec<String> = Vec::new();
    let mut seen_targets: Vec<(BackendPreset, Option<String>, Option<String>)> = Vec::new();
    let mut attempt = 0usize;
    let mut last_quota_err: Option<anyhow::Error> = None;

    loop {
        // Each one-shot attempt needs its own channel so `switcher.events_tx` never keeps `ev_rx`
        // open after `session` drops (otherwise `run_oneshot` hangs awaiting `event_task`).
        let (tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut session = match mini_harness::accounts::with_excluded_accounts(
            retry_exclude.clone(),
            switcher.connect_initial_with_events(guard, &cfg, tx),
        )
        .await
        {
            Ok(s) => s,
            Err(connect_err) => {
                if attempt > 0
                    && client::session::is_account_pool_exhausted_error(&connect_err)
                    && let Some(quota_err) = last_quota_err.take()
                {
                    return Err(quota_err);
                }
                return Err(connect_err);
            }
        };
        let used_account = session.account();
        if attempt > 0
            && let Some(ref acct) = used_account
            && ((remote_addr.is_some() && seen_accounts.iter().any(|a| a == acct))
                || (remote_addr.is_none() && retry_exclude.iter().any(|a| a == acct)))
        {
            session.shutdown().await;
            if let Some(quota_err) = last_quota_err.take() {
                return Err(quota_err);
            }
        }
        if remote_addr.is_some() {
            emit_remote_oneshot_status(&session, output_filter).await;
        }
        let used_backend = session.backend().to_string();
        let res = run_oneshot(
            session,
            ev_rx,
            prompt_text.clone(),
            show_thoughts,
            output_filter,
        )
        .await;
        let err = match res {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        let Some(in_band) = err.downcast_ref::<mini_harness::accounts::InBandQuotaError>() else {
            return Err(err);
        };
        attempt += 1;
        if cfg.custom_cmd.is_some()
            || retry.explicit_account
            || attempt >= MAX_ONESHOT_QUOTA_ATTEMPTS
        {
            return Err(err);
        }
        let failed_account = in_band.account.clone().or(used_account);
        if let Some(ref acct) = failed_account
            && !seen_accounts.iter().any(|a| a == acct)
        {
            seen_accounts.push(acct.clone());
        }
        seen_targets.push((cfg.backend, cfg.model.clone(), failed_account.clone()));

        if remote_addr.is_some() {
            // Remote server already recorded the cooldown; reconnect to pick next account/candidate.
            eprintln!(
                "[quota] {used_backend} hit quota ({}); retrying on next eligible remote account/candidate...",
                in_band.warning
            );
            last_quota_err = Some(err);
            continue;
        }

        if let (Some(acct), Some(family), Ok(store)) = (
            failed_account.as_deref(),
            mini_harness::accounts::AccountBackend::from_preset(cfg.backend),
            mini_harness::accounts::AccountStore::open_for_runtime(),
        ) {
            mini_harness::accounts::mark_session_quota_group_exhausted(
                &store,
                acct,
                family,
                cfg.model.as_deref(),
                mini_harness::accounts::parse_reset_time_now(&in_band.warning),
            );
        }

        let mut next_cfg = cfg.clone();
        let mut next_exclude = seen_accounts.clone();
        if retry.role.is_some()
            && cfg.resume_session.is_none()
            && !retry.explicit_backend
            && !retry.explicit_model
        {
            let settings = load_settings();
            let Some((resolved, chosen_exclude)) = pick_failover_role_target(
                retry.role,
                retry.explicit_reasoning.as_deref(),
                &settings,
                &seen_accounts,
                |b, m, a, ex| roles::local_candidate_eval_excluding(&settings, b, m, a, ex),
            ) else {
                return Err(err);
            };
            next_cfg.backend = resolved.backend;
            next_cfg.model = resolved.model;
            next_cfg.reasoning = resolved.reasoning;
            next_cfg.account = resolved.account;
            next_cfg.role_fallback = resolved.role_fallback;
            next_exclude = chosen_exclude;
        }

        let same_target = next_cfg.backend == cfg.backend && next_cfg.model == cfg.model;
        if same_target {
            if failed_account.is_none()
                || next_cfg
                    .account
                    .as_deref()
                    .is_some_and(|a| seen_accounts.iter().any(|s| s == a))
            {
                return Err(err);
            }
            if next_cfg.account.is_none() {
                let has_other_account = mini_harness::accounts::AccountStore::open_for_runtime()
                    .ok()
                    .is_some_and(|store| {
                        client::session::local_has_eligible_account_outside(
                            &store,
                            &next_cfg,
                            &seen_accounts,
                        )
                    });
                if !has_other_account {
                    return Err(err);
                }
                next_exclude = seen_accounts.clone();
            }
        } else if seen_targets.iter().any(|(b, m, a)| {
            *b == next_cfg.backend
                && *m == next_cfg.model
                && (*a == next_cfg.account || next_cfg.account.is_none())
        }) {
            return Err(err);
        }

        eprintln!(
            "[quota] {used_backend}/{} hit quota; retrying on {}/{}...",
            cfg.model.as_deref().unwrap_or("default"),
            next_cfg.backend,
            next_cfg.model.as_deref().unwrap_or("default"),
        );
        last_quota_err = Some(err);
        retry_exclude = next_exclude;
        cfg = next_cfg;
    }
}

#[cfg(feature = "client")]
#[allow(clippy::too_many_arguments)]
async fn run_interactive_or_oneshot(
    switcher: SessionSwitcher,
    guard: WorkspaceGuard,
    events: tokio::sync::mpsc::UnboundedReceiver<mini_harness::acp::callbacks::HarnessEvent>,
    prompt: Option<String>,
    backend_label: String,
    remote_addr: Option<String>,
    show_thoughts: bool,
    use_repl: bool,
    output_filter: OutputFilter,
    retry: OneshotQuotaRetry,
) -> anyhow::Result<()> {
    if let Some(prompt_text) = prompt {
        drop(events);
        return run_oneshot_with_quota_failover(
            &switcher,
            &guard,
            prompt_text,
            remote_addr.as_deref(),
            show_thoughts,
            output_filter,
            retry,
        )
        .await;
    }

    if use_repl || (io::stdout().is_terminal() && io::stdin().is_terminal()) {
        return run_repl(
            None,
            switcher,
            guard,
            events,
            backend_label,
            remote_addr,
            show_thoughts,
        )
        .await;
    }

    drop(events);
    let mut stdin_prompt = String::new();
    io::stdin()
        .read_to_string(&mut stdin_prompt)
        .context("Failed to read prompt from stdin")?;
    if stdin_prompt.trim().is_empty() {
        bail!("No prompt provided (use --prompt, --repl, pipe stdin, or run in a TTY)");
    }
    run_oneshot_with_quota_failover(
        &switcher,
        &guard,
        stdin_prompt,
        remote_addr.as_deref(),
        show_thoughts,
        output_filter,
        retry,
    )
    .await
}

async fn run_local_tool(tool_cli: ToolCli) -> anyhow::Result<()> {
    let guard = WorkspaceGuard::new(tool_cli.cwd, tool_cli.allow_outside_workspace)?;
    let output = match tool_cli.subcommand {
        ToolSubcommand::Workspace(command) => {
            use harness_core::tools::{WorkspaceSurface, execute_workspace_tool};

            let request = command.into_request()?;
            let result = execute_workspace_tool(
                WorkspaceSurface::Cli,
                &guard,
                request.name,
                request.arguments,
            )
            .await;
            if result.is_error {
                anyhow::bail!("{}", result.output);
            }
            result.output
        }
        ToolSubcommand::Subagent {
            backend,
            role,
            model,
            reasoning,
            permission,
            cmd,
            worker,
            advisor,
            advisor_model,
            prompt,
        } => {
            let (advisor_backend, advisor_model) = match advisor_model.as_deref() {
                Some(spec) => parse_model_spec(spec),
                None => (None, None),
            };
            run_subagent(
                &guard,
                SubagentArgs {
                    backend: backend.or_else(|| role.is_none().then(|| "gemini".to_string())),
                    role,
                    prompt: prompt.join(" "),
                    model,
                    reasoning,
                    cwd: None,
                    permission,
                    timeout_ms: None,
                    allow_agent_tools: None,
                    cmd,
                    action: None,
                    resume_session: None,
                    background: None,
                    job_id: None,
                    dry_run: None,
                    worker,
                    advisor: advisor.then_some(true),
                    advisor_backend,
                    advisor_model,
                    advisor_role: None,
                    advisor_max_calls: None,
                    request_id: None,
                    scope_grants: None,
                    account: None,
                    account_policy: None,
                    mode: None,
                },
            )
            .await?
        }
    };
    println!("{output}");
    Ok(())
}

#[cfg(feature = "client")]
fn run_fleet_login(
    server: Option<String>,
    token: Option<String>,
    profile: Option<String>,
    tls: Option<TlsClientOptions>,
    token_file: Option<PathBuf>,
    ca_cert: Option<PathBuf>,
    set_default: bool,
) -> i32 {
    let Some(server) = server.filter(|s| !s.trim().is_empty()) else {
        eprintln!("fleet login requires --server <host[:port]>");
        return EXIT_CTL_ERR;
    };
    let token = match token_file {
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    eprintln!("token file {} is empty", path.display());
                    return EXIT_CTL_ERR;
                }
                Some(trimmed)
            }
            Err(err) => {
                eprintln!("failed to read token file {}: {err}", path.display());
                return EXIT_CTL_ERR;
            }
        },
        None => token,
    };
    let name = profile.unwrap_or_else(|| "default".to_string());
    let mut saved = FleetProfile::new(normalize_server_addr(&server), token);
    saved.ca_cert = ca_cert.or_else(|| tls.as_ref().and_then(|t| t.ca_cert.clone()));
    saved.tls = tls.as_ref().is_some_and(TlsClientOptions::is_enabled) || saved.ca_cert.is_some();
    saved.tls_insecure = tls.as_ref().is_some_and(|t| t.insecure_skip_verify);
    match upsert_profile(&default_profiles_path(), &name, saved, set_default) {
        Ok(store) => {
            println!(
                "logged in to {} as profile {} ({} profile{})",
                normalize_server_addr(&server),
                name,
                store.profile_names().len(),
                if store.profile_names().len() == 1 {
                    ""
                } else {
                    "s"
                }
            );
            if store.default.as_deref() == Some(name.as_str()) {
                println!("default profile: {name}");
            }
            println!("saved to {}", default_profiles_path().display());
            0
        }
        Err(err) => {
            eprintln!("failed to save fleet profile: {err:#}");
            EXIT_CTL_ERR
        }
    }
}

#[cfg(feature = "client")]
fn print_fleet_profiles() -> i32 {
    match load_profiles(&default_profiles_path()) {
        Ok(store) if store.profiles.is_empty() => {
            println!("No fleet profiles saved.");
            println!(
                "Log in with: mini_harness fleet login --server <host[:port]> --token <ctl-token>"
            );
            0
        }
        Ok(store) => {
            println!("Fleet profiles ({}):", default_profiles_path().display());
            for (name, profile) in &store.profiles {
                let marker = if store.default.as_deref() == Some(name.as_str()) {
                    "*"
                } else {
                    " "
                };
                let tls = if profile.tls || profile.ca_cert.is_some() {
                    " tls"
                } else {
                    ""
                };
                println!(
                    " {marker} {name:<16} {}{} {}",
                    profile.server,
                    tls,
                    if profile.token.is_some() {
                        "token"
                    } else {
                        "no-token"
                    }
                );
            }
            0
        }
        Err(err) => {
            eprintln!("failed to read fleet profiles: {err:#}");
            EXIT_CTL_ERR
        }
    }
}

#[cfg(feature = "client")]
fn run_fleet_logout(profile: Option<String>) -> i32 {
    let path = default_profiles_path();
    let store = match load_profiles(&path) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("failed to read fleet profiles: {err:#}");
            return EXIT_CTL_ERR;
        }
    };
    let Some(name) = profile.or_else(|| store.default.clone()) else {
        eprintln!("no fleet profile selected (pass --profile <name>)");
        return EXIT_CTL_ERR;
    };
    match remove_profile(&path, &name) {
        Ok(true) => {
            println!("removed fleet profile {name}");
            0
        }
        Ok(false) => {
            eprintln!("unknown fleet profile {name}");
            EXIT_CTL_ERR
        }
        Err(err) => {
            eprintln!("failed to remove fleet profile: {err:#}");
            EXIT_CTL_ERR
        }
    }
}

#[cfg(feature = "client")]
async fn run_fleet_command(fleet_cli: FleetCli) -> i32 {
    let FleetCli {
        server,
        token,
        profile,
        tls,
        subcommand,
    } = fleet_cli;
    let tls = tls.into_options();
    let subcommand = match subcommand {
        FleetSubcommand::Login {
            token_file,
            ca_cert,
            set_default,
        } => {
            return run_fleet_login(
                server,
                token,
                profile,
                tls,
                token_file,
                ca_cert,
                set_default,
            );
        }
        FleetSubcommand::Profiles => return print_fleet_profiles(),
        FleetSubcommand::Logout => return run_fleet_logout(profile),
        other => other,
    };
    let resolved = match resolve_connection(
        &default_profiles_path(),
        server,
        token,
        tls,
        profile.as_deref(),
    ) {
        Ok(connection) => connection,
        Err(err) => {
            eprintln!("{err:#}");
            return EXIT_CTL_ERR;
        }
    };
    let server = normalize_server_addr(&resolved.server);
    let token = resolved.token;
    let tls = resolved.tls;
    match subcommand {
        FleetSubcommand::List { selector, json } => {
            run_fleet_list(&server, token, tls, selector, json).await
        }
        FleetSubcommand::Exec {
            selector,
            timeout,
            parallel,
            cwd,
            format,
            command,
        } => {
            let dur = match parse_duration_arg(&timeout) {
                Ok(d) => d,
                Err(err) => {
                    eprintln!("invalid --timeout: {err:#}");
                    return EXIT_CTL_ERR;
                }
            };
            let timeout_ms = u64::try_from(dur.as_millis()).unwrap_or(u64::MAX);
            run_fleet_exec(
                &server,
                token,
                tls,
                selector,
                command.join(" "),
                cwd,
                timeout_ms,
                parallel,
                format.into(),
            )
            .await
        }
        FleetSubcommand::Tool {
            selector,
            name,
            args,
            args_file,
            timeout,
            parallel,
            format,
        } => {
            let dur = match parse_duration_arg(&timeout) {
                Ok(d) => d,
                Err(err) => {
                    eprintln!("invalid --timeout: {err:#}");
                    return EXIT_CTL_ERR;
                }
            };
            let timeout_ms = u64::try_from(dur.as_millis()).unwrap_or(u64::MAX);
            let arguments: serde_json::Value = if let Some(raw) = args {
                match serde_json::from_str(&raw) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("invalid --args JSON: {err}");
                        return EXIT_CTL_ERR;
                    }
                }
            } else if let Some(path) = args_file {
                let raw = match std::fs::read_to_string(&path) {
                    Ok(s) => s,
                    Err(err) => {
                        eprintln!("failed to read --args-file {}: {err}", path.display());
                        return EXIT_CTL_ERR;
                    }
                };
                match serde_json::from_str(&raw) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("invalid JSON in {}: {err}", path.display());
                        return EXIT_CTL_ERR;
                    }
                }
            } else {
                serde_json::json!({})
            };
            run_fleet_tool(
                &server,
                token,
                tls,
                selector,
                name,
                arguments,
                timeout_ms,
                parallel,
                format.into(),
            )
            .await
        }
        FleetSubcommand::Prompt {
            selector,
            prompt,
            backend,
            model,
            reasoning,
            timeout,
            queue,
            show_thoughts,
            json,
            advisor,
            advisor_model,
            advisor_max_calls,
            resume_session,
        } => {
            let prompt_text = match prompt {
                Some(p) => p,
                None => {
                    let mut buf = String::new();
                    if let Err(err) = io::stdin().read_to_string(&mut buf) {
                        eprintln!("failed to read prompt from stdin: {err}");
                        return EXIT_CTL_ERR;
                    }
                    if buf.trim().is_empty() {
                        eprintln!("no prompt provided (use --prompt/-p or pipe stdin)");
                        return EXIT_CTL_ERR;
                    }
                    buf
                }
            };
            let timeout_dur = match parse_duration_arg(&timeout) {
                Ok(d) => d,
                Err(err) => {
                    eprintln!("invalid --timeout: {err:#}");
                    return EXIT_CTL_ERR;
                }
            };
            let queue_dur = match parse_duration_arg(&queue) {
                Ok(d) => d,
                Err(err) => {
                    eprintln!("invalid --queue: {err:#}");
                    return EXIT_CTL_ERR;
                }
            };
            let advisor_opt = if advisor || advisor_model.is_some() {
                let settings = load_settings();
                let (adv_backend, adv_model) = match advisor_model.as_deref() {
                    Some(spec) => {
                        let (b, m) = parse_model_spec(spec);
                        if b.is_none() && m.is_none() {
                            (settings.advisor_backend, settings.advisor_model)
                        } else {
                            (b, m)
                        }
                    }
                    None => (settings.advisor_backend, settings.advisor_model),
                };
                let defaults = adv_backend
                    .as_deref()
                    .and_then(|b| parse_backend_name(b).ok())
                    .filter(|b| *b == BackendPreset::Codex)
                    .map(mini_harness::settings::advisor_defaults)
                    .unwrap_or_default();
                Some(AdvisorPolicy {
                    enabled: true,
                    backend: adv_backend,
                    model: adv_model.or(defaults.0),
                    reasoning: settings.advisor_reasoning.or(defaults.1),
                    max_calls: advisor_max_calls.clamp(1, 5),
                })
            } else {
                None
            };
            run_fleet_prompt(
                &server,
                token,
                tls,
                selector,
                prompt_text,
                backend,
                model,
                reasoning,
                timeout_dur.as_secs(),
                queue_dur.as_secs(),
                show_thoughts,
                json,
                advisor_opt,
                resume_session,
            )
            .await
        }
        FleetSubcommand::Cancel { task_id } => run_fleet_cancel(&server, token, tls, task_id).await,
        FleetSubcommand::Forward {
            worker,
            remote_port,
            local,
        } => run_fleet_forward(&server, token, tls, worker, remote_port, local).await,
        FleetSubcommand::Ls { worker, path, json } => {
            run_fleet_ls(&server, token, tls, worker, path, json).await
        }
        FleetSubcommand::Cp {
            src,
            dst,
            overwrite,
            mkdir,
        } => run_fleet_cp(&server, token, tls, src, dst, overwrite, mkdir).await,
        FleetSubcommand::Pull {
            remote,
            local,
            force,
        } => run_fleet_pull(&server, token, tls, remote, local, force).await,
        FleetSubcommand::Push {
            local,
            remote,
            overwrite,
            mkdir,
            mode,
        } => run_fleet_push(&server, token, tls, local, remote, overwrite, mkdir, mode).await,
        FleetSubcommand::Login { .. } | FleetSubcommand::Profiles | FleetSubcommand::Logout => {
            unreachable!("handled before connection resolution")
        }
    }
}

#[cfg(feature = "worker")]
fn run_worker_action(action: WorkerSubcommand) -> anyhow::Result<()> {
    match action {
        WorkerSubcommand::PolicyKeygen(args) => mini_harness::worker_policy_cli::keygen(args),
        WorkerSubcommand::PolicySign(args) => mini_harness::worker_policy_cli::sign(args),
        WorkerSubcommand::AccessLog(args) => mini_harness::worker_cli::print_access_log(args),
        WorkerSubcommand::Install(args) => {
            let report = mini_harness::worker_install::install(args)?;
            println!("mini_harness worker install ({})", report.profile);
            println!("  binary: {}", report.binary_path.display());
            println!("  unit:   {}", report.unit_path.display());
            println!("  token:  {}", report.token_path.display());
            println!("  identity: {}", report.identity_path.display());
            println!();
            print!("{}", report.unit);
            println!();
            for step in mini_harness::worker_install::post_install_steps(&report) {
                println!("next: {step}");
            }
            if !report.wrote {
                println!("(dry run: nothing was written)");
            }
            Ok(())
        }
        WorkerSubcommand::Uninstall(args) => {
            let report = mini_harness::worker_install::uninstall(args)?;
            for path in &report.removed {
                println!("removed {}", path.display());
            }
            for path in &report.missing {
                println!("missing {}", path.display());
            }
            if !report.wrote {
                println!("(dry run: nothing was removed)");
            }
            Ok(())
        }
    }
}

#[cfg(feature = "server")]
fn run_tls_keygen(out_dir: PathBuf, sans: Vec<String>) -> anyhow::Result<()> {
    let cert_path = out_dir.join("server.crt");
    let key_path = out_dir.join("server.key");
    generate_self_signed_cert(&sans, &cert_path, &key_path)?;

    let display_sans = if sans.is_empty() {
        "localhost, 127.0.0.1".to_string()
    } else {
        sans.join(", ")
    };

    println!("Generated self-signed TLS certificate and key (SANs: {display_sans}):");
    println!("  Certificate: {}", cert_path.display());
    println!("  Private key: {}", key_path.display());
    println!("\nExample usage:");
    println!(
        "  mini_harness serve --listen 0.0.0.0:7878 --tls-cert {} --tls-key {}",
        cert_path.display(),
        key_path.display()
    );
    println!(
        "  mini_harness connect 127.0.0.1:7878 --tls-ca {}",
        cert_path.display()
    );
    println!(
        "  mini_harness worker 127.0.0.1:7878 --tls-ca {}",
        cert_path.display()
    );
    println!(
        "  mini_harness fleet -s 127.0.0.1:7878 --tls-ca {} list",
        cert_path.display()
    );
    Ok(())
}

fn run_role_cli(args: &[String]) -> anyhow::Result<()> {
    let settings = if cfg!(test) {
        HarnessSettings::default()
    } else {
        load_settings()
    };
    if args.is_empty() {
        let loaded = if cfg!(test) {
            mini_harness::settings::load_role_candidates_from(None, &settings)
        } else {
            mini_harness::settings::load_effective_role_candidates(&settings)
        };
        let store = if cfg!(test) {
            None
        } else {
            mini_harness::accounts::AccountStore::open_default().ok()
        };
        let report = roles::format_role_candidates_report_with_eval(
            &settings,
            &loaded,
            |backend, model, acct| {
                roles::candidate_eval_in_store(store.as_ref(), &settings, backend, model, acct)
            },
        );
        print!("{report}");
        return Ok(());
    }
    let joined = args.join(" ");
    let is_read_only = args.len() == 2 && args[1].eq_ignore_ascii_case("list");
    if !is_read_only && mini_harness::tools::subagent::current_depth_from_env() > 0 {
        bail!("role candidate mutations are human-only; refusing inside a subagent");
    }
    if cfg!(test) {
        bail!("role CLI mutations are disabled in unit tests");
    }
    if mini_harness::settings::is_role_candidate_list_subcommand(&joined) {
        let rc_path = mini_harness::settings::default_role_candidates_path();
        let (msg, wrote) = mini_harness::settings::apply_role_candidates_file_command(
            &rc_path, &settings, &joined,
        )?;
        if wrote {
            println!("{msg} (saved to {})", rc_path.display());
        } else {
            println!("{msg}");
        }
        return Ok(());
    }
    let mut settings = settings;
    let msg = mini_harness::settings::apply_role_command(&mut settings, &joined)?;
    let path = save_settings(&settings)?;
    println!("{msg} (saved to {})", path.display());
    Ok(())
}

fn run_settings_command(action: Option<SettingsSubcommand>) -> anyhow::Result<()> {
    match action.unwrap_or(SettingsSubcommand::Show) {
        SettingsSubcommand::Show => {
            let path = default_settings_path();
            let settings = load_settings();
            println!("Settings file: {}", path.display());
            println!(
                "  compact_model: {}",
                format_compact_model_setting(&settings)
            );
            println!(
                "  compact_reasoning: {}",
                settings
                    .compact_reasoning
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("<default>")
            );
            println!(
                "  advisor_model: {}",
                format_advisor_model_setting(&settings)
            );
            for line in mini_harness::settings::format_replay_settings(&settings) {
                println!("  {line}");
            }
            for line in mini_harness::settings::format_subagent_settings(&settings) {
                println!("  {line}");
            }
            if let Some(backend) = settings.default_backend.as_deref() {
                println!("  default_backend: {backend}");
            }
            if let Some(model) = settings.default_model.as_deref() {
                println!("  default_model: {model}");
            }
            if let Some(reasoning) = settings.default_reasoning.as_deref() {
                println!("  default_reasoning: {reasoning}");
            }
        }
        SettingsSubcommand::CompactModel { spec } => {
            let mut settings = load_settings();
            let (backend, model) = parse_model_spec(&spec);
            settings.compact_backend = backend;
            settings.compact_model = model;
            let path = save_settings(&settings)?;
            println!(
                "Updated compact model to {} (saved to {})",
                format_compact_model_setting(&settings),
                path.display()
            );
        }
        SettingsSubcommand::CompactReasoning { level } => {
            let mut settings = load_settings();
            let trimmed = level.trim();
            settings.compact_reasoning = if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "default" | "none" | "clear" | "reset"
                ) {
                None
            } else {
                Some(trimmed.to_string())
            };
            let path = save_settings(&settings)?;
            println!(
                "Updated compact reasoning to {} (saved to {})",
                settings.compact_reasoning.as_deref().unwrap_or("<default>"),
                path.display()
            );
        }
        SettingsSubcommand::AdvisorModel { spec } => {
            let mut settings = load_settings();
            let (backend, model) = parse_model_spec(&spec);
            settings.advisor_backend = backend;
            settings.advisor_model = model;
            let path = save_settings(&settings)?;
            println!(
                "Updated advisor model to {} (saved to {})",
                format_advisor_model_setting(&settings),
                path.display()
            );
        }
        SettingsSubcommand::Reset => {
            let settings = HarnessSettings::default();
            let path = save_settings(&settings)?;
            println!("Reset settings to defaults (saved to {})", path.display());
        }
    }
    Ok(())
}

#[cfg(feature = "client")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedCliTarget {
    backend: BackendPreset,
    backend_label: String,
    model: Option<String>,
    reasoning: Option<String>,
    account: Option<String>,
    role_fallback: Option<String>,
    note: Option<String>,
}

#[cfg(feature = "client")]
fn resolve_root_target_with<F>(
    role: Option<SubagentRole>,
    backend: Option<BackendPreset>,
    cmd: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    settings: &HarnessSettings,
    health: F,
) -> anyhow::Result<ResolvedCliTarget>
where
    F: Fn(&str) -> BackendHealth,
{
    resolve_root_target_inner(
        role,
        backend,
        cmd,
        model,
        reasoning,
        settings,
        |b, _, _| health(b),
        false,
    )
}

#[cfg(feature = "client")]
fn resolve_root_target_with_eval<F>(
    role: Option<SubagentRole>,
    backend: Option<BackendPreset>,
    cmd: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    settings: &HarnessSettings,
    candidate_eval: F,
) -> anyhow::Result<ResolvedCliTarget>
where
    F: Fn(&str, Option<&str>, Option<&str>) -> mini_harness::accounts::CandidateQuotaEval,
{
    resolve_root_target_inner_eval(
        role,
        backend,
        cmd,
        model,
        reasoning,
        settings,
        candidate_eval,
        true,
    )
}

#[cfg(feature = "client")]
#[allow(dead_code)]
fn resolve_root_target_with_candidates<F>(
    role: Option<SubagentRole>,
    backend: Option<BackendPreset>,
    cmd: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    settings: &HarnessSettings,
    candidate_health: F,
) -> anyhow::Result<ResolvedCliTarget>
where
    F: Fn(&str, Option<&str>, Option<&str>) -> BackendHealth,
{
    resolve_root_target_inner_eval(
        role,
        backend,
        cmd,
        model,
        reasoning,
        settings,
        |b, m, a| roles::eval_from_backend_health(b, m, candidate_health(b, m, a)),
        true,
    )
}

#[cfg(feature = "client")]
#[allow(clippy::too_many_arguments)]
fn resolve_root_target_inner<F>(
    role: Option<SubagentRole>,
    backend: Option<BackendPreset>,
    cmd: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    settings: &HarnessSettings,
    candidate_health: F,
    use_default_candidates: bool,
) -> anyhow::Result<ResolvedCliTarget>
where
    F: Fn(&str, Option<&str>, Option<&str>) -> BackendHealth,
{
    resolve_root_target_inner_eval(
        role,
        backend,
        cmd,
        model,
        reasoning,
        settings,
        |b, m, a| roles::eval_from_backend_health(b, m, candidate_health(b, m, a)),
        use_default_candidates,
    )
}

#[cfg(feature = "client")]
#[allow(clippy::too_many_arguments)]
fn resolve_root_target_inner_eval<F>(
    role: Option<SubagentRole>,
    backend: Option<BackendPreset>,
    cmd: Option<&str>,
    model: Option<&str>,
    reasoning: Option<&str>,
    settings: &HarnessSettings,
    candidate_eval: F,
    use_default_candidates: bool,
) -> anyhow::Result<ResolvedCliTarget>
where
    F: Fn(&str, Option<&str>, Option<&str>) -> mini_harness::accounts::CandidateQuotaEval,
{
    let Some(role) = role else {
        let chosen = backend.unwrap_or(BackendPreset::Agy);
        // A command override must still apply the Codex session mode.
        let (effective_backend, backend_label) = match (chosen, cmd) {
            (BackendPreset::Codex, _) => (chosen, preset_id(chosen).to_string()),
            (_, Some(command)) => (BackendPreset::Custom, format!("custom:{command}")),
            (_, None) => (chosen, preset_id(chosen).to_string()),
        };
        return Ok(ResolvedCliTarget {
            backend: effective_backend,
            backend_label,
            model: model.map(str::to_string),
            reasoning: reasoning.map(str::to_string),
            account: None,
            role_fallback: None,
            note: None,
        });
    };

    let loaded = if cfg!(test) {
        mini_harness::settings::load_role_candidates_from(None, settings)
    } else {
        mini_harness::settings::load_effective_role_candidates(settings)
    };
    let selection = if use_default_candidates {
        roles::resolve_role_with_loaded_eval(
            Some(role.as_str()),
            backend.map(preset_id),
            model,
            reasoning,
            cmd.is_some(),
            settings,
            &loaded,
            candidate_eval,
        )?
    } else {
        roles::resolve_role_with_loaded(
            Some(role.as_str()),
            backend.map(preset_id),
            model,
            reasoning,
            cmd.is_some(),
            settings,
            &loaded,
            |b| match candidate_eval(b, None, None).tier {
                mini_harness::accounts::CandidateTier::Missing => BackendHealth::Missing,
                mini_harness::accounts::CandidateTier::Unavailable => {
                    BackendHealth::Degraded("unavailable".to_string())
                }
                _ => BackendHealth::Ready,
            },
        )?
    };
    let effective_backend = match (backend, selection.note.is_none()) {
        (Some(explicit), true) => explicit.into(),
        _ => parse_backend_name(selection.backend.as_deref().unwrap_or("agy"))?,
    };
    let backend_label = effective_backend.to_string();
    let role_fallback =
        (selection.model_source != ModelSource::Explicit).then(|| selection.role.clone());
    Ok(ResolvedCliTarget {
        backend: effective_backend,
        backend_label,
        model: selection.model,
        reasoning: selection.reasoning,
        account: selection.account,
        role_fallback,
        note: selection.note,
    })
}

#[cfg(feature = "client")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdviseTarget {
    backend: BackendPreset,
    model: Option<String>,
}

#[cfg(feature = "client")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedAdviseTarget {
    target: AdviseTarget,
    reasoning: Option<String>,
    role_fallback: Option<String>,
}

#[cfg(feature = "client")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedAdvisePlan {
    targets: Vec<ResolvedAdviseTarget>,
    note: Option<String>,
}

#[cfg(feature = "client")]
fn parse_explicit_advise_model(
    cli_backend: Option<BackendPreset>,
    cli_model: Option<&str>,
) -> anyhow::Result<(Option<BackendPreset>, Option<String>)> {
    let Some(raw) = cli_model else {
        return Ok((cli_backend, None));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("model specification cannot be empty");
    }
    if let Some((lhs, _)) = trimmed.split_once('/') {
        if cli_backend == Some(BackendPreset::OpenCode) && parse_backend_name(lhs).is_err() {
            return Ok((cli_backend, Some(trimmed.to_string())));
        }
        let parsed = parse_advise_target(cli_backend, Some(trimmed), BackendPreset::Agy)?;
        return Ok((Some(parsed.backend), parsed.model));
    }
    Ok((cli_backend, Some(trimmed.to_string())))
}

#[cfg(feature = "client")]
#[allow(clippy::too_many_arguments)]
fn resolve_advise_plan_with<F>(
    role: Option<SubagentRole>,
    cli_backend: Option<BackendPreset>,
    cli_model: Option<&str>,
    cli_reasoning: Option<&str>,
    cli_fallback: &[String],
    has_custom_cmd: bool,
    settings: &HarnessSettings,
    health: F,
) -> anyhow::Result<ResolvedAdvisePlan>
where
    F: Fn(&str) -> BackendHealth + Copy,
{
    let explicit_reasoning = cli_reasoning
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let Some(role) = role else {
        let primary =
            resolve_primary_advise_target(cli_backend, cli_model, has_custom_cmd, settings)?;
        let resolve = |mut target: AdviseTarget| {
            let reasoning = if target.backend == BackendPreset::Codex {
                let (model, effort) = mini_harness::settings::advisor_defaults(target.backend);
                target.model = target.model.or(model);
                explicit_reasoning
                    .clone()
                    .or_else(|| settings.advisor_reasoning.clone())
                    .or(effort)
            } else if cli_reasoning.is_some() {
                explicit_reasoning.clone()
            } else {
                Some("high".to_string())
            };
            ResolvedAdviseTarget {
                target,
                reasoning,
                role_fallback: None,
            }
        };
        let mut targets = Vec::with_capacity(1 + cli_fallback.len());
        let backend = primary.backend;
        targets.push(resolve(primary));
        for raw in cli_fallback {
            targets.push(resolve(parse_fallback_target(raw, backend)?));
        }
        return Ok(ResolvedAdvisePlan {
            targets,
            note: None,
        });
    };

    let (explicit_backend, explicit_model) = parse_explicit_advise_model(cli_backend, cli_model)?;
    let explicit_backend_str = explicit_backend.map(|b| b.to_string());
    let loaded = if cfg!(test) {
        mini_harness::settings::load_role_candidates_from(None, settings)
    } else {
        mini_harness::settings::load_effective_role_candidates(settings)
    };
    let selection = roles::resolve_role_with_loaded(
        Some(role.as_str()),
        explicit_backend_str.as_deref(),
        explicit_model.as_deref(),
        explicit_reasoning.as_deref(),
        has_custom_cmd,
        settings,
        &loaded,
        health,
    )?;

    let primary_backend = match (explicit_backend, selection.note.is_none()) {
        (Some(explicit), true) => explicit,
        _ => parse_backend_name(selection.backend.as_deref().unwrap_or("agy"))?,
    };
    let primary_target = AdviseTarget {
        backend: primary_backend,
        model: selection.model.clone(),
    };
    let primary_reasoning = selection
        .reasoning
        .clone()
        .or_else(|| explicit_reasoning.clone());
    let primary_role_fallback =
        (selection.model_source != ModelSource::Explicit).then(|| selection.role.clone());

    let mut targets = vec![ResolvedAdviseTarget {
        target: primary_target.clone(),
        reasoning: primary_reasoning.clone(),
        role_fallback: primary_role_fallback,
    }];

    if !cli_fallback.is_empty() {
        for raw in cli_fallback {
            targets.push(ResolvedAdviseTarget {
                target: parse_fallback_target(raw, primary_target.backend)?,
                reasoning: primary_reasoning.clone(),
                role_fallback: None,
            });
        }
    } else if explicit_backend.is_none() {
        let primary_id = selection.backend.as_deref().unwrap_or("agy");
        for cand in roles::role_candidate_backends(role.as_str(), settings)? {
            if cand == primary_id || !matches!(health(cand), BackendHealth::Ready) {
                continue;
            }
            let Ok(cand_backend) = parse_backend_name(cand) else {
                continue;
            };
            let Some(role_model) = settings.role_model(role.as_str(), cand) else {
                continue;
            };
            targets.push(ResolvedAdviseTarget {
                target: AdviseTarget {
                    backend: cand_backend,
                    model: Some(role_model.model),
                },
                reasoning: explicit_reasoning.clone().or(role_model.reasoning),
                role_fallback: Some(selection.role.clone()),
            });
        }
    }

    Ok(ResolvedAdvisePlan {
        targets,
        note: selection.note,
    })
}

#[cfg(feature = "client")]
fn parse_advise_target(
    backend: Option<BackendPreset>,
    model_spec: Option<&str>,
    default_backend: BackendPreset,
) -> anyhow::Result<AdviseTarget> {
    let Some(raw) = model_spec else {
        return Ok(AdviseTarget {
            backend: backend.unwrap_or(default_backend),
            model: None,
        });
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("model specification cannot be empty");
    }
    if let Some((lhs, rhs)) = trimmed.split_once('/') {
        let lhs = lhs.trim();
        let rhs = rhs.trim();
        if lhs.is_empty() || rhs.is_empty() {
            bail!("invalid target spec `{trimmed}` (expected <backend>/<model>)");
        }
        let parsed_backend = parse_backend_name(lhs)?;
        if let Some(explicit) = backend
            && explicit != parsed_backend
        {
            bail!("conflicting backends: `--backend {explicit}` conflicts with target `{trimmed}`");
        }
        return Ok(AdviseTarget {
            backend: parsed_backend,
            model: Some(rhs.to_string()),
        });
    }
    Ok(AdviseTarget {
        backend: backend.unwrap_or(default_backend),
        model: Some(trimmed.to_string()),
    })
}

#[cfg(feature = "client")]
fn parse_fallback_target(
    raw: &str,
    default_backend: BackendPreset,
) -> anyhow::Result<AdviseTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("fallback target cannot be empty");
    }
    if !trimmed.contains('/')
        && let Ok(backend) = parse_backend_name(trimmed)
    {
        return Ok(AdviseTarget {
            backend,
            model: None,
        });
    }
    parse_advise_target(None, Some(trimmed), default_backend)
}

#[cfg(feature = "client")]
fn resolve_primary_advise_target(
    cli_backend: Option<BackendPreset>,
    cli_model: Option<&str>,
    has_custom_cmd: bool,
    settings: &HarnessSettings,
) -> anyhow::Result<AdviseTarget> {
    let settings_backend = settings
        .advisor_backend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_backend_name)
        .transpose()?;
    let default_backend = if has_custom_cmd && cli_backend.is_none() {
        BackendPreset::Custom
    } else {
        settings_backend.unwrap_or(BackendPreset::Agy)
    };

    if cli_backend.is_some() || cli_model.is_some() {
        return parse_advise_target(cli_backend, cli_model, default_backend);
    }

    if let Some(model_spec) = settings
        .advisor_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return parse_advise_target(settings_backend, Some(model_spec), BackendPreset::Agy);
    }

    Ok(AdviseTarget {
        backend: default_backend,
        model: None,
    })
}

#[cfg(feature = "client")]
fn read_piped_stdin() -> anyhow::Result<Option<String>> {
    if io::stdin().is_terminal() {
        return Ok(None);
    }
    let mut buf = String::new();
    io::stdin()
        .read_to_string(&mut buf)
        .context("failed to read prompt from stdin")?;
    if buf.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(buf))
    }
}

#[cfg(feature = "client")]
fn resolve_advise_prompt(
    prompt: Option<String>,
    prompt_words: &[String],
    piped_stdin: Option<&str>,
) -> anyhow::Result<String> {
    let piped = piped_stdin.filter(|s| !s.trim().is_empty());
    let base = if let Some(p) = prompt {
        Some(p)
    } else if !prompt_words.is_empty() {
        Some(prompt_words.join(" "))
    } else {
        None
    };

    match (base, piped) {
        (Some(b), Some(s)) if !b.trim().is_empty() => Ok(format!("{b}\n\n{s}")),
        (Some(b), _) if !b.trim().is_empty() => Ok(b),
        (_, Some(s)) => Ok(s.to_string()),
        _ => bail!("advise requires a prompt via -p, positional arguments, or piped stdin"),
    }
}

#[cfg(feature = "client")]
fn format_advise_target(target: &AdviseTarget) -> String {
    match target.model.as_deref() {
        Some(m) => format!("{}/{m}", target.backend),
        None => format!("{}/default", target.backend),
    }
}

#[cfg(feature = "client")]
enum AdviseAttempt {
    Success,
    Interrupted,
    Failed(anyhow::Error),
}

#[cfg(feature = "client")]
fn emit_advise_event(
    ev: HarnessEvent,
    output_filter: OutputFilterArg,
    show_thoughts: bool,
    final_text: &mut String,
) {
    match ev {
        HarnessEvent::PermissionPrompt(pending) => {
            let title = pending.title;
            let _ = pending.reply.send(PermissionDecision::Reject);
            if output_filter == OutputFilter::Raw {
                eprintln!("[permission rejected in non-interactive mode] {title}");
            }
        }
        HarnessEvent::AgentChunk(chunk) => {
            final_text.push_str(&chunk);
            if matches!(output_filter, OutputFilter::Raw | OutputFilter::Clean) {
                print!("{chunk}");
                let _ = io::stdout().flush();
            }
        }
        HarnessEvent::Error(err) if output_filter != OutputFilter::Final => {
            eprintln!("[error] {err}");
            let _ = io::stderr().flush();
        }
        HarnessEvent::ThoughtChunk(chunk)
            if output_filter == OutputFilter::Raw && show_thoughts =>
        {
            eprintln!("[thought] {chunk}");
            let _ = io::stderr().flush();
        }
        HarnessEvent::ToolCall { title, status, .. } if output_filter == OutputFilter::Raw => {
            eprintln!("[tool] {title} ({status})");
            let _ = io::stderr().flush();
        }
        HarnessEvent::ToolUpdate { title, status, .. } if output_filter == OutputFilter::Raw => {
            let status_str = status.as_deref().unwrap_or("");
            if matches!(status_str, "completed" | "failed" | "error" | "cancelled") {
                let title_str = title.as_deref().unwrap_or("tool");
                eprintln!("[tool] {title_str} ({status_str})");
                let _ = io::stderr().flush();
            }
        }
        HarnessEvent::BlockedBuiltinTool { title } if output_filter == OutputFilter::Raw => {
            eprintln!("[blocked built-in tool] {title}");
            let _ = io::stderr().flush();
        }
        HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error,
        } if output_filter == OutputFilter::Raw => {
            if is_error {
                eprintln!("[err] [harness:{name}] {summary}");
            } else {
                eprintln!("[harness:{name}] {summary}");
            }
            let _ = io::stderr().flush();
        }
        HarnessEvent::Status(status) if output_filter == OutputFilter::Raw => {
            eprintln!("[status] {status}");
            let _ = io::stderr().flush();
        }
        _ => {}
    }
}

#[cfg(feature = "client")]
async fn run_advise_attempt(
    config: &HarnessConfig,
    guard: &WorkspaceGuard,
    prompt: &str,
    show_thoughts: bool,
    output_filter: OutputFilterArg,
    timeout_secs: u64,
    require_requested_model: bool,
) -> AdviseAttempt {
    let deadline = (timeout_secs > 0)
        .then(|| tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs));
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();

    let connect_fut = AcpSession::connect_local(config, guard.clone(), events_tx, false);
    let mut session = match deadline {
        Some(d) => match tokio::time::timeout_at(d, connect_fut).await {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => return AdviseAttempt::Failed(err),
            Err(_) => {
                return AdviseAttempt::Failed(anyhow::anyhow!("timed out after {timeout_secs}s"));
            }
        },
        None => match connect_fut.await {
            Ok(s) => s,
            Err(err) => return AdviseAttempt::Failed(err),
        },
    };

    if require_requested_model && let Some(err) = session.model_selection_error() {
        let msg = err.to_string();
        session.shutdown().await;
        return AdviseAttempt::Failed(anyhow::anyhow!(msg));
    }

    let event_task = tokio::spawn(async move {
        let mut final_text = String::new();
        while let Some(ev) = events_rx.recv().await {
            emit_advise_event(ev, output_filter, show_thoughts, &mut final_text);
        }
        final_text
    });

    enum PromptOutcome {
        Completed(anyhow::Result<String>),
        TimedOut,
        Interrupted,
    }

    let outcome = tokio::select! {
        res = session.prompt(prompt) => PromptOutcome::Completed(res),
        _ = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        } => {
            if let Err(err) = session.cancel().await {
                eprintln!("[warn] failed to cancel timed-out advise session: {err:#}");
            }
            PromptOutcome::TimedOut
        }
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\n[cancelling...]");
            if let Err(err) = session.cancel().await {
                eprintln!("[warn] failed to cancel interrupted advise session: {err:#}");
            }
            PromptOutcome::Interrupted
        }
    };

    session.shutdown().await;
    drop(session);
    let final_text = match event_task.await {
        Ok(text) => text,
        Err(err) => {
            eprintln!("[warn] advise event task failed: {err}");
            String::new()
        }
    };

    match outcome {
        PromptOutcome::Interrupted => return AdviseAttempt::Interrupted,
        PromptOutcome::TimedOut => {
            return AdviseAttempt::Failed(anyhow::anyhow!("timed out after {timeout_secs}s"));
        }
        PromptOutcome::Completed(Err(err)) => return AdviseAttempt::Failed(err),
        PromptOutcome::Completed(Ok(_)) => {}
    }

    if final_text.trim().is_empty() {
        return AdviseAttempt::Failed(anyhow::anyhow!("advisor returned an empty response"));
    }

    if output_filter == OutputFilter::Final {
        print!("{final_text}");
        if !final_text.ends_with('\n') {
            println!();
        }
        let _ = io::stdout().flush();
    } else {
        println!();
    }

    AdviseAttempt::Success
}

#[cfg(feature = "client")]
async fn run_advise_command(args: AdviseArgs) -> anyhow::Result<()> {
    let guard = WorkspaceGuard::new(args.cwd.clone(), false)?;
    let piped_stdin = read_piped_stdin()?;
    let prompt = resolve_advise_prompt(
        args.prompt.clone(),
        &args.prompt_words,
        piped_stdin.as_deref(),
    )?;

    let settings = load_settings();
    let plan = resolve_advise_plan_with(
        args.role,
        args.backend,
        args.model.as_deref(),
        args.reasoning.as_deref(),
        &args.fallback,
        args.cmd.is_some(),
        &settings,
        roles::local_backend_health,
    )?;
    if let Some(note) = &plan.note {
        eprintln!("[advise] {note}");
    }

    let (disable_mcp, allowed_tools) = if args.read_only {
        (false, Some(Toolset::ReadOnly.harness_tools()))
    } else {
        (true, Some(Vec::new()))
    };

    for (idx, resolved) in plan.targets.iter().enumerate() {
        let target = &resolved.target;
        let has_more = idx + 1 < plan.targets.len();
        let custom_cmd = if idx == 0 || target.backend == BackendPreset::Custom {
            args.cmd.clone()
        } else {
            None
        };
        let config = HarnessConfig {
            backend: target.backend,
            custom_cmd,
            cwd: guard.root().to_path_buf(),
            permission: PermissionMode::Plan,
            allow_agent_tools: false,
            allow_outside_workspace: false,
            show_thoughts: args.show_thoughts,
            disable_mcp,
            model: target.model.clone(),
            reasoning: resolved.reasoning.clone(),
            resume_session: None,
            persist_history: false,
            allowed_tools: allowed_tools.clone(),
            account: None,
            role_fallback: resolved.role_fallback.clone(),
        };

        match run_advise_attempt(
            &config,
            &guard,
            &prompt,
            args.show_thoughts,
            args.output_filter,
            args.timeout_secs,
            target.model.is_some(),
        )
        .await
        {
            AdviseAttempt::Success => return Ok(()),
            AdviseAttempt::Interrupted => bail!("advise interrupted"),
            AdviseAttempt::Failed(err) => {
                let label = format_advise_target(target);
                if has_more {
                    eprintln!("[advise] {label} failed ({err}); falling back to next target...");
                } else {
                    return Err(err).with_context(|| format!("advise failed on {label}"));
                }
            }
        }
    }

    unreachable!("targets always contains at least the primary target")
}

#[cfg(all(test, feature = "client"))]
mod tests {
    use super::*;

    #[test]
    fn parse_advise_target_supports_backend_slash_model_bare_model_and_conflicts() {
        assert_eq!(
            parse_advise_target(None, Some("claude/opus"), BackendPreset::Agy).unwrap(),
            AdviseTarget {
                backend: BackendPreset::Claude,
                model: Some("opus".to_string()),
            }
        );
        assert_eq!(
            parse_advise_target(None, Some("agy/claude-opus-5-5"), BackendPreset::Agy).unwrap(),
            AdviseTarget {
                backend: BackendPreset::Agy,
                model: Some("claude-opus-5-5".to_string()),
            }
        );
        assert_eq!(
            parse_advise_target(None, Some("claude-opus-5-5"), BackendPreset::Agy).unwrap(),
            AdviseTarget {
                backend: BackendPreset::Agy,
                model: Some("claude-opus-5-5".to_string()),
            }
        );
        assert_eq!(
            parse_advise_target(
                Some(BackendPreset::Claude),
                Some("opus"),
                BackendPreset::Agy
            )
            .unwrap(),
            AdviseTarget {
                backend: BackendPreset::Claude,
                model: Some("opus".to_string()),
            }
        );
        assert_eq!(
            parse_advise_target(
                Some(BackendPreset::Claude),
                Some("claude/opus"),
                BackendPreset::Agy
            )
            .unwrap(),
            AdviseTarget {
                backend: BackendPreset::Claude,
                model: Some("opus".to_string()),
            }
        );

        let err = parse_advise_target(
            Some(BackendPreset::Agy),
            Some("claude/opus"),
            BackendPreset::Agy,
        )
        .unwrap_err();
        assert!(err.to_string().contains("conflicting backends"), "{err}");
    }

    #[test]
    fn parse_fallback_target_supports_backend_only_and_backend_slash_model() {
        assert_eq!(
            parse_fallback_target("claude/opus", BackendPreset::Agy).unwrap(),
            AdviseTarget {
                backend: BackendPreset::Claude,
                model: Some("opus".to_string()),
            }
        );
        assert_eq!(
            parse_fallback_target("claude", BackendPreset::Agy).unwrap(),
            AdviseTarget {
                backend: BackendPreset::Claude,
                model: None,
            }
        );
    }

    #[test]
    fn advise_args_cli_parsing() {
        let cli = Cli::try_parse_from(["mini_harness", "advise", "Review", "this"]).unwrap();
        let Some(Commands::Advise(args)) = cli.command else {
            panic!("expected Advise subcommand");
        };
        assert_eq!(args.prompt, None);
        assert_eq!(args.prompt_words, vec!["Review", "this"]);
        assert!(!args.read_only);
        assert_eq!(args.output_filter, OutputFilterArg::Final);
        assert_eq!(args.role, None);
        assert_eq!(args.reasoning, None);
        assert_eq!(args.timeout_secs, 300);

        let plan = resolve_advise_plan_with(
            args.role,
            args.backend,
            args.model.as_deref(),
            args.reasoning.as_deref(),
            &args.fallback,
            args.cmd.is_some(),
            &HarnessSettings::default(),
            |_| BackendHealth::Ready,
        )
        .unwrap();
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].reasoning.as_deref(), Some("high"));

        let cli = Cli::try_parse_from([
            "mini_harness",
            "advise",
            "--read-only",
            "--model",
            "agy/claude-opus-5-5",
            "--fallback",
            "claude/opus,gemini",
            "-p",
            "Audit auth",
        ])
        .unwrap();
        let Some(Commands::Advise(args)) = cli.command else {
            panic!("expected Advise subcommand");
        };
        assert!(args.read_only);
        assert_eq!(args.model.as_deref(), Some("agy/claude-opus-5-5"));
        assert_eq!(args.fallback, vec!["claude/opus", "gemini"]);
        assert_eq!(args.prompt.as_deref(), Some("Audit auth"));
        assert_eq!(args.output_filter, OutputFilterArg::Final);
    }

    #[test]
    fn resolve_advise_prompt_combines_and_requires_input() {
        assert_eq!(
            resolve_advise_prompt(Some("Review this".into()), &[], Some("doc body")).unwrap(),
            "Review this\n\ndoc body"
        );
        assert_eq!(
            resolve_advise_prompt(None, &["Audit".into(), "auth.rs".into()], None).unwrap(),
            "Audit auth.rs"
        );
        assert_eq!(
            resolve_advise_prompt(None, &[], Some("piped prompt")).unwrap(),
            "piped prompt"
        );
        assert!(resolve_advise_prompt(None, &[], None).is_err());
        assert!(resolve_advise_prompt(None, &[], Some("   \n")).is_err());
    }

    #[test]
    fn dangerously_skip_permissions_parses_on_root_and_ui() {
        let default_cli = Cli::try_parse_from(["mini_harness"]).unwrap();
        assert!(!default_cli.dangerously_skip_permissions);

        let root_cli =
            Cli::try_parse_from(["mini_harness", "--dangerously-skip-permissions", "-p", "hi"])
                .unwrap();
        assert!(root_cli.dangerously_skip_permissions);
        assert!(
            validate_root_skip_permissions(
                root_cli.dangerously_skip_permissions,
                root_cli.command.as_ref()
            )
            .is_ok()
        );

        let ui_cli =
            Cli::try_parse_from(["mini_harness", "ui", "--dangerously-skip-permissions"]).unwrap();
        let Some(Commands::Ui {
            dangerously_skip_permissions,
            args,
        }) = ui_cli.command
        else {
            panic!("expected Ui subcommand");
        };
        assert!(dangerously_skip_permissions);
        assert!(args.is_empty());

        let (skip, effective) = prepare_ui_args(
            args,
            ui_cli.dangerously_skip_permissions,
            dangerously_skip_permissions,
            ["mini_harness", "ui", "--dangerously-skip-permissions"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        assert!(skip);
        assert_eq!(
            effective,
            vec!["--permission", "auto-all", "--allow-outside-workspace"]
        );

        let ui_trailing = Cli::try_parse_from([
            "mini_harness",
            "ui",
            "--backend",
            "claude",
            "--permission",
            "plan",
            "--dangerously-skip-permissions",
            "--",
            "--headless",
        ])
        .unwrap();
        let Some(Commands::Ui {
            dangerously_skip_permissions: ui_flag,
            args: trailing_args,
        }) = ui_trailing.command
        else {
            panic!("expected Ui subcommand");
        };
        let (skip, effective) = prepare_ui_args(
            trailing_args,
            ui_trailing.dangerously_skip_permissions,
            ui_flag,
            [
                "mini_harness",
                "ui",
                "--backend",
                "claude",
                "--permission",
                "plan",
                "--dangerously-skip-permissions",
                "--",
                "--headless",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        );
        assert!(skip);
        assert_eq!(
            effective,
            vec![
                "--backend",
                "claude",
                "--permission",
                "auto-all",
                "--allow-outside-workspace",
                "--",
                "--headless"
            ]
        );

        let ui_sep = Cli::try_parse_from([
            "mini_harness",
            "ui",
            "--dangerously-skip-permissions",
            "--",
            "--headless",
        ])
        .unwrap();
        let Some(Commands::Ui {
            dangerously_skip_permissions: ui_flag,
            args: sep_args,
        }) = ui_sep.command
        else {
            panic!("expected Ui subcommand");
        };
        let (skip, effective) = prepare_ui_args(
            sep_args,
            ui_sep.dangerously_skip_permissions,
            ui_flag,
            [
                "mini_harness",
                "ui",
                "--dangerously-skip-permissions",
                "--",
                "--headless",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        );
        assert!(skip);
        assert_eq!(
            effective,
            vec![
                "--permission",
                "auto-all",
                "--allow-outside-workspace",
                "--",
                "--headless"
            ]
        );
    }

    #[test]
    fn dangerously_skip_permissions_rejects_subagents_and_other_subcommands() {
        assert!(check_skip_permissions_depth(true, Some("1")).is_err());
        assert!(check_skip_permissions_depth(true, Some("3")).is_err());
        assert!(check_skip_permissions_depth(true, Some("0")).is_ok());
        assert!(check_skip_permissions_depth(true, None).is_ok());
        assert!(check_skip_permissions_depth(false, Some("1")).is_ok());

        for argv in [
            vec!["mini_harness", "--dangerously-skip-permissions", "history"],
            vec![
                "mini_harness",
                "--dangerously-skip-permissions",
                "connect",
                "127.0.0.1:7878",
            ],
            vec![
                "mini_harness",
                "--dangerously-skip-permissions",
                "account",
                "list",
            ],
            vec!["mini_harness", "--dangerously-skip-permissions", "settings"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            assert!(
                validate_root_skip_permissions(
                    cli.dangerously_skip_permissions,
                    cli.command.as_ref()
                )
                .is_err(),
                "expected rejection for {argv:?}"
            );
        }

        let ui_root =
            Cli::try_parse_from(["mini_harness", "--dangerously-skip-permissions", "ui"]).unwrap();
        assert!(
            validate_root_skip_permissions(
                ui_root.dangerously_skip_permissions,
                ui_root.command.as_ref()
            )
            .is_ok()
        );
    }

    #[test]
    fn root_and_advise_cli_parse_roles() {
        for (raw, expected) in [
            ("fast", SubagentRole::Fast),
            ("coder", SubagentRole::Coder),
            ("designer", SubagentRole::Designer),
            ("research", SubagentRole::Research),
            ("middle_manager", SubagentRole::Coder),
            ("Middle-Manager", SubagentRole::Coder),
        ] {
            let cli = Cli::try_parse_from(["mini_harness", "--role", raw, "-p", "hi"]).unwrap();
            assert_eq!(cli.role, Some(expected), "root --role {raw}");
            assert!(cli.backend.is_none(), "backend should stay unset for {raw}");
        }

        let advise_cli =
            Cli::try_parse_from(["mini_harness", "advise", "--role", "coder", "Check", "diff"])
                .unwrap();
        let Some(Commands::Advise(args)) = advise_cli.command else {
            panic!("expected Advise subcommand");
        };
        assert_eq!(args.role, Some(SubagentRole::Coder));
        assert_eq!(args.prompt_words, vec!["Check", "diff"]);

        assert!(Cli::try_parse_from(["mini_harness", "--role", "wizard"]).is_err());
        assert!(Cli::try_parse_from(["mini_harness", "advise", "--role", "wizard", "hi"]).is_err());
    }

    #[test]
    fn connect_cli_parses_and_validates_role_and_account() {
        let parsed = Cli::try_parse_from([
            "mini_harness",
            "connect",
            "efeserver:7878",
            "--role",
            "coder",
            "--account",
            "efe-claude-1",
            "-p",
            "hello",
        ])
        .unwrap();
        let Some(Commands::Connect {
            role,
            account,
            backend,
            ..
        }) = parsed.command
        else {
            panic!("expected Connect subcommand");
        };
        assert_eq!(role.as_deref(), Some("coder"));
        assert_eq!(account.as_deref(), Some("efe-claude-1"));
        assert!(backend.is_none());

        let pinned = Cli::try_parse_from([
            "mini_harness",
            "connect",
            "efeserver",
            "--role",
            "middle-manager/claude",
            "--backend",
            "claude",
            "--account",
            "acc_1",
        ])
        .unwrap();
        let Some(Commands::Connect {
            role,
            account,
            backend,
            ..
        }) = pinned.command
        else {
            panic!("expected Connect subcommand");
        };
        assert_eq!(role.as_deref(), Some("coder/claude"));
        assert_eq!(account.as_deref(), Some("acc_1"));
        let (remote_role, backend_override) =
            resolve_remote_role_and_backend(role, backend).unwrap();
        assert_eq!(remote_role.as_deref(), Some("coder"));
        assert_eq!(backend_override, Some(BackendPreset::Claude));

        let research =
            Cli::try_parse_from(["mini_harness", "connect", "efeserver", "--role", "research"])
                .unwrap();
        let Some(Commands::Connect { role, .. }) = research.command else {
            panic!("expected Connect subcommand");
        };
        assert_eq!(role.as_deref(), Some("research"));

        let conflict = Cli::try_parse_from([
            "mini_harness",
            "connect",
            "efeserver",
            "--role",
            "coder/claude",
            "--backend",
            "agy",
        ])
        .unwrap();
        let Some(Commands::Connect { role, backend, .. }) = conflict.command else {
            panic!("expected Connect subcommand");
        };
        assert!(resolve_remote_role_and_backend(role, backend).is_err());

        for bad in [
            vec!["mini_harness", "connect", "efeserver", "--role", "wizard"],
            vec!["mini_harness", "connect", "efeserver", "--role", "coder/"],
            vec![
                "mini_harness",
                "connect",
                "efeserver",
                "--role",
                "coder/custom",
            ],
            vec!["mini_harness", "connect", "efeserver", "--account", ""],
            vec![
                "mini_harness",
                "connect",
                "efeserver",
                "--account",
                "../bad",
            ],
        ] {
            assert!(
                Cli::try_parse_from(&bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn root_cli_parses_and_validates_account() {
        use clap::CommandFactory;

        Cli::command().debug_assert();

        let cli = Cli::try_parse_from([
            "mini_harness",
            "--backend",
            "agy",
            "--account",
            "efe-agy",
            "-p",
            "hello",
        ])
        .unwrap();
        assert_eq!(cli.account.as_deref(), Some("efe-agy"));
        assert!(cli.command.is_none());

        let trimmed = Cli::try_parse_from(["mini_harness", "--account", "  acc_1  "]).unwrap();
        assert_eq!(trimmed.account.as_deref(), Some("acc_1"));

        for bad in ["", "   ", "../bad", "Upper", "all", "default", "bad name"] {
            assert!(
                Cli::try_parse_from(["mini_harness", "--account", bad]).is_err(),
                "expected rejection for --account {bad:?}"
            );
        }
    }

    #[test]
    fn root_role_resolution_picks_targets_and_respects_explicit_overrides() {
        let mut settings = HarnessSettings {
            subagent_default_backend: Some("auto".into()),
            ..Default::default()
        };
        mini_harness::settings::apply_role_command(&mut settings, "coder claude sonnet max")
            .unwrap();

        let all_ready = |_: &str| BackendHealth::Ready;
        let coder = resolve_root_target_with(
            Some(SubagentRole::Coder),
            None,
            None,
            None,
            None,
            &settings,
            all_ready,
        )
        .unwrap();
        assert_eq!(coder.backend, BackendPreset::Claude);
        assert_eq!(coder.model.as_deref(), Some("sonnet"));
        assert_eq!(coder.reasoning.as_deref(), Some("max"));
        assert_eq!(coder.role_fallback.as_deref(), Some("coder"));
        assert_eq!(coder.note, None);

        // Explicit --model and --reasoning override role defaults and disable catalog fallback.
        let overridden = resolve_root_target_with(
            Some(SubagentRole::Coder),
            None,
            None,
            Some("opus"),
            Some("low"),
            &settings,
            all_ready,
        )
        .unwrap();
        assert_eq!(overridden.backend, BackendPreset::Claude);
        assert_eq!(overridden.model.as_deref(), Some("opus"));
        assert_eq!(overridden.reasoning.as_deref(), Some("low"));
        assert_eq!(overridden.role_fallback, None);

        // Explicit --backend overrides auto-picked backend.
        let explicit_backend = resolve_root_target_with(
            Some(SubagentRole::Fast),
            Some(BackendPreset::Claude),
            None,
            None,
            None,
            &settings,
            all_ready,
        )
        .unwrap();
        assert_eq!(explicit_backend.backend, BackendPreset::Claude);
        assert_eq!(explicit_backend.model.as_deref(), Some("haiku"));
        assert_eq!(explicit_backend.reasoning.as_deref(), Some("medium"));
        assert_eq!(explicit_backend.role_fallback.as_deref(), Some("fast"));

        // Reroutes when preferred backend is degraded.
        let rerouted = resolve_root_target_with(
            Some(SubagentRole::Coder),
            None,
            None,
            None,
            None,
            &settings,
            |b| match b {
                "claude" => BackendHealth::Degraded("cooling down".into()),
                _ => BackendHealth::Ready,
            },
        )
        .unwrap();
        assert_eq!(rerouted.backend, BackendPreset::Agy);
        assert_eq!(rerouted.model.as_deref(), Some("gemini-4-hydrogen"));
        assert!(
            rerouted
                .note
                .as_deref()
                .unwrap()
                .contains("rerouted to `agy`")
        );
    }

    #[test]
    fn root_backend_cli_preserves_values_and_aliases() {
        let help = Cli::try_parse_from(["mini_harness", "--help"])
            .unwrap_err()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains(&format!("[possible values: {}]", cli_ids().join(", "))));
        for id in cli_ids().into_iter().chain(["codex-acp"]) {
            let cli = Cli::try_parse_from(["mini_harness", "--backend", id]).unwrap();
            let preset = Some(parse_backend_name(id).unwrap());
            assert_eq!(cli.backend, preset);

            let cli =
                Cli::try_parse_from(["mini_harness", "connect", "host", "--backend", id]).unwrap();
            let Some(Commands::Connect { backend, .. }) = cli.command else {
                panic!("expected Connect subcommand");
            };
            assert_eq!(backend, preset);
        }
        for id in [
            "open-code",
            "opencode-acp",
            "claude-acp",
            "CODEX",
            " codex ",
        ] {
            let err = Cli::try_parse_from(["mini_harness", "--backend", id]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue, "{id}");
        }
    }

    #[test]
    fn advise_backend_cli_keeps_provider_aliases() {
        for id in ["opencode", "opencode-acp"] {
            let cli =
                Cli::try_parse_from(["mini_harness", "advise", "--backend", id, "Review"]).unwrap();
            let Some(Commands::Advise(args)) = cli.command else {
                panic!("expected Advise subcommand");
            };
            assert_eq!(args.backend, Some(BackendPreset::OpenCode));
        }
        assert!(Cli::try_parse_from(["mini_harness", "advise", "--backend", "open-code"]).is_err());
        assert_eq!(
            BackendPreset::from_str("open-code", false).unwrap(),
            BackendPreset::OpenCode
        );
    }

    #[test]
    fn codex_command_override_keeps_preset() {
        for backend in ["codex", "codex-acp"] {
            let cli = Cli::try_parse_from(["mini_harness", "--backend", backend, "--cmd", "fake"])
                .unwrap();
            let target = resolve_root_target_with(
                None,
                cli.backend,
                cli.cmd.as_deref(),
                None,
                None,
                &HarnessSettings::default(),
                |_| BackendHealth::Ready,
            )
            .unwrap();
            assert_eq!(target.backend, BackendPreset::Codex);
            assert_eq!(target.backend_label, "codex");
        }
    }

    #[test]
    fn codex_advise_defaults_are_per_target() {
        let plan = resolve_advise_plan_with(
            None,
            Some(BackendPreset::Codex),
            None,
            None,
            &["claude".into()],
            false,
            &HarnessSettings::default(),
            |_| BackendHealth::Ready,
        )
        .unwrap();
        assert_eq!(
            plan.targets[0].target.model.as_deref(),
            Some("gpt-6.3-astra")
        );
        assert_eq!(plan.targets[0].reasoning.as_deref(), Some("medium"));
        assert_eq!(plan.targets[1].reasoning.as_deref(), Some("high"));
    }

    #[test]
    fn advise_role_resolution_populates_healthy_fallbacks_and_respects_overrides() {
        let settings = HarnessSettings {
            subagent_default_backend: Some("auto".into()),
            ..Default::default()
        };
        let health = |b: &str| match b {
            "claude" | "opencode" => BackendHealth::Ready,
            _ => BackendHealth::Degraded("agy cooling down".into()),
        };

        // Coder auto order: claude, agy, opencode. agy is degraded -> primary=claude, fallback=opencode.
        let plan = resolve_advise_plan_with(
            Some(SubagentRole::Coder),
            None,
            None,
            None,
            &[],
            false,
            &settings,
            health,
        )
        .unwrap();
        assert_eq!(plan.targets.len(), 2);
        assert_eq!(plan.targets[0].target.backend, BackendPreset::Claude);
        assert_eq!(plan.targets[0].target.model.as_deref(), Some("sonnet"));
        assert_eq!(plan.targets[0].reasoning.as_deref(), Some("high"));
        assert_eq!(plan.targets[0].role_fallback.as_deref(), Some("coder"));
        assert_eq!(plan.targets[1].target.backend, BackendPreset::OpenCode);
        assert_eq!(
            plan.targets[1].target.model.as_deref(),
            Some("opencode/big-pickle")
        );
        assert_eq!(plan.targets[1].role_fallback.as_deref(), Some("coder"));

        // Explicit --model claude/opus + --reasoning medium overrides role defaults and forces backend.
        let forced = resolve_advise_plan_with(
            Some(SubagentRole::Designer),
            None,
            Some("claude/opus"),
            Some("medium"),
            &[],
            false,
            &settings,
            |_| BackendHealth::Ready,
        )
        .unwrap();
        assert_eq!(forced.targets.len(), 1);
        assert_eq!(forced.targets[0].target.backend, BackendPreset::Claude);
        assert_eq!(forced.targets[0].target.model.as_deref(), Some("opus"));
        assert_eq!(forced.targets[0].reasoning.as_deref(), Some("medium"));
        assert_eq!(forced.targets[0].role_fallback, None);

        // Explicit bare --model overrides primary model while still keeping healthy fallbacks.
        let bare_override = resolve_advise_plan_with(
            Some(SubagentRole::Designer),
            None,
            Some("sonnet"),
            None,
            &[],
            false,
            &settings,
            |_| BackendHealth::Ready,
        )
        .unwrap();
        assert_eq!(
            bare_override.targets[0].target.backend,
            BackendPreset::Claude
        );
        assert_eq!(
            bare_override.targets[0].target.model.as_deref(),
            Some("sonnet")
        );
        assert_eq!(bare_override.targets[0].role_fallback, None);
        assert!(bare_override.targets.len() >= 2);
        assert_eq!(bare_override.targets[1].target.backend, BackendPreset::Agy);
        assert_eq!(
            bare_override.targets[1].target.model.as_deref(),
            Some("gemini-4-neon")
        );

        // Explicit --fallback overrides automatic healthy fallbacks.
        let explicit_fb = resolve_advise_plan_with(
            Some(SubagentRole::Fast),
            None,
            None,
            None,
            &["opencode".to_string()],
            false,
            &settings,
            |_| BackendHealth::Ready,
        )
        .unwrap();
        assert_eq!(explicit_fb.targets.len(), 2);
        assert_eq!(explicit_fb.targets[0].target.backend, BackendPreset::Agy);
        assert_eq!(explicit_fb.targets[0].reasoning.as_deref(), Some("low"));
        assert_eq!(
            explicit_fb.targets[1].target.backend,
            BackendPreset::OpenCode
        );
        assert_eq!(explicit_fb.targets[1].target.model, None);
    }

    #[test]
    fn cli_net_policy_parses_and_dangerously_skip_permissions_overrides() {
        let default_cli = Cli::try_parse_from(["mini_harness"]).unwrap();
        assert_eq!(default_cli.net, None);
        assert_eq!(
            resolve_local_net_policy(default_cli.net, default_cli.dangerously_skip_permissions),
            NetPolicy::Off
        );

        for (raw, expected_cli, expected_policy) in [
            ("off", CliNetPolicy::Off, NetPolicy::Off),
            ("ask", CliNetPolicy::Ask, NetPolicy::Ask),
            ("on", CliNetPolicy::On, NetPolicy::On),
        ] {
            let cli = Cli::try_parse_from(["mini_harness", "--net", raw, "-p", "hi"]).unwrap();
            assert_eq!(cli.net, Some(expected_cli));
            assert_eq!(
                resolve_local_net_policy(cli.net, cli.dangerously_skip_permissions),
                expected_policy
            );
        }

        let overridden = Cli::try_parse_from([
            "mini_harness",
            "--net",
            "off",
            "--dangerously-skip-permissions",
            "-p",
            "hi",
        ])
        .unwrap();
        assert_eq!(overridden.net, Some(CliNetPolicy::Off));
        assert_eq!(
            resolve_local_net_policy(overridden.net, overridden.dangerously_skip_permissions),
            NetPolicy::On
        );

        assert!(Cli::try_parse_from(["mini_harness", "--net", "invalid"]).is_err());
    }
}

#[cfg(all(test, feature = "server"))]
mod serve_skills_tests {
    use super::*;
    use clap::CommandFactory;
    use mini_harness::backends::cli_ids;
    use mini_harness::config::BackendPreset;
    use skills_cli::SkillsCommand;

    #[test]
    fn clap_command_tree_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn embedded_serve_backend_cli_keeps_provider_aliases() {
        for (id, preset) in [
            ("opencode", BackendPreset::OpenCode),
            ("opencode-acp", BackendPreset::OpenCode),
            ("claude-acp", BackendPreset::Claude),
            ("codex", BackendPreset::Codex),
            ("codex-acp", BackendPreset::Codex),
        ] {
            let cli = Cli::try_parse_from(["mini_harness", "serve", "--backend", id]).unwrap();
            let Some(Commands::Serve(ServeCli::Server(args))) = cli.command else {
                panic!("expected Serve subcommand");
            };
            assert_eq!(args.backend, Some(preset));
        }
        assert!(Cli::try_parse_from(["mini_harness", "serve", "--backend", "open-code"]).is_err());
        let help = Cli::try_parse_from(["mini_harness", "serve", "--help"])
            .unwrap_err()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains(&format!("ACP backend ({})", cli_ids().join(", "))));
    }

    #[test]
    fn serve_and_serve_skills_cli_parse() {
        let bare = Cli::try_parse_from(["mini_harness", "serve"]).unwrap();
        assert!(matches!(
            bare.command,
            Some(Commands::Serve(ServeCli::Server(_)))
        ));

        let init =
            Cli::try_parse_from(["mini_harness", "serve", "init", "--profile", "dev"]).unwrap();
        match init.command {
            Some(Commands::Serve(ServeCli::Server(args))) => {
                assert!(matches!(
                    args.command,
                    Some(serve_cli::ServeCommand::Init(_))
                ));
            }
            other => panic!("expected ServeCli::Server(Init), got {other:?}"),
        }

        let list = Cli::try_parse_from([
            "mini_harness",
            "serve",
            "skills",
            "list",
            "--project",
            "alpha",
            "--json",
            "--token-store",
            "/tmp/tokens.json",
        ])
        .unwrap();
        match list.command {
            Some(Commands::Serve(ServeCli::Skills(args))) => {
                assert_eq!(args.token_store, Some(PathBuf::from("/tmp/tokens.json")));
                assert_eq!(
                    args.action,
                    SkillsCommand::List {
                        project: Some("alpha".into()),
                        json: true,
                    }
                );
            }
            other => panic!("expected ServeCli::Skills(List), got {other:?}"),
        }

        let show = Cli::try_parse_from([
            "mini_harness",
            "serve",
            "--config",
            "/tmp/serve.toml",
            "skills",
            "show",
            "guide",
            "--project",
            "beta",
        ])
        .unwrap();
        match show.command {
            Some(Commands::Serve(ServeCli::Skills(args))) => {
                assert_eq!(args.config, Some(PathBuf::from("/tmp/serve.toml")));
                assert_eq!(
                    args.action,
                    SkillsCommand::Show {
                        name: "guide".into(),
                        project: Some("beta".into()),
                        json: false,
                    }
                );
            }
            other => panic!("expected ServeCli::Skills(Show), got {other:?}"),
        }

        let set_file = Cli::try_parse_from([
            "mini_harness",
            "serve",
            "skills",
            "set",
            "guide",
            "--file",
            "./SKILL.md",
        ])
        .unwrap();
        match set_file.command {
            Some(Commands::Serve(ServeCli::Skills(args))) => match args.action {
                SkillsCommand::Set {
                    name,
                    input,
                    project,
                } => {
                    assert_eq!(name, "guide");
                    assert_eq!(input.file, Some(PathBuf::from("./SKILL.md")));
                    assert!(!input.stdin);
                    assert_eq!(project, None);
                }
                other => panic!("expected Set, got {other:?}"),
            },
            other => panic!("expected ServeCli::Skills(Set), got {other:?}"),
        }

        let set_stdin = Cli::try_parse_from([
            "mini_harness",
            "serve",
            "skills",
            "set",
            "guide",
            "--stdin",
            "--project",
            "p1",
        ])
        .unwrap();
        match set_stdin.command {
            Some(Commands::Serve(ServeCli::Skills(args))) => match args.action {
                SkillsCommand::Set {
                    name,
                    input,
                    project,
                } => {
                    assert_eq!(name, "guide");
                    assert_eq!(input.file, None);
                    assert!(input.stdin);
                    assert_eq!(project.as_deref(), Some("p1"));
                }
                other => panic!("expected Set, got {other:?}"),
            },
            other => panic!("expected ServeCli::Skills(Set), got {other:?}"),
        }

        // Set requires exactly one of --file or --stdin.
        assert!(Cli::try_parse_from(["mini_harness", "serve", "skills", "set", "guide"]).is_err());
        assert!(
            Cli::try_parse_from([
                "mini_harness",
                "serve",
                "skills",
                "set",
                "guide",
                "--file",
                "a.md",
                "--stdin",
            ])
            .is_err()
        );

        let delete = Cli::try_parse_from([
            "mini_harness",
            "serve",
            "skills",
            "delete",
            "guide",
            "--project",
            "p1",
        ])
        .unwrap();
        match delete.command {
            Some(Commands::Serve(ServeCli::Skills(args))) => {
                assert_eq!(
                    args.action,
                    SkillsCommand::Delete {
                        name: "guide".into(),
                        project: Some("p1".into()),
                    }
                );
            }
            other => panic!("expected ServeCli::Skills(Delete), got {other:?}"),
        }
    }
}

#[cfg(test)]
mod docs_tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn docs_check_subcommand_parses() {
        Cli::command().debug_assert();

        let parsed = Cli::try_parse_from([
            "mini_harness",
            "docs",
            "check",
            "--root",
            "/tmp/repo",
            "--strict",
        ])
        .unwrap();
        match parsed.command {
            Some(Commands::Docs { action }) => match action {
                DocsCommand::Check { root, strict } => {
                    assert_eq!(root, PathBuf::from("/tmp/repo"));
                    assert!(strict);
                }
            },
            other => panic!("expected Commands::Docs, got {other:?}"),
        }

        let defaults = Cli::try_parse_from(["mini_harness", "docs", "check"]).unwrap();
        match defaults.command {
            Some(Commands::Docs { action }) => match action {
                DocsCommand::Check { root, strict } => {
                    assert_eq!(root, PathBuf::from("."));
                    assert!(!strict);
                }
            },
            other => panic!("expected Commands::Docs, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod sessions_tests {
    use super::*;
    use clap::CommandFactory;
    use sessions_cli::SessionsCommand;

    #[test]
    fn sessions_subcommand_is_wired_into_root_cli() {
        Cli::command().debug_assert();

        let parsed = Cli::try_parse_from([
            "mini_harness",
            "sessions",
            "prune",
            "--legacy",
            "--account",
            "efe-gemini",
            "--dry-run",
        ])
        .unwrap();
        match parsed.command {
            Some(Commands::Sessions { action }) => assert_eq!(
                action,
                SessionsCommand::Prune {
                    dry_run: true,
                    yes: false,
                    legacy: true,
                    account: Some("efe-gemini".to_string()),
                }
            ),
            other => panic!("expected Commands::Sessions, got {other:?}"),
        }
    }
}

#[cfg(all(test, feature = "client", unix))]
mod oneshot_exit_tests {
    use super::*;

    const MOCK_SH_ACP: &str = r#"
while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case $line in
    *'"initialize"'*) r='{"protocolVersion":1,"agentInfo":{"name":"MockSh","version":"1"}}' ;;
    *'"session/new"'*) r='{"sessionId":"s1"}' ;;
    *'"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}\n'
      r='{"stopReason":"end_turn"}' ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
"#;

    #[tokio::test]
    async fn oneshot_flow_exits_promptly_without_hanging_on_switcher_events_tx() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent.sh");
        std::fs::write(&script, MOCK_SH_ACP).unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let config = HarnessConfig {
            backend: BackendPreset::Custom,
            custom_cmd: Some(format!("sh {}", script.display())),
            cwd: guard.root().to_path_buf(),
            permission: PermissionMode::AutoRead,
            disable_mcp: true,
            persist_history: false,
            ..Default::default()
        };
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        let switcher = SessionSwitcher {
            base_config: config,
            remote_addr: None,
            remote_token: None,
            remote_tls: None,
            remote_backend_override: None,
            remote_role: None,
            events_tx,
            interactive: false,
        };
        let retry = OneshotQuotaRetry {
            role: None,
            explicit_backend: false,
            explicit_model: false,
            explicit_account: false,
            explicit_reasoning: None,
        };

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_interactive_or_oneshot(
                switcher,
                guard,
                events_rx,
                Some("hello".to_string()),
                "custom".to_string(),
                None,
                false,
                false,
                OutputFilter::Final,
                retry,
            ),
        )
        .await
        .expect("run_interactive_or_oneshot must not hang waiting on switcher.events_tx");
        res.expect("oneshot run should succeed");
    }

    #[test]
    fn pick_failover_role_target_prefers_unseen_healthy_account_then_falls_back_to_other_group() {
        use mini_harness::accounts::{
            AccountBackend, AccountStore, QuotaBucket, QuotaSnapshot,
            mark_session_quota_group_exhausted,
        };
        use std::collections::{BTreeMap, BTreeSet};

        let now = 1_800_000_000u64;
        let qb = |label: &str, pct: f64| QuotaBucket {
            label: label.into(),
            remaining_pct: Some(pct),
            resets_at: None,
            detail: None,
            disabled: false,
        };
        let write_quotas = |store: &AccountStore, entries: Vec<(&str, Vec<QuotaBucket>)>| {
            let mut map: BTreeMap<String, QuotaSnapshot> = BTreeMap::new();
            for (name, buckets) in entries {
                map.insert(
                    name.to_string(),
                    QuotaSnapshot {
                        fetched_at: now,
                        buckets,
                    },
                );
            }
            std::fs::write(
                store.root().join("quota.json"),
                serde_json::to_vec(&map).unwrap(),
            )
            .unwrap();
        };

        let mut settings = HarnessSettings::default();
        settings.role_candidates.insert(
            "coder".into(),
            vec![
                "agy/sonnet-high".into(),
                "agy/gemini-4-hydrogen-xhigh".into(),
            ],
        );

        // Case 1: Two agy accounts — mustafa-gemini's Claude/GPT group is exhausted, efe-gemini is
        // healthy. Must keep `mustafa-gemini` excluded so the retry switches to `efe-gemini`.
        let two_dir = tempfile::tempdir().unwrap();
        let two_store = AccountStore::open(two_dir.path().join("accounts"));
        for name in ["mustafa-gemini", "efe-gemini"] {
            two_store
                .add(name, AccountBackend::Agy, BTreeSet::new())
                .unwrap();
            two_store.set_enabled(name, true).unwrap();
            two_store.set_priority(name, 100).unwrap();
        }
        write_quotas(
            &two_store,
            vec![
                (
                    "mustafa-gemini",
                    vec![qb("Claude/GPT 5h", 0.0), qb("Gemini 5h", 80.0)],
                ),
                (
                    "efe-gemini",
                    vec![qb("Claude/GPT 5h", 97.0), qb("Gemini 5h", 90.0)],
                ),
            ],
        );
        mark_session_quota_group_exhausted(
            &two_store,
            "mustafa-gemini",
            AccountBackend::Agy,
            Some("sonnet"),
            Some(now + 1800),
        );

        let seen = vec!["mustafa-gemini".to_string()];
        let (resolved, chosen_exclude) = pick_failover_role_target(
            Some(SubagentRole::Coder),
            None,
            &settings,
            &seen,
            |b, m, a, ex| {
                roles::candidate_eval_in_store_excluding_at(
                    Some(&two_store),
                    &settings,
                    b,
                    m,
                    a,
                    ex,
                    now,
                    |_| true,
                )
            },
        )
        .expect("should pick failover target on efe-gemini");
        assert_eq!(chosen_exclude, vec!["mustafa-gemini".to_string()]);
        assert_eq!(resolved.backend, BackendPreset::Agy);
        let eval = roles::candidate_eval_in_store_excluding_at(
            Some(&two_store),
            &settings,
            preset_id(resolved.backend),
            resolved.model.as_deref(),
            resolved.account.as_deref(),
            &chosen_exclude,
            now,
            |_| true,
        );
        assert!(eval.tier.is_usable(), "{eval:?}");
        assert_eq!(eval.best_account.as_deref(), Some("efe-gemini"));

        // Case 2: Single agy account — its Claude/GPT group is session-exhausted while Gemini is
        // still healthy (80%). Must drop account exclusion and switch to `agy/gemini-4-hydrogen-xhigh`.
        let single_dir = tempfile::tempdir().unwrap();
        let single_store = AccountStore::open(single_dir.path().join("accounts"));
        single_store
            .add("mustafa-gemini", AccountBackend::Agy, BTreeSet::new())
            .unwrap();
        single_store.set_enabled("mustafa-gemini", true).unwrap();
        single_store.set_priority("mustafa-gemini", 100).unwrap();
        write_quotas(
            &single_store,
            vec![(
                "mustafa-gemini",
                vec![qb("Claude/GPT 5h", 80.0), qb("Gemini 5h", 80.0)],
            )],
        );
        mark_session_quota_group_exhausted(
            &single_store,
            "mustafa-gemini",
            AccountBackend::Agy,
            Some("sonnet"),
            Some(now + 1800),
        );

        let (single_resolved, single_exclude) = pick_failover_role_target(
            Some(SubagentRole::Coder),
            None,
            &settings,
            &seen,
            |b, m, a, ex| {
                roles::candidate_eval_in_store_excluding_at(
                    Some(&single_store),
                    &settings,
                    b,
                    m,
                    a,
                    ex,
                    now,
                    |_| true,
                )
            },
        )
        .expect("should fall back to healthy Gemini group on mustafa-gemini");
        assert!(single_exclude.is_empty(), "{single_exclude:?}");
        assert_eq!(single_resolved.backend, BackendPreset::Agy);
        assert_eq!(single_resolved.model.as_deref(), Some("gemini-4-hydrogen"));
        assert_eq!(single_resolved.reasoning.as_deref(), Some("xhigh"));
    }
}

#[cfg(test)]
mod tool_cli_tests {
    use super::*;
    use serde_json::{Value, json};

    /// Parses `mini_harness tool <args...>` and returns the descriptor request it resolves to.
    fn workspace_request(args: &[&str]) -> (&'static str, Value) {
        let mut argv = vec!["mini_harness", "tool"];
        argv.extend_from_slice(args);
        let cli = Cli::try_parse_from(argv).expect("tool command should parse");
        let Some(Commands::Tool(tool)) = cli.command else {
            panic!("expected `tool` subcommand");
        };
        let ToolSubcommand::Workspace(command) = tool.subcommand else {
            panic!("expected a workspace tool subcommand");
        };
        let request = command.into_request().expect("request should serialize");
        (request.name, request.arguments)
    }

    #[test]
    fn tool_ls_parses_without_and_with_path() {
        let (name, args) = workspace_request(&["ls"]);
        assert_eq!(name, "ls");
        assert_eq!(args.get("path").filter(|v| !v.is_null()), None);

        let (name, args) = workspace_request(&["ls", "src"]);
        assert_eq!(name, "ls");
        assert_eq!(args["path"], json!("src"));
    }

    #[test]
    fn tool_read_parses_offset_and_limit() {
        let (name, args) =
            workspace_request(&["read", "Cargo.toml", "--offset", "2", "--limit", "5"]);
        assert_eq!(name, "read");
        assert_eq!(args["path"], json!("Cargo.toml"));
        assert_eq!(args["offset"], json!(2));
        assert_eq!(args["limit"], json!(5));
    }

    #[test]
    fn tool_edit_parses_old_new_and_creates_when_missing() {
        let (name, args) = workspace_request(&["edit", "f.txt", "--old", "a", "--new", "b"]);
        assert_eq!(name, "edit");
        assert_eq!(args["path"], json!("f.txt"));
        assert_eq!(args["old_text"], json!("a"));
        assert_eq!(args["new_text"], json!("b"));
        assert_eq!(args["create_if_missing"], json!(true));
    }

    #[test]
    fn tool_shell_joins_command_and_converts_timeout_to_millis() {
        let (name, args) =
            workspace_request(&["shell", "echo", "hi", "there", "--timeout-secs", "12"]);
        assert_eq!(name, "shell");
        assert_eq!(args["command"], json!("echo hi there"));
        assert_eq!(args["timeout_ms"], json!(12_000));
    }

    #[test]
    fn tool_search_parses_flags_and_omits_respect_ignore() {
        let (name, args) = workspace_request(&[
            "search",
            "--query",
            "foo",
            "-C",
            "2",
            "--regex",
            "--files-only",
        ]);
        assert_eq!(name, "search");
        assert_eq!(args["query"], json!("foo"));
        assert_eq!(args["case_sensitive"], json!(false));
        assert_eq!(args["regex"], json!(true));
        assert_eq!(args["files_only"], json!(true));
        assert_eq!(args["context_lines"], json!(2));
        assert_eq!(args.get("respect_ignore").filter(|v| !v.is_null()), None);
    }
}
