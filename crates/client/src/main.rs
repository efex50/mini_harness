use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};

use client::config::{BackendPreset, HarnessConfig, parse_backend_name};
use client::permission::PermissionMode;
use client::repl::run_repl;
use client::session::{
    OutputFilter, SessionSwitcher, parse_remote_account_arg, parse_remote_role_arg,
    resolve_allowed_tools, resolve_remote_role_and_backend, run_oneshot_with_quota_failover,
};
use client::tls::TlsClientOptions;
use client::tools::{Toolset, WorkspaceGuard, parse_harness_tool_spec};

const DEFAULT_SERVER_PORT: u16 = 7878;

#[derive(Parser, Debug)]
#[command(
    name = "client",
    version,
    about = "REPL / one-shot client for the ACP bridge server",
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Server address as host[:port] (port defaults to 7878)
    #[arg(
        value_name = "HOST[:PORT]",
        env = "MINI_HARNESS_SERVER",
        required = true
    )]
    server: Option<String>,

    #[arg(long, env = "MINI_HARNESS_TOKEN")]
    token: Option<String>,

    #[arg(long, env = "MINI_HARNESS_TLS", default_value_t = false)]
    tls: bool,
    #[arg(long = "tls-ca", value_name = "PATH", env = "MINI_HARNESS_TLS_CA")]
    tls_ca: Option<PathBuf>,
    #[arg(
        long = "tls-server-name",
        value_name = "HOST",
        env = "MINI_HARNESS_TLS_SERVER_NAME"
    )]
    tls_server_name: Option<String>,
    #[arg(
        long = "tls-insecure",
        env = "MINI_HARNESS_TLS_INSECURE",
        default_value_t = false
    )]
    tls_insecure: bool,

    #[arg(long)]
    backend: Option<String>,
    /// Role preset (`fast`, `coder`, `designer`, `research`, `middle-manager`, or `role/backend`) resolved by the server
    #[arg(long, value_name = "ROLE", value_parser = parse_remote_role_arg)]
    role: Option<String>,
    /// Pinned server account name (select-only)
    #[arg(long, value_name = "NAME", value_parser = parse_remote_account_arg)]
    account: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    reasoning: Option<String>,
    #[arg(long, default_value = ".")]
    cwd: PathBuf,
    /// One-shot prompt (omit for interactive REPL)
    #[arg(short, long)]
    prompt: Option<String>,
    /// One-shot output detail: raw | clean | final
    #[arg(long, value_enum, default_value_t = OutputFilter::Raw)]
    output_filter: OutputFilter,
    /// Print only the final assistant text (same as --output-filter final)
    #[arg(long = "final-only", default_value_t = false)]
    final_only: bool,
    /// Suppress status/tool/preview lines (same as --output-filter clean)
    #[arg(long = "quiet-tools", default_value_t = false)]
    quiet_tools: bool,
    /// auto-read | plan | ask | auto-all
    #[arg(long, default_value = "auto-read")]
    permission: String,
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
    #[arg(long, default_value_t = false)]
    repl: bool,
    #[arg(long = "no-history", default_value_t = false)]
    no_history: bool,
    /// Condense shell output through rtk when available
    #[arg(long = "rtk", default_value_t = false)]
    rtk: bool,
    /// Disable rtk shell output condensing
    #[arg(long = "no-rtk", default_value_t = false)]
    no_rtk: bool,
}

fn resolve_output_filter(base: OutputFilter, final_only: bool, quiet_tools: bool) -> OutputFilter {
    if final_only {
        OutputFilter::Final
    } else if quiet_tools {
        OutputFilter::Clean
    } else {
        base
    }
}

fn apply_rtk_preference(enable: bool, disable: bool) {
    if enable {
        client::tools::shell::set_rtk_enabled(true);
    } else if disable {
        client::tools::shell::set_rtk_enabled(false);
    } else if client::settings::load_settings().rtk_condense {
        client::tools::shell::set_rtk_enabled(true);
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Open the isolated Neovim UI: `ui [bridge options] [-- nvim args]`
    #[command(disable_help_flag = true)]
    Ui {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// JSON-RPC stdio bridge used by the Neovim UI
    #[command(name = "nvim-bridge", disable_help_flag = true)]
    NvimBridge {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Internal: stdio MCP proxy spawned by local agent sessions
    #[command(name = "mcp-proxy", hide = true)]
    McpProxy {
        #[arg(long)]
        connect: String,
        /// Only expose these tools (comma-separated; supports tool names, groups, or toolsets)
        #[arg(long, value_delimiter = ',', env = "MINI_HARNESS_MCP_TOOLS")]
        tools: Option<Vec<String>>,
    },
}

fn normalize_server_addr(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('[') {
        return if t.contains("]:") {
            t.to_string()
        } else {
            format!("{t}:{DEFAULT_SERVER_PORT}")
        };
    }
    if t.matches(':').count() > 1 {
        return format!("[{t}]:{DEFAULT_SERVER_PORT}");
    }
    if t.contains(':') {
        t.to_string()
    } else {
        format!("{t}:{DEFAULT_SERVER_PORT}")
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let result = real_main().await;
    if let Err(err) = &result
        && err
            .downcast_ref::<client::accounts::InBandQuotaError>()
            .is_some()
    {
        eprintln!("Error: {err:#}");
        std::process::exit(client::accounts::QUOTA_EXIT_CODE);
    }
    result
}

async fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    client::diag::init_global();
    apply_rtk_preference(cli.rtk, cli.no_rtk);
    let output_filter = resolve_output_filter(cli.output_filter, cli.final_only, cli.quiet_tools);
    match cli.command {
        Some(Commands::Ui { args }) => return client::nvim_launcher::run_ui(&args),
        Some(Commands::NvimBridge { args }) => {
            return client::nvim_bridge::run_from_args(&args).await;
        }
        Some(Commands::McpProxy { connect, tools }) => {
            let tools = tools
                .map(|raw| parse_harness_tool_spec(&raw.join(",")))
                .transpose()?;
            return client::mcp::run_mcp_proxy_stdio_with_tools(&connect, tools).await;
        }
        None => {}
    }
    let permission = PermissionMode::parse(&cli.permission)
        .with_context(|| format!("invalid --permission `{}`", cli.permission))?;
    let preset: Option<BackendPreset> =
        cli.backend.as_deref().map(parse_backend_name).transpose()?;
    let backend_label = cli
        .backend
        .clone()
        .or_else(|| cli.role.as_ref().map(|r| format!("role:{r}")))
        .unwrap_or_else(|| "remote-default".to_string());
    let (remote_role, remote_backend_override) = resolve_remote_role_and_backend(cli.role, preset)?;
    let server = normalize_server_addr(
        cli.server
            .as_deref()
            .context("missing server address HOST[:PORT]")?,
    );
    let remote_tls = {
        let o = TlsClientOptions {
            enabled: cli.tls,
            ca_cert: cli.tls_ca,
            server_name: cli.tls_server_name,
            insecure_skip_verify: cli.tls_insecure,
        };
        if o.is_enabled() { Some(o) } else { None }
    };
    let guard = WorkspaceGuard::new(cli.cwd, cli.allow_outside_workspace)?;
    let interactive = cli.prompt.is_none()
        && (cli.repl || (io::stdout().is_terminal() && io::stdin().is_terminal()));
    let default_toolset = if interactive {
        Toolset::Interactive
    } else {
        Toolset::Cli
    };
    let allowed_tools = resolve_allowed_tools(cli.toolset, cli.tools.as_deref(), default_toolset)?;
    let config = HarnessConfig {
        backend: remote_backend_override.unwrap_or(BackendPreset::Agy),
        custom_cmd: None,
        cwd: guard.root().to_path_buf(),
        model: cli.model,
        reasoning: cli.reasoning,
        permission,
        allow_agent_tools: cli.allow_agent_tools,
        allow_outside_workspace: cli.allow_outside_workspace,
        show_thoughts: cli.show_thoughts,
        disable_mcp: false,
        resume_session: None,
        persist_history: !cli.no_history,
        allowed_tools: Some(allowed_tools),
        account: cli.account,
        role_fallback: None,
    };
    let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
    let switcher = SessionSwitcher {
        base_config: config,
        remote_addr: Some(server.clone()),
        remote_token: cli.token,
        remote_tls,
        remote_backend_override,
        remote_role,
        events_tx,
        interactive,
    };

    if interactive {
        return run_repl(
            None,
            switcher,
            guard,
            events_rx,
            backend_label,
            Some(server),
            cli.show_thoughts,
        )
        .await;
    }
    let prompt = match cli.prompt {
        Some(p) => p,
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .context("failed to read prompt from stdin")?;
            if buf.trim().is_empty() {
                bail!("no prompt provided (use --prompt, --repl, pipe stdin, or run in a TTY)");
            }
            buf
        }
    };
    drop(events_rx);
    run_oneshot_with_quota_failover(
        &switcher,
        &guard,
        prompt,
        cli.show_thoughts,
        output_filter,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn client_cli_parses_and_validates_role_and_account() {
        Cli::command().debug_assert();

        let cli = Cli::try_parse_from([
            "client",
            "127.0.0.1:7878",
            "--role",
            "coder",
            "--account",
            "efe-claude-1",
            "-p",
            "hi",
        ])
        .unwrap();
        assert_eq!(cli.role.as_deref(), Some("coder"));
        assert_eq!(cli.account.as_deref(), Some("efe-claude-1"));

        let role_backend = Cli::try_parse_from([
            "client",
            "efeserver",
            "--role",
            "middle-manager/claude",
            "--backend",
            "claude",
            "--account",
            "work_1",
        ])
        .unwrap();
        assert_eq!(role_backend.role.as_deref(), Some("coder/claude"));
        assert_eq!(role_backend.backend.as_deref(), Some("claude"));
        assert_eq!(role_backend.account.as_deref(), Some("work_1"));

        assert!(Cli::try_parse_from(["client", "host", "--role", "wizard"]).is_err());
        assert!(Cli::try_parse_from(["client", "host", "--role", "coder/custom"]).is_err());
        assert!(Cli::try_parse_from(["client", "host", "--account", ""]).is_err());
        assert!(Cli::try_parse_from(["client", "host", "--account", "../escape"]).is_err());
    }
}
