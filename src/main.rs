#[cfg(not(any(feature = "worker", feature = "client", feature = "server")))]
compile_error!("enable at least one of: worker, client, server");

#[cfg(feature = "client")]
use std::io::{self, IsTerminal, Read};
#[cfg(feature = "admin-web")]
use std::net::SocketAddr;
#[cfg(feature = "client")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(feature = "server")]
use std::sync::Arc;

#[cfg(feature = "client")]
use anyhow::Context;
use anyhow::bail;
use clap::{Args, Parser, Subcommand, ValueEnum};

#[cfg(feature = "client")]
use mini_harness::acp::AcpSession;
#[cfg(feature = "admin-web")]
use mini_harness::admin::agent::AdminAgentConfig;
#[cfg(feature = "admin-web")]
use mini_harness::admin::{AdminServerConfig, ShellRecording, run_admin_server};
#[cfg(any(feature = "client", feature = "server"))]
use mini_harness::config::BackendPreset;
#[cfg(feature = "client")]
use mini_harness::config::HarnessConfig;
#[cfg(any(feature = "client", feature = "worker"))]
use mini_harness::config::PermissionMode;
#[cfg(feature = "client")]
use mini_harness::fleet::ctl::{
    EXIT_CTL_ERR, OutputFormat, parse_duration_arg, parse_octal_mode, run_fleet_cancel,
    run_fleet_exec, run_fleet_list, run_fleet_ls, run_fleet_prompt, run_fleet_pull, run_fleet_push,
    run_fleet_tool,
};
#[cfg(feature = "client")]
use mini_harness::fleet::proto::AdvisorPolicy;
#[cfg(feature = "server")]
use mini_harness::fleet::proto::FleetServerConfig;
#[cfg(feature = "server")]
use mini_harness::fleet::server::FleetState;
#[cfg(feature = "server")]
use mini_harness::fleet::tokens::TokenStore;
#[cfg(feature = "worker")]
use mini_harness::fleet::worker::{WorkerConfig, default_worker_id, run_worker};
#[cfg(feature = "client")]
use mini_harness::history::HistoryStore;
use mini_harness::mcp::{run_mcp_proxy_stdio, run_mcp_stdio_server};
#[cfg(feature = "server")]
use mini_harness::remote::{ServerConfig, run_server_with_state};
#[cfg(feature = "client")]
use mini_harness::repl::run_repl;
#[cfg(feature = "client")]
use mini_harness::session::{OutputFilter, SessionSwitcher, run_oneshot};
use mini_harness::settings::{
    HarnessSettings, default_settings_path, format_advisor_model_setting,
    format_compact_model_setting, load_settings, parse_model_spec, save_settings,
};
#[cfg(any(feature = "client", feature = "worker", feature = "admin-web"))]
use mini_harness::tls::TlsClientOptions;
#[cfg(feature = "server")]
use mini_harness::tls::{TlsServerOptions, generate_self_signed_cert};
use mini_harness::tools::WorkspaceGuard;
use mini_harness::tools::edit::{EditArgs, run_edit};
use mini_harness::tools::ls::{LsArgs, run_ls};
use mini_harness::tools::read::{ReadArgs, run_read};
use mini_harness::tools::search::{SearchArgs, run_search};
use mini_harness::tools::shell::{ShellArgs, run_shell};
use mini_harness::tools::subagent::{SubagentArgs, run_subagent};

#[cfg(feature = "server")]
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliShellRecording {
    Off,
    Optional,
    Required,
}

#[cfg(feature = "admin-web")]
impl From<CliShellRecording> for ShellRecording {
    fn from(val: CliShellRecording) -> Self {
        match val {
            CliShellRecording::Off => Self::Off,
            CliShellRecording::Optional => Self::Optional,
            CliShellRecording::Required => Self::Required,
        }
    }
}

#[cfg(any(feature = "client", feature = "server"))]
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliBackend {
    Agy,
    Gemini,
    Claude,
    #[value(name = "claude-adapter")]
    ClaudeAdapter,
    #[value(name = "opencode")]
    OpenCode,
    Custom,
}

#[cfg(any(feature = "client", feature = "server"))]
impl From<CliBackend> for BackendPreset {
    fn from(value: CliBackend) -> Self {
        match value {
            CliBackend::Agy => BackendPreset::Agy,
            CliBackend::Gemini => BackendPreset::Gemini,
            CliBackend::Claude => BackendPreset::Claude,
            CliBackend::ClaudeAdapter => BackendPreset::ClaudeAdapter,
            CliBackend::OpenCode => BackendPreset::OpenCode,
            CliBackend::Custom => BackendPreset::Custom,
        }
    }
}

#[cfg(feature = "client")]
impl CliBackend {
    fn label(self) -> &'static str {
        match self {
            CliBackend::Agy => "agy",
            CliBackend::Gemini => "gemini",
            CliBackend::Claude => "claude",
            CliBackend::ClaudeAdapter => "claude-adapter",
            CliBackend::OpenCode => "opencode",
            CliBackend::Custom => "custom",
        }
    }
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
    #[arg(long, env = "MINI_HARNESS_TLS", default_value_t = false)]
    tls: bool,

    /// Custom CA certificate PEM for self-signed/private servers
    #[arg(long = "tls-ca", value_name = "PATH", env = "MINI_HARNESS_TLS_CA")]
    tls_ca: Option<PathBuf>,

    /// Override TLS SNI hostname
    #[arg(
        long = "tls-server-name",
        value_name = "HOST",
        env = "MINI_HARNESS_TLS_SERVER_NAME"
    )]
    tls_server_name: Option<String>,

    /// Skip TLS certificate verification (dev/testing only)
    #[arg(
        long = "tls-insecure",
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

#[derive(Parser, Debug)]
#[command(
    name = "mini_harness",
    version,
    about = "Minimal ACP CLI harness",
    after_help = "Examples:\n  mini_harness --backend agy\n  mini_harness --backend claude --model sonnet --reasoning high --repl\n  mini_harness tls-keygen --out-dir ./certs --san 127.0.0.1 --san myhost\n  mini_harness serve --listen 0.0.0.0:7878 --token secret --worker-token wsec --ctl-token csec --tls-cert ./certs/server.crt --tls-key ./certs/server.key\n  mini_harness connect 127.0.0.1:7878 --token secret --tls-ca ./certs/server.crt --reasoning medium\n  mini_harness worker 127.0.0.1:7878 --token wsec --tls-ca ./certs/server.crt --tag gpu --cwd /path/to/repo\n  mini_harness fleet -s 127.0.0.1:7878 --token csec --tls-ca ./certs/server.crt list\n  mini_harness fleet -s 127.0.0.1:7878 exec all -- uname -a\n  mini_harness fleet -s 127.0.0.1:7878 prompt tag:gpu --reasoning high -p \"check gpu status\"\n  mini_harness settings compact-model claude/haiku\n  mini_harness history && mini_harness -c"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[cfg(feature = "client")]
    #[arg(long, value_enum, default_value_t = CliBackend::Agy)]
    backend: CliBackend,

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

    #[cfg(feature = "client")]
    #[arg(long, default_value_t = false)]
    allow_outside_workspace: bool,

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

    /// Start remote ACP bridge server
    #[cfg(feature = "server")]
    #[command(
        after_help = "Examples:\n  mini_harness serve\n  mini_harness serve --listen 0.0.0.0:7878 --backend agy --token secret\n  mini_harness serve --listen 0.0.0.0:7878 --backend claude"
    )]
    Serve {
        /// Address to listen on (default: 127.0.0.1:7878; port defaults to 7878 if omitted)
        #[arg(long, short = 'l', default_value = "127.0.0.1:7878")]
        listen: String,

        #[arg(long, value_enum, default_value_t = CliBackend::Agy)]
        backend: CliBackend,

        #[arg(long)]
        cmd: Option<String>,

        #[arg(long, env = "MINI_HARNESS_TOKEN")]
        token: Option<String>,

        #[arg(long, env = "MINI_HARNESS_WORKER_TOKEN")]
        worker_token: Option<String>,

        #[arg(long, env = "MINI_HARNESS_CTL_TOKEN")]
        ctl_token: Option<String>,

        #[arg(long, default_value_t = 8usize)]
        max_acp: usize,

        /// Idle seconds after which a `connect` client releases its ACP slot (0 = never)
        #[arg(long, default_value_t = mini_harness::remote::DEFAULT_IDLE_RELEASE_SECS)]
        remote_idle_release_secs: u64,

        #[arg(long, hide = true)]
        heartbeat_secs: Option<u64>,

        #[arg(long, default_value_t = false)]
        allow_agent_tools: bool,

        /// PEM certificate chain path to enable server TLS
        #[arg(long = "tls-cert", value_name = "PATH", env = "MINI_HARNESS_TLS_CERT")]
        tls_cert: Option<PathBuf>,

        /// PEM private key path to enable server TLS
        #[arg(long = "tls-key", value_name = "PATH", env = "MINI_HARNESS_TLS_KEY")]
        tls_key: Option<PathBuf>,

        /// HTTP/HTTPS admin UI listen address (e.g. 127.0.0.1:7879)
        #[arg(
            long = "admin-listen",
            value_name = "ADDR",
            env = "MINI_HARNESS_ADMIN_LISTEN"
        )]
        admin_listen: Option<String>,

        /// Static admin token for the web UI (auto-generated if omitted)
        #[arg(
            long = "admin-token",
            value_name = "TOKEN",
            env = "MINI_HARNESS_ADMIN_TOKEN"
        )]
        admin_token: Option<String>,

        /// Additional allowed Host header value(s) for the admin UI
        #[arg(long = "admin-host", value_name = "HOST")]
        admin_host: Vec<String>,

        /// Allow binding admin UI to a non-loopback address without TLS
        #[arg(long = "admin-insecure", default_value_t = false)]
        admin_insecure: bool,

        /// Persistent managed token store path (tokens.json)
        #[arg(
            long = "token-store",
            value_name = "PATH",
            env = "MINI_HARNESS_TOKEN_STORE"
        )]
        token_store: Option<PathBuf>,

        /// Persistent audit log path (audit.jsonl); defaults next to the token store
        #[arg(
            long = "audit-log",
            value_name = "PATH",
            env = "MINI_HARNESS_AUDIT_LOG",
            conflicts_with = "no_audit_log"
        )]
        audit_log: Option<PathBuf>,

        /// Keep the audit log in memory only (no file)
        #[arg(long = "no-audit-log", default_value_t = false)]
        no_audit_log: bool,

        /// Auto-approve admin agent actions (except token revocation)
        #[arg(long = "admin-agent-autoapprove", default_value_t = false)]
        admin_agent_autoapprove: bool,

        /// Require admin approval before unknown workers can join the fleet
        #[arg(long = "require-worker-approval", default_value_t = false)]
        require_worker_approval: bool,

        /// Reject legacy static worker tokens (`--worker-token` / `--token` for workers); require activation tokens
        #[arg(
            long = "disable-legacy-worker-token",
            default_value_t = false,
            env = "MINI_HARNESS_DISABLE_LEGACY_WORKER_TOKEN"
        )]
        disable_legacy_worker_token: bool,

        /// Server-side asciinema shell session recording policy (off, optional, required)
        #[arg(
            long = "shell-recording",
            value_enum,
            default_value_t = CliShellRecording::Optional,
            env = "MINI_HARNESS_SHELL_RECORDING"
        )]
        shell_recording: CliShellRecording,

        /// Also record client input ("i" events) in shell recordings (off by default; may capture passwords)
        #[arg(long = "shell-record-input", default_value_t = false)]
        shell_record_input: bool,
    },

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

        #[arg(long, value_enum)]
        backend: Option<CliBackend>,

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

    /// List saved conversation sessions
    #[cfg(feature = "client")]
    History {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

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
    },

    /// Internal MCP stdio server for the web admin agent
    #[cfg(feature = "admin-web")]
    #[command(name = "admin-mcp", hide = true)]
    AdminMcp {
        #[arg(long)]
        connect: String,
    },

    /// Connect to a fleet server as a worker node
    #[cfg(feature = "worker")]
    Worker {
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

        #[arg(long, env = "MINI_HARNESS_WORKER_TOKEN")]
        token: Option<String>,

        /// One-time or multi-use worker activation token (`mht_...`) for Ed25519 enrollment
        #[arg(long = "activation-token", env = "MINI_HARNESS_ACTIVATION_TOKEN")]
        activation_token: Option<String>,

        /// Path to persisted Ed25519 worker identity file (`worker-identity.json`)
        #[arg(
            long = "identity-file",
            value_name = "PATH",
            env = "MINI_HARNESS_WORKER_IDENTITY"
        )]
        identity_file: Option<PathBuf>,

        /// Human-readable worker name hint sent during activation
        #[arg(long = "name")]
        name: Option<String>,

        /// Rotate the worker's Ed25519 keypair on connect using the existing identity
        #[arg(long = "rotate-key", default_value_t = false)]
        rotate_key: bool,

        /// Re-activate this worker using a reactivation token
        #[arg(long = "reactivate", default_value_t = false)]
        reactivate: bool,

        #[command(flatten)]
        tls: TlsClientArgs,

        #[arg(long)]
        id: Option<String>,

        #[arg(long = "tag")]
        tag: Vec<String>,

        #[arg(long, default_value = ".")]
        cwd: PathBuf,

        #[arg(long, value_enum, default_value_t = CliPermission::AutoRead)]
        permission: CliPermission,

        #[arg(long, default_value_t = false)]
        allow_outside_workspace: bool,

        #[arg(long)]
        allow_tools: Option<String>,

        #[arg(long, default_value_t = false)]
        no_prompt: bool,

        /// Let the fleet server drain/undrain/shutdown/restart this worker remotely
        /// (`restart` exits with code 75; run under a supervisor such as systemd
        /// `Restart=on-failure` or `Restart=always`)
        #[arg(long = "allow-remote-control", default_value_t = false)]
        allow_remote_control: bool,

        /// Allow the fleet admin to open interactive PTY shells (sandboxed like the shell tool);
        /// separate from --allow-remote-control
        #[arg(long = "allow-remote-shell", default_value_t = false)]
        allow_remote_shell: bool,

        /// Allow the fleet admin to upload files into this worker's workspace
        /// (separate from --allow-remote-shell; paths are limited by the workspace guard)
        #[arg(long = "allow-remote-upload", default_value_t = false)]
        allow_remote_upload: bool,

        /// Maximum concurrent interactive PTY shells on this worker
        #[arg(long = "max-shells", default_value_t = 2)]
        max_shells: usize,

        /// Kill an idle interactive PTY shell after this many seconds without input (0 = disabled)
        #[arg(long = "shell-idle-secs", default_value_t = 900)]
        shell_idle_secs: u64,

        /// Hard maximum lifetime in seconds for an interactive PTY shell (0 = disabled)
        #[arg(long = "shell-max-secs", default_value_t = 0)]
        shell_max_secs: u64,

        #[arg(long, default_value_t = 1)]
        max_tasks: usize,

        #[arg(long, default_value_t = 8)]
        max_inflight: usize,

        #[arg(long, default_value_t = 1800)]
        max_task_secs: u64,

        /// In --permission ask mode, how long a forwarded permission request waits for an operator decision before it is denied
        #[arg(long = "approval-timeout-secs", default_value_t = 120)]
        approval_timeout_secs: u64,

        #[arg(long = "no-history", default_value_t = false)]
        no_history: bool,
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

    /// Direct local tool execution for testing
    Tool(ToolCli),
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
    #[arg(
        short = 's',
        long = "server",
        value_name = "HOST[:PORT]",
        env = "MINI_HARNESS_SERVER",
        default_value = "127.0.0.1:7878"
    )]
    server: String,

    #[arg(long, env = "MINI_HARNESS_CTL_TOKEN")]
    token: Option<String>,

    #[command(flatten)]
    tls: TlsClientArgs,

    #[command(subcommand)]
    subcommand: FleetSubcommand,
}

#[cfg(feature = "client")]
#[derive(Subcommand, Debug)]
enum FleetSubcommand {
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
    /// List a directory in one worker's workspace
    Ls {
        worker: String,
        path: Option<String>,
        #[arg(long, default_value_t = false)]
        json: bool,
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
    /// List directory contents
    Ls {
        #[arg(default_value = None)]
        path: Option<String>,
    },
    /// Read file lines
    Read {
        path: String,
        #[arg(long)]
        offset: Option<usize>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Edit a file via exact string replacement
    Edit {
        path: String,
        #[arg(long = "old")]
        old_text: String,
        #[arg(long = "new")]
        new_text: String,
    },
    /// Execute a shell command inside workspace
    Shell {
        #[arg(required = true, num_args = 1..)]
        command: Vec<String>,
        #[arg(long)]
        timeout_secs: Option<u64>,
    },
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
    /// Search files in workspace (grep/glob)
    Search {
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        glob: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long, default_value_t = false)]
        case_sensitive: bool,
        #[arg(long)]
        max_results: Option<usize>,
        #[arg(long, default_value_t = false)]
        regex: bool,
        #[arg(short = 'C', long = "context")]
        context_lines: Option<usize>,
        #[arg(long, default_value_t = false)]
        files_only: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let result = real_main().await;
    // Subagent ACP processes parked in the idle pool must not outlive the harness.
    mini_harness::tools::subagent_pool::shutdown_session_pool().await;
    result
}

async fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    #[cfg(feature = "client")]
    {
        apply_rtk_preference(cli.rtk, cli.no_rtk);
    }
    #[cfg(feature = "client")]
    let cli_output_filter =
        resolve_output_filter(cli.output_filter, cli.final_only, cli.quiet_tools);

    match cli.command {
        #[cfg(feature = "server")]
        Some(Commands::Serve {
            listen,
            backend,
            cmd,
            token,
            worker_token,
            ctl_token,
            max_acp,
            remote_idle_release_secs,
            heartbeat_secs,
            allow_agent_tools,
            tls_cert,
            tls_key,
            admin_listen,
            admin_token,
            admin_host,
            admin_insecure,
            token_store,
            audit_log,
            no_audit_log,
            admin_agent_autoapprove,
            require_worker_approval,
            disable_legacy_worker_token,
            shell_recording,
            shell_record_input,
        }) => {
            if worker_token.is_some() && disable_legacy_worker_token {
                bail!("cannot pass both --worker-token and --disable-legacy-worker-token");
            }
            if worker_token.is_some() {
                eprintln!(
                    "[fleet] WARNING: --worker-token is a legacy shared static token; prefer per-worker activation tokens (or pass --disable-legacy-worker-token)."
                );
            }
            let tls = match (tls_cert, tls_key) {
                (Some(cert_path), Some(key_path)) => Some(TlsServerOptions {
                    cert_path,
                    key_path,
                }),
                (None, None) => None,
                _ => bail!("both --tls-cert and --tls-key must be provided together"),
            };
            let effective_backend = if cmd.is_some() {
                BackendPreset::Custom
            } else {
                backend.into()
            };
            let resolved_token_store = token_store.or_else(|| {
                admin_listen
                    .as_ref()
                    .map(|_| TokenStore::default_token_store_path())
            });
            let audit_log_path = if no_audit_log {
                None
            } else {
                audit_log.or_else(|| {
                    resolved_token_store
                        .as_deref()
                        .map(mini_harness::fleet::audit::default_audit_path_for)
                })
            };
            match &audit_log_path {
                Some(p) => eprintln!("audit log: {}", p.display()),
                None => eprintln!("audit log: memory only (not persisted)"),
            }
            let mut fleet = FleetServerConfig {
                worker_token,
                ctl_token,
                token_store_path: resolved_token_store,
                audit_log_path,
                max_acp,
                require_worker_approval,
                disable_legacy_worker_token,
                ..FleetServerConfig::default()
            };
            if let Some(secs) = heartbeat_secs {
                let hb = std::time::Duration::from_secs(secs.max(1));
                fleet.heartbeat = hb;
                fleet.ping_timeout = fleet.ping_timeout.min(hb);
            }
            let cfg = ServerConfig {
                listen: normalize_server_addr(&listen),
                token,
                default_backend: effective_backend,
                custom_cmd: cmd,
                allow_agent_tools,
                fleet,
                tls,
                idle_release: std::time::Duration::from_secs(remote_idle_release_secs),
            };
            let state = Arc::new(FleetState::try_new(cfg.fleet.clone(), cfg.token.clone())?);
            if let Some(raw_admin_listen) = admin_listen {
                #[cfg(feature = "admin-web")]
                {
                    let fleet_addr = loopback_connect_addr(&cfg.listen);
                    let fleet_tls = cfg.tls.as_ref().map(|t| TlsClientOptions {
                        enabled: true,
                        ca_cert: Some(t.cert_path.clone()),
                        server_name: None,
                        insecure_skip_verify: true,
                    });
                    let admin_cfg = AdminServerConfig {
                        listen: normalize_port_addr(&raw_admin_listen, DEFAULT_ADMIN_PORT),
                        admin_token,
                        extra_hosts: admin_host,
                        tls: cfg.tls.clone(),
                        insecure_non_loopback: admin_insecure,
                        step_up_window: None,
                        agent_cfg: AdminAgentConfig {
                            default_backend: cfg.default_backend,
                            custom_cmd: cfg.custom_cmd.clone(),
                            fleet_addr,
                            fleet_tls,
                            autoapprove: admin_agent_autoapprove,
                        },
                        shell_recording: shell_recording.into(),
                        shell_record_input,
                    };
                    let admin_core = state.admin_core();
                    tokio::try_join!(
                        run_server_with_state(cfg, state),
                        run_admin_server(admin_cfg, admin_core),
                    )?;
                    Ok(())
                }
                #[cfg(not(feature = "admin-web"))]
                {
                    let _ = (
                        raw_admin_listen,
                        admin_token,
                        admin_host,
                        admin_insecure,
                        admin_agent_autoapprove,
                        shell_recording,
                        shell_record_input,
                    );
                    bail!("--admin-listen requires the `admin-web` feature");
                }
            } else {
                let _ = (
                    admin_token,
                    admin_host,
                    admin_insecure,
                    admin_agent_autoapprove,
                    shell_recording,
                    shell_record_input,
                );
                run_server_with_state(cfg, state).await
            }
        }
        #[cfg(feature = "client")]
        Some(Commands::Connect {
            server_pos,
            server_flag,
            token,
            tls,
            backend,
            model,
            reasoning,
            cwd,
            prompt,
            permission,
            allow_agent_tools,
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
            let preset_opt: Option<BackendPreset> = backend.map(Into::into);
            let backend_label = backend
                .map(|b| b.label().to_string())
                .unwrap_or_else(|| "remote-default".to_string());
            let config = HarnessConfig {
                backend: preset_opt.unwrap_or(BackendPreset::Agy),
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
            };
            let use_repl = should_use_repl(repl);
            let interactive = prompt.is_none()
                && (use_repl || (io::stdout().is_terminal() && io::stdin().is_terminal()));
            let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
            let switcher = SessionSwitcher {
                base_config: config,
                remote_addr: Some(server.clone()),
                remote_token: token,
                remote_tls,
                remote_backend_override: preset_opt,
                events_tx,
                interactive,
            };
            let initial_session = if interactive {
                None
            } else {
                Some(switcher.connect_initial(&guard).await?)
            };

            run_interactive_or_oneshot(
                initial_session,
                switcher,
                guard,
                events_rx,
                prompt,
                backend_label,
                Some(server),
                show_thoughts,
                use_repl,
                output_filter,
            )
            .await
        }
        #[cfg(feature = "client")]
        Some(Commands::History { cwd, limit }) => print_history_command(cwd, limit),
        Some(Commands::McpServe {
            root,
            allow_outside_workspace,
            tools,
        }) => {
            let guard = WorkspaceGuard::new(root, allow_outside_workspace)?;
            run_mcp_stdio_server(guard, tools).await
        }
        Some(Commands::McpProxy { connect }) => run_mcp_proxy_stdio(&connect).await,
        #[cfg(feature = "admin-web")]
        Some(Commands::AdminMcp { connect }) => {
            mini_harness::admin::tools::run_admin_mcp_stdio(&connect).await
        }
        #[cfg(feature = "worker")]
        Some(Commands::Worker {
            server_pos,
            server_flag,
            token,
            activation_token,
            identity_file,
            name,
            rotate_key,
            reactivate,
            tls,
            id,
            tag,
            cwd,
            permission,
            allow_outside_workspace,
            allow_tools,
            no_prompt,
            allow_remote_control,
            allow_remote_shell,
            allow_remote_upload,
            max_shells,
            shell_idle_secs,
            shell_max_secs,
            max_tasks,
            max_inflight,
            max_task_secs,
            approval_timeout_secs,
            no_history,
        }) => {
            let raw_server = server_pos.or(server_flag).ok_or_else(|| {
                anyhow::anyhow!(
                    "missing server address (usage: mini_harness worker <host[:port]> or --server <host[:port]>)"
                )
            })?;
            let server = normalize_server_addr(&raw_server);
            let parsed_tools = allow_tools.map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            });
            let cfg = WorkerConfig {
                server,
                token,
                activation_token,
                identity_file,
                worker_name: name,
                rotate_key,
                reactivate,
                tls: tls.into_options(),
                id: id.unwrap_or_else(default_worker_id),
                tags: tag,
                cwd,
                permission: permission.into(),
                allow_outside_workspace,
                allow_tools: parsed_tools,
                allow_prompt: !no_prompt,
                max_tasks,
                max_inflight,
                max_task_secs,
                approval_timeout_secs,
                persist_history: !no_history,
                allow_remote_control,
                allow_remote_shell,
                allow_remote_upload,
                max_shells,
                shell_idle_secs,
                shell_max_secs,
            };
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
        Some(Commands::Ui { args }) => mini_harness::nvim_launcher::run_ui(&args),
        #[cfg(feature = "client")]
        Some(Commands::NvimBridge { args }) => {
            mini_harness::nvim_bridge::run_from_args(&args).await
        }
        #[cfg(feature = "server")]
        Some(Commands::TlsKeygen { out_dir, sans }) => run_tls_keygen(out_dir, sans),
        Some(Commands::Settings { action }) => run_settings_command(action),
        Some(Commands::Tool(tool_cli)) => run_local_tool(tool_cli).await,
        None => {
            #[cfg(feature = "client")]
            {
                let guard = WorkspaceGuard::new(cli.cwd, cli.allow_outside_workspace)?;
                let resume_session =
                    resolve_resume_arg(cli.resume, cli.continue_last, guard.root())?;
                let effective_backend = if cli.cmd.is_some() {
                    BackendPreset::Custom
                } else {
                    cli.backend.into()
                };
                let backend_label = if let Some(cmd) = &cli.cmd {
                    format!("custom:{cmd}")
                } else {
                    cli.backend.label().to_string()
                };
                let config = HarnessConfig {
                    backend: effective_backend,
                    custom_cmd: cli.cmd,
                    cwd: guard.root().to_path_buf(),
                    model: cli.model,
                    reasoning: cli.reasoning,
                    permission: cli.permission.into(),
                    allow_agent_tools: cli.allow_agent_tools,
                    allow_outside_workspace: cli.allow_outside_workspace,
                    show_thoughts: cli.show_thoughts,
                    disable_mcp: cli.no_mcp,
                    resume_session,
                    persist_history: !cli.no_history,
                };
                let use_repl = should_use_repl(cli.repl);
                let interactive = cli.prompt.is_none()
                    && (use_repl || (io::stdout().is_terminal() && io::stdin().is_terminal()));
                let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
                let switcher = SessionSwitcher {
                    base_config: config,
                    remote_addr: None,
                    remote_token: None,
                    remote_tls: None,
                    remote_backend_override: None,
                    events_tx,
                    interactive,
                };
                let initial_session = if interactive {
                    None
                } else {
                    Some(switcher.connect_initial(&guard).await?)
                };
                run_interactive_or_oneshot(
                    initial_session,
                    switcher,
                    guard,
                    events_rx,
                    cli.prompt,
                    backend_label,
                    None,
                    cli.show_thoughts,
                    use_repl,
                    cli_output_filter,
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

const DEFAULT_SERVER_PORT: u16 = 7878;
#[cfg(feature = "admin-web")]
const DEFAULT_ADMIN_PORT: u16 = 7879;

fn normalize_server_addr(raw: &str) -> String {
    normalize_port_addr(raw, DEFAULT_SERVER_PORT)
}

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

#[cfg(feature = "admin-web")]
fn loopback_connect_addr(listen_addr: &str) -> String {
    if let Ok(sock) = listen_addr.parse::<SocketAddr>()
        && sock.ip().is_unspecified()
    {
        return match sock {
            SocketAddr::V4(v4) => format!("127.0.0.1:{}", v4.port()),
            SocketAddr::V6(v6) => format!("[::1]:{}", v6.port()),
        };
    }
    listen_addr.to_string()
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
#[allow(clippy::too_many_arguments)]
async fn run_interactive_or_oneshot(
    initial_session: Option<AcpSession>,
    switcher: SessionSwitcher,
    guard: WorkspaceGuard,
    events: tokio::sync::mpsc::UnboundedReceiver<mini_harness::acp::callbacks::HarnessEvent>,
    prompt: Option<String>,
    backend_label: String,
    remote_addr: Option<String>,
    show_thoughts: bool,
    use_repl: bool,
    output_filter: OutputFilter,
) -> anyhow::Result<()> {
    if let Some(prompt_text) = prompt {
        let session = match initial_session {
            Some(s) => s,
            None => switcher.connect_initial(&guard).await?,
        };
        drop(switcher);
        return run_oneshot(session, events, prompt_text, show_thoughts, output_filter).await;
    }

    if use_repl || (io::stdout().is_terminal() && io::stdin().is_terminal()) {
        return run_repl(
            initial_session,
            switcher,
            guard,
            events,
            backend_label,
            remote_addr,
            show_thoughts,
        )
        .await;
    }

    let mut stdin_prompt = String::new();
    io::stdin()
        .read_to_string(&mut stdin_prompt)
        .context("Failed to read prompt from stdin")?;
    if stdin_prompt.trim().is_empty() {
        bail!("No prompt provided (use --prompt, --repl, pipe stdin, or run in a TTY)");
    }
    let session = match initial_session {
        Some(s) => s,
        None => switcher.connect_initial(&guard).await?,
    };
    drop(switcher);
    run_oneshot(session, events, stdin_prompt, show_thoughts, output_filter).await
}

async fn run_local_tool(tool_cli: ToolCli) -> anyhow::Result<()> {
    let guard = WorkspaceGuard::new(tool_cli.cwd, tool_cli.allow_outside_workspace)?;
    let output = match tool_cli.subcommand {
        ToolSubcommand::Ls { path } => run_ls(
            &guard,
            LsArgs {
                path,
                ..Default::default()
            },
        )?,
        ToolSubcommand::Read {
            path,
            offset,
            limit,
        } => run_read(
            &guard,
            ReadArgs {
                path,
                offset,
                limit,
                max_line_chars: None,
            },
        )?,
        ToolSubcommand::Edit {
            path,
            old_text,
            new_text,
        } => run_edit(
            &guard,
            EditArgs {
                path,
                old_text,
                new_text,
                replace_all: None,
                create_if_missing: Some(true),
                overwrite: None,
                content: None,
                edits: None,
                expected_hash: None,
            },
        )?,
        ToolSubcommand::Shell {
            command,
            timeout_secs,
        } => {
            run_shell(
                &guard,
                ShellArgs {
                    command: command.join(" "),
                    cwd: None,
                    timeout_ms: timeout_secs.map(|s| s.saturating_mul(1000)),
                    max_output: None,
                    sandbox: None,
                },
            )
            .await?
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
                },
            )
            .await?
        }
        ToolSubcommand::Search {
            query,
            glob,
            path,
            case_sensitive,
            max_results,
            regex,
            context_lines,
            files_only,
        } => run_search(
            &guard,
            SearchArgs {
                query,
                glob,
                path,
                case_sensitive: Some(case_sensitive),
                max_results,
                respect_ignore: None,
                regex: Some(regex),
                context_lines,
                files_only: Some(files_only),
            },
        )?,
    };
    println!("{output}");
    Ok(())
}

#[cfg(feature = "client")]
async fn run_fleet_command(fleet_cli: FleetCli) -> i32 {
    let server = normalize_server_addr(&fleet_cli.server);
    let token = fleet_cli.token;
    let tls = fleet_cli.tls.into_options();
    match fleet_cli.subcommand {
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
                Some(AdvisorPolicy {
                    enabled: true,
                    backend: adv_backend,
                    model: adv_model,
                    reasoning: settings.advisor_reasoning,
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
        FleetSubcommand::Ls { worker, path, json } => {
            run_fleet_ls(&server, token, tls, worker, path, json).await
        }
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
