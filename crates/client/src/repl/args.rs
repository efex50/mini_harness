use super::*;

/// Admin API client for `/provision`: `MINI_HARNESS_ADMIN_URL` plus the admin token from the
/// environment (never from argv).
pub fn admin_client_from_env() -> anyhow::Result<AdminHttpClient> {
    let url = std::env::var("MINI_HARNESS_ADMIN_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .context("set MINI_HARNESS_ADMIN_URL and MINI_HARNESS_ADMIN_TOKEN to use /provision")?;
    let env_tls = crate::fleet::ctl::tls_options_from_env().unwrap_or_default();
    // The fleet's TLS settings only carry over to an HTTPS admin API.
    let tls = if url.trim().starts_with("https://") {
        TlsClientOptions {
            insecure_skip_verify: false,
            ..env_tls
        }
    } else {
        TlsClientOptions::default()
    };
    AdminHttpClient::from_env(&url, tls)
}

/// The controlling terminal, bypassing redirected or recorded standard streams.
pub(super) fn open_terminal() -> anyhow::Result<std::fs::File> {
    let path = if cfg!(windows) { "CONOUT$" } else { "/dev/tty" };
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .context("claim needs an interactive terminal to show the install command")
}

/// `/provision list|approve <id>|deny <id>|claim <id>`. The claimed command goes straight to
/// the terminal: not to stdout, the transcript, the history or the logs.
pub async fn run_provision_command(
    args: &str,
    admin: Option<&AdminHttpClient>,
) -> anyhow::Result<()> {
    const USAGE: &str = "usage: /provision list|approve <id>|deny <id>|claim <id>";
    let mut words = args.split_whitespace();
    let verb = words.next().unwrap_or("list");
    let id = words.next();
    if words.next().is_some() {
        anyhow::bail!(USAGE);
    }
    let admin = admin
        .context("set MINI_HARNESS_ADMIN_URL and MINI_HARNESS_ADMIN_TOKEN to use /provision")?;
    match (verb, id) {
        ("list", None) => {
            let provisions = admin.list_provisions().await?;
            if provisions.is_empty() {
                println!("no provision requests");
            }
            for provision in provisions {
                println!("{}", provision.card_line());
            }
        }
        ("approve", Some(id)) => {
            admin.approve_provision(id).await?;
            println!("approved {id}; claim it with /provision claim {id}");
        }
        ("deny", Some(id)) => {
            admin.deny_provision(id).await?;
            println!("denied {id}");
        }
        ("claim", Some(id)) => {
            // Opened first: a claim cannot be repeated.
            let mut terminal = open_terminal()?;
            let claim = admin.claim_provision(id).await?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            writeln!(
                terminal,
                "\n{}\n\nOne-time install command (valid {}s). It is not saved anywhere.",
                claim.command,
                claim.expires_at.saturating_sub(now)
            )?;
        }
        _ => anyhow::bail!(USAGE),
    }
    Ok(())
}

pub(super) fn parse_permission_mode_arg(input: &str) -> Option<PermissionMode> {
    PermissionMode::parse(input)
}

pub fn parse_permission_choice(
    input: &str,
    options: &[PermissionOption],
) -> Option<PermissionDecision> {
    let norm = input.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return None;
    }

    if let Ok(idx) = norm.parse::<usize>()
        && idx >= 1
        && idx <= options.len()
    {
        let opt = &options[idx - 1];
        return Some(decision_for_option(opt));
    }

    match norm.as_str() {
        "y" | "yes" => {
            let opt = options
                .iter()
                .find(|o| o.kind == "allow_once")
                .or_else(|| options.iter().find(|o| o.kind.starts_with("allow")))
                .or_else(|| options.first());
            match opt {
                Some(o) => Some(decision_for_option(o)),
                None => Some(PermissionDecision::SelectOption("allow_once".to_string())),
            }
        }
        "a" | "always" => {
            let opt = options
                .iter()
                .find(|o| o.kind == "allow_always")
                .or_else(|| options.iter().find(|o| o.kind.starts_with("allow")))
                .or_else(|| options.first());
            let id = opt
                .map(|o| o.option_id.clone())
                .unwrap_or_else(|| "allow_always".to_string());
            Some(PermissionDecision::AllowAlways(id))
        }
        "n" | "no" | "r" | "reject" => Some(PermissionDecision::Reject),
        _ => None,
    }
}

pub(super) fn decision_for_option(opt: &PermissionOption) -> PermissionDecision {
    if opt.kind == "allow_always" {
        PermissionDecision::AllowAlways(opt.option_id.clone())
    } else if opt.kind.starts_with("reject") {
        PermissionDecision::Reject
    } else {
        PermissionDecision::SelectOption(opt.option_id.clone())
    }
}

pub fn parse_subagent_args(rest: &str) -> Result<SubagentArgs, &'static str> {
    let trimmed = rest.trim();
    let Some((backend, after_backend)) = split_first_token(trimmed) else {
        return Err(SUBAGENT_USAGE);
    };

    let rem = after_backend.trim_start();
    let (model, prompt) = if let Some(after_flag) = rem.strip_prefix("--model=") {
        if after_flag.is_empty() || after_flag.starts_with(char::is_whitespace) {
            return Err(SUBAGENT_USAGE);
        }
        let Some((model_id, after_model)) = split_first_token(after_flag) else {
            return Err(SUBAGENT_USAGE);
        };
        (Some(model_id.to_string()), after_model.trim_start())
    } else if rem == "--model" {
        return Err(SUBAGENT_USAGE);
    } else if let Some(after_flag) = rem
        .strip_prefix("--model")
        .filter(|s| s.starts_with(char::is_whitespace))
    {
        let Some((model_id, after_model)) = split_first_token(after_flag.trim_start()) else {
            return Err(SUBAGENT_USAGE);
        };
        (Some(model_id.to_string()), after_model.trim_start())
    } else {
        (None, rem)
    };

    if prompt.trim().is_empty() {
        return Err(SUBAGENT_USAGE);
    }

    Ok(SubagentArgs {
        backend: Some(backend.to_string()),
        prompt: prompt.trim().to_string(),
        model,
        ..Default::default()
    })
}

pub(super) fn split_first_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(idx) => Some((&s[..idx], &s[idx..])),
        None => Some((s, "")),
    }
}
