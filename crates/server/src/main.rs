use std::path::PathBuf;

use clap::{Parser, Subcommand};

use server::serve_cli::{self, ServeArgs, serve_has_flags};
use server::tls::generate_self_signed_cert;

#[derive(Parser, Debug)]
#[command(
    name = "server",
    version,
    about = "Fleet/ACP bridge server with admin web UI"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Start the fleet/ACP bridge server (optionally with the admin web UI)
    Serve(Box<ServeArgs>),
    /// Generate a self-signed TLS certificate and key
    TlsKeygen {
        #[arg(long, default_value = "./certs")]
        out_dir: PathBuf,
        #[arg(long = "san")]
        sans: Vec<String>,
    },
    /// Internal MCP stdio server for the admin agent
    #[command(name = "admin-mcp", hide = true)]
    AdminMcp {
        #[arg(long)]
        connect: String,
        #[arg(long = "telegram-safe", default_value_t = false)]
        telegram_safe: bool,
        #[arg(long = "with-ask-human", default_value_t = false)]
        with_ask_human: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::TlsKeygen { out_dir, sans } => {
            let cert = out_dir.join("server.crt");
            let key = out_dir.join("server.key");
            generate_self_signed_cert(&sans, &cert, &key)?;
            println!(
                "Certificate: {}\nPrivate key: {}",
                cert.display(),
                key.display()
            );
            Ok(())
        }
        Command::Serve(args) => {
            serve_cli::run(*args, serve_has_flags(std::env::args_os()), true).await
        }
        Command::AdminMcp {
            connect,
            telegram_safe,
            with_ask_human,
        } => {
            server::admin::tools::run_admin_mcp_stdio_with_opts(
                &connect,
                server::admin::tools::AdminMcpOptions {
                    telegram_safe,
                    with_ask_human,
                },
            )
            .await
        }
    }
}
