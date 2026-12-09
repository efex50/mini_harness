use clap::Parser;
use worker::cli::{WorkerArgs, WorkerSubcommand};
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

    #[command(subcommand)]
    action: Option<WorkerSubcommand>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if let Some(action) = cli.action {
        return run_action(action);
    }
    let cfg = cli.args.into_config()?;
    let code = run_worker(cfg).await?;
    // Warm and parked ACP processes must not outlive the worker.
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn run_action(action: WorkerSubcommand) -> anyhow::Result<()> {
    match action {
        WorkerSubcommand::PolicyKeygen(args) => worker::policy_cli::keygen(args),
        WorkerSubcommand::PolicySign(args) => worker::policy_cli::sign(args),
        WorkerSubcommand::AccessLog(args) => worker::cli::print_access_log(args),
        WorkerSubcommand::Install(args) => {
            let report = worker::install::install(args)?;
            println!("mini_harness worker install ({})", report.profile);
            println!("  binary: {}", report.binary_path.display());
            println!("  unit:   {}", report.unit_path.display());
            println!("  token:  {}", report.token_path.display());
            println!("  identity: {}", report.identity_path.display());
            println!();
            print!("{}", report.unit);
            println!();
            for step in worker::install::post_install_steps(&report) {
                println!("next: {step}");
            }
            if !report.wrote {
                println!("(dry run: nothing was written)");
            }
            Ok(())
        }
        WorkerSubcommand::Uninstall(args) => {
            let report = worker::install::uninstall(args)?;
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
