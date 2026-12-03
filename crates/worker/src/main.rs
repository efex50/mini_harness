use clap::Parser;
use worker::cli::WorkerArgs;
use worker::fleet::worker::run_worker;

#[derive(Parser, Debug)]
#[command(name = "worker", version, about = "Fleet worker daemon")]
struct Cli {
    #[command(flatten)]
    args: WorkerArgs,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Cli::parse().args.into_config()?;
    let code = run_worker(cfg).await?;
    // Warm and parked ACP processes must not outlive the worker.
    harness_agent::tools::subagent_pool::shutdown_session_pool().await;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}
