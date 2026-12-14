//! `mini_harness update` and `mini_harness version`: human-only self-update entry points.
//!
//! `source`, `binary` and `rollback` refuse inside a subagent. Agents can only request an
//! update through the MainAgent `update_request` tool, which needs human approval.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use server::fleet::tokens::TokenStore;
use server::serve_config::{CONFIG_FILE_NAME, ServeConfig};
use server::update::{self, UpdateConfig, UpdateInitiator, UpdateMode};

/// Binaries installed into `install_dir` that `rollback` restores.
const INSTALLED_BINARIES: [&str; 2] = ["mini_harness", "worker-lite"];

#[derive(Args, Debug)]
pub struct UpdateArgs {
    #[command(subcommand)]
    pub action: UpdateSubcommand,
}

#[derive(Subcommand, Debug)]
pub enum UpdateSubcommand {
    /// Build the source checkout and install it (optionally fast-forwarding first)
    Source {
        /// Fast-forward from the configured remote before building
        #[arg(long)]
        pull: bool,
        /// Retired no-op (the web UI no longer exists); accepted so old scripts keep working
        #[arg(long, hide = true)]
        no_web: bool,
    },
    /// Install a prebuilt binary (SHA-256 and ELF checked)
    Binary {
        /// HTTPS URL or local path allowed by [update] settings
        #[arg(long)]
        source: String,
        #[arg(long)]
        sha256: String,
        #[arg(long)]
        worker_lite_source: Option<String>,
        #[arg(long)]
        worker_lite_sha256: Option<String>,
    },
    /// Show the running build and update settings
    Status,
    /// Restore the previous mini_harness and worker-lite binaries and restart services
    Rollback,
    /// Run a detached update job (internal; started by systemd-run)
    #[command(hide = true)]
    Apply {
        #[arg(long)]
        job: PathBuf,
        /// Expected SHA-256 of the job file (set by the launcher)
        #[arg(long)]
        job_sha256: Option<String>,
    },
}

pub async fn run(args: UpdateArgs) -> Result<()> {
    match args.action {
        UpdateSubcommand::Source { pull, no_web: _ } => {
            refuse_if_subagent()?;
            let (cfg, data_dir) = load_context()?;
            submit(
                &cfg,
                &data_dir,
                UpdateMode::Source {
                    pull,
                    build_web: false,
                },
            )
        }
        UpdateSubcommand::Binary {
            source,
            sha256,
            worker_lite_source,
            worker_lite_sha256,
        } => {
            refuse_if_subagent()?;
            let (cfg, data_dir) = load_context()?;
            submit(
                &cfg,
                &data_dir,
                UpdateMode::Binary {
                    source,
                    sha256,
                    worker_lite_source,
                    worker_lite_sha256,
                },
            )
        }
        UpdateSubcommand::Status => status(),
        UpdateSubcommand::Rollback => {
            refuse_if_subagent()?;
            rollback()
        }
        UpdateSubcommand::Apply { job, job_sha256 } => {
            update::run_apply_job(&job, job_sha256.as_deref()).await
        }
    }
}

/// Prints the build identity; `--json` emits the machine-readable form.
pub fn print_version(json_out: bool) -> Result<()> {
    let info = update::build_version_info();
    if json_out {
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        println!(
            "mini_harness {} ({})",
            info["version"].as_str().unwrap_or("unknown"),
            info["git_sha"].as_str().unwrap_or("unknown")
        );
    }
    Ok(())
}

/// Mutations are human-only: refuse when running inside a subagent.
fn refuse_if_subagent() -> Result<()> {
    let depth = std::env::var("MINI_HARNESS_SUBAGENT_DEPTH")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    if depth > 0 {
        bail!("self-update is human-only; refusing inside a subagent");
    }
    Ok(())
}

/// Update settings from `./serve.toml` (defaults when absent) and the server data directory.
///
/// The data directory is the parent of the token store, matching how the server derives it.
fn load_context() -> Result<(UpdateConfig, PathBuf)> {
    let config_path = Path::new(CONFIG_FILE_NAME);
    let serve = if config_path.is_file() {
        Some(ServeConfig::load(config_path)?)
    } else {
        None
    };
    let cfg = serve.as_ref().map(|s| s.update.clone()).unwrap_or_default();
    let token_store = serve
        .as_ref()
        .and_then(|s| s.token_store.clone())
        .unwrap_or_else(TokenStore::default_token_store_path);
    let data_dir = token_store
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    Ok((cfg, data_dir))
}

fn submit(cfg: &UpdateConfig, data_dir: &Path, mode: UpdateMode) -> Result<()> {
    let summary = mode.summary();
    let id = update::submit_update(cfg, data_dir, mode, UpdateInitiator::Cli, "cli")?;
    println!("update {id} submitted: {summary}");
    Ok(())
}

fn status() -> Result<()> {
    let (cfg, _) = load_context()?;
    let mut info = update::build_version_info();
    if let Some(obj) = info.as_object_mut() {
        obj.insert(
            "install_dir".to_string(),
            serde_json::json!(cfg.resolved_install_dir()?.display().to_string()),
        );
        obj.insert(
            "source_repo".to_string(),
            serde_json::json!(cfg.source_repo),
        );
    }
    println!("{}", serde_json::to_string_pretty(&info)?);
    Ok(())
}

fn rollback() -> Result<()> {
    let (cfg, _) = load_context()?;
    let install_dir = cfg.resolved_install_dir()?;
    let mut restored = 0usize;
    let mut failures = Vec::new();
    for name in INSTALLED_BINARIES {
        let target = install_dir.join(name);
        match update::rollback_binary(&target) {
            Ok(()) => {
                restored += 1;
                println!("restored {}", target.display());
            }
            Err(err) => failures.push(format!("{name}: {err:#}")),
        }
    }
    if restored > 0 {
        restart_services(&cfg.services)?;
    }
    if !failures.is_empty() {
        bail!("rollback incomplete: {}", failures.join("; "));
    }
    Ok(())
}

fn restart_services(services: &[String]) -> Result<()> {
    if services.is_empty() {
        return Ok(());
    }
    let status = Command::new("systemctl")
        .arg("--user")
        .arg("restart")
        .args(services)
        .status()
        .context("failed to run `systemctl --user restart`")?;
    if !status.success() {
        bail!("`systemctl --user restart` exited with {status}");
    }
    println!("restarted {}", services.join(", "));
    Ok(())
}
