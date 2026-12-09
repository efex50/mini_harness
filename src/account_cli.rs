use std::collections::BTreeSet;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use mini_harness::accounts::{self, Account, AccountBackend, AccountStore};

/// How often `agy` is checked for exit or for a completed login.
const AGY_LOGIN_POLL: Duration = Duration::from_millis(1500);
/// How long an `agy` login may take before it is abandoned.
const AGY_LOGIN_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(clap::Subcommand, Debug)]
pub enum AccountCommand {
    /// Register a new isolated account and run its interactive login
    Add {
        name: String,
        #[arg(long, value_enum)]
        backend: AccountBackend,
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Skip interactive login (register disabled)
        #[arg(long, default_value_t = false)]
        no_login: bool,
    },
    /// List registered accounts
    List {
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Check login/health status for one or all accounts
    Check {
        name: Option<String>,
    },
    /// Show rolling 5h/24h/7d usage (and live `agy usage` for AGY accounts)
    Usage {
        name: Option<String>,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    /// Replace tags on an account
    Tag {
        name: String,
        tags: Vec<String>,
    },
    /// Set failover priority (lower runs first; default 100)
    Priority {
        name: String,
        #[arg(allow_negative_numbers = false)]
        priority: i32,
    },
    Remove {
        name: String,
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
}

pub async fn run(cmd: AccountCommand) -> Result<()> {
    match cmd {
        AccountCommand::Add {
            name,
            backend,
            tags,
            no_login,
        } => {
            refuse_if_subagent()?;
            add(&name, backend, &tags, no_login).await
        }
        AccountCommand::List { json } => list(json),
        AccountCommand::Check { name } => check_cmd(name.as_deref()).await,
        AccountCommand::Usage { name, json } => usage_cmd(name.as_deref(), json).await,
        AccountCommand::Enable { name } => {
            refuse_if_subagent()?;
            open_store()?.set_enabled(&name, true)?;
            println!("enabled '{name}'");
            Ok(())
        }
        AccountCommand::Disable { name } => {
            refuse_if_subagent()?;
            open_store()?.set_enabled(&name, false)?;
            println!("disabled '{name}'");
            Ok(())
        }
        AccountCommand::Tag { name, tags } => {
            refuse_if_subagent()?;
            let set: BTreeSet<String> = tags.iter().cloned().collect();
            open_store()?.set_tags(&name, set)?;
            println!("tags for '{name}' set to: {}", tags.join(", "));
            Ok(())
        }
        AccountCommand::Priority { name, priority } => {
            refuse_if_subagent()?;
            open_store()?.set_priority(&name, priority)?;
            println!("priority of '{name}' set to {priority}");
            Ok(())
        }
        AccountCommand::Remove { name, yes } => {
            refuse_if_subagent()?;
            if !yes {
                bail!("refusing to remove '{name}' without --yes");
            }
            open_store()?.remove(&name)?;
            println!("removed '{name}'");
            Ok(())
        }
    }
}

/// Mutations are human-only: refuse when running inside a subagent.
fn refuse_if_subagent() -> Result<()> {
    let depth = std::env::var("MINI_HARNESS_SUBAGENT_DEPTH")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    if depth > 0 {
        bail!("account mutations are human-only; refusing inside a subagent");
    }
    Ok(())
}

fn open_store() -> Result<AccountStore> {
    AccountStore::open_default()
}

fn target_accounts(store: &AccountStore, name: Option<&str>) -> Result<Vec<Account>> {
    match name {
        Some(n) => {
            let acc = store
                .get(n)?
                .ok_or_else(|| anyhow::anyhow!("unknown account '{n}'"))?;
            Ok(vec![acc])
        }
        None => store.list(),
    }
}

async fn add(name: &str, backend: AccountBackend, tags: &[String], no_login: bool) -> Result<()> {
    let store = open_store()?;
    let tag_set: BTreeSet<String> = tags.iter().cloned().collect();
    let is_agy = matches!(backend, AccountBackend::Agy);
    let account = store.add(name, backend, tag_set)?;

    if no_login {
        println!("registered '{name}' (disabled; login skipped with --no-login)");
        return Ok(());
    }

    let plan = accounts::login_plan(&store, &account).await?;
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    for key in &plan.env_remove {
        cmd.env_remove(key);
    }
    for (key, val) in &plan.env_set {
        cmd.env(key, val);
    }
    if is_agy {
        // `agy` stays in an interactive REPL after sign-in, so waiting on its exit would hang.
        match cmd.spawn() {
            Ok(mut child) => wait_for_agy_login(&store, &account, &mut child, name).await,
            Err(err) => eprintln!("warning: could not start login for '{name}': {err}"),
        }
    } else {
        // `claude auth login` exits on its own once the login completes.
        match cmd.status() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                eprintln!("warning: login for '{name}' exited with {status}; checking anyway")
            }
            Err(err) => eprintln!("warning: could not start login for '{name}': {err}"),
        }
    }

    let report = accounts::check(&store, &account).await?;
    if report.logged_in {
        store.set_enabled(name, true)?;
        println!("'{name}' is logged in and enabled");
    } else {
        println!(
            "'{name}' is registered but not logged in ({}); it remains disabled",
            report.detail
        );
    }
    Ok(())
}

/// Polls a running `agy` login until the process exits, the account reports logged in, or the
/// timeout passes. A REPL that is still running after a successful check is killed here.
async fn wait_for_agy_login(
    store: &AccountStore,
    account: &Account,
    child: &mut Child,
    name: &str,
) {
    let deadline = Instant::now() + AGY_LOGIN_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(err) => {
                eprintln!("warning: could not poll login for '{name}': {err}");
                stop_child(child);
                return;
            }
        }
        if accounts::check(store, account)
            .await
            .is_ok_and(|r| r.logged_in)
        {
            stop_child(child);
            return;
        }
        if Instant::now() >= deadline {
            eprintln!("warning: login for '{name}' timed out after 10 minutes");
            stop_child(child);
            return;
        }
        tokio::time::sleep(AGY_LOGIN_POLL).await;
    }
}

fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn list(json_out: bool) -> Result<()> {
    let store = open_store()?;
    let mut summaries = store.summaries()?;
    // Same order as Failover selection: priority ASC, then name.
    summaries.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    if json_out {
        println!("{}", serde_json::to_string_pretty(&summaries)?);
        return Ok(());
    }
    if summaries.is_empty() {
        println!("No accounts registered.");
        return Ok(());
    }
    for r in &summaries {
        let tags: Vec<&str> = r.tags.iter().map(String::as_str).collect();
        let cooldown = r
            .cooldown_until
            .map(|ts| format!(" cooldown_until={ts}"))
            .unwrap_or_default();
        println!(
            "{}\tpriority={}\t{}\t{}\t[{}]{}",
            r.name,
            r.priority,
            if r.enabled { "enabled" } else { "disabled" },
            r.backend.label(),
            tags.join(","),
            cooldown
        );
    }
    Ok(())
}

async fn check_cmd(name: Option<&str>) -> Result<()> {
    let store = open_store()?;
    for acc in target_accounts(&store, name)? {
        match accounts::check(&store, &acc).await {
            Ok(c) => println!(
                "{}: {} — {}",
                acc.name,
                if c.logged_in {
                    "logged in"
                } else {
                    "not logged in"
                },
                c.detail
            ),
            Err(err) => println!("{}: error: {err:#}", acc.name),
        }
    }
    Ok(())
}

async fn usage_cmd(name: Option<&str>, json_out: bool) -> Result<()> {
    let store = open_store()?;
    let rows = accounts::usage_report(&store, name).await?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No accounts registered.");
        return Ok(());
    }
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    print!("{}", accounts::format_account_usage_text(&rows, now_unix));
    Ok(())
}
