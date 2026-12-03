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
    }
}
