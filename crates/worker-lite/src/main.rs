use clap::Parser;
use worker::cli::WorkerArgs;
use worker::fleet::worker::run_worker;

#[derive(Parser, Debug)]
#[command(
    name = "worker-lite",
    version,
    about = "Minimal fleet worker daemon (exec, files, health, inventory; no ACP/PTY)"
)]
struct Cli {
    #[command(flatten)]
    args: WorkerArgs,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Cli::parse().args.into_config()?;
    let code = run_worker(cfg).await?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}
