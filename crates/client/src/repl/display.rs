use super::*;

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub(super) enabled: bool,
}

impl Palette {
    pub(super) fn for_stdout() -> Self {
        Self {
            enabled: io::stdout().is_terminal() && !no_color_env(),
        }
    }

    pub(super) fn for_stderr() -> Self {
        Self {
            enabled: io::stderr().is_terminal() && !no_color_env(),
        }
    }

    pub(super) fn code(self, seq: &'static str) -> &'static str {
        if self.enabled { seq } else { "" }
    }

    pub(super) fn reset(self) -> &'static str {
        self.code("\x1b[0m")
    }

    pub(super) fn bold(self) -> &'static str {
        self.code("\x1b[1m")
    }

    pub(super) fn dim(self) -> &'static str {
        self.code("\x1b[2m")
    }

    pub(super) fn red(self) -> &'static str {
        self.code("\x1b[31m")
    }

    pub(super) fn green(self) -> &'static str {
        self.code("\x1b[32m")
    }

    pub(super) fn yellow(self) -> &'static str {
        self.code("\x1b[33m")
    }

    pub(super) fn blue(self) -> &'static str {
        self.code("\x1b[34m")
    }

    pub(super) fn cyan(self) -> &'static str {
        self.code("\x1b[36m")
    }
}

pub(super) fn no_color_env() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

#[derive(Default)]
pub(super) struct StreamState {
    pub(super) in_agent_line: bool,
    pub(super) in_thought: bool,
    pub(super) status_shown: bool,
}

impl StreamState {
    pub(super) fn clear_status(&mut self) {
        if self.status_shown {
            eprint!("\r\x1b[2K");
            let _ = io::stderr().flush();
            self.status_shown = false;
        }
    }

    pub(super) fn flush(&mut self, err_pal: Palette) {
        self.clear_status();
        if self.in_thought {
            eprintln!("{}", err_pal.reset());
            self.in_thought = false;
        }
        if self.in_agent_line {
            println!();
            let _ = io::stdout().flush();
            self.in_agent_line = false;
        }
    }
}

pub(super) async fn current_model_label(session: &AcpSession) -> String {
    session
        .models()
        .read()
        .await
        .current_model
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string())
}

pub(super) async fn current_reasoning_label(session: &AcpSession) -> Option<String> {
    session
        .models()
        .read()
        .await
        .current_reasoning
        .clone()
        .filter(|s| !s.is_empty())
}

pub(super) fn format_backend_display(backend_label: &str, remote_addr: Option<&str>) -> String {
    match remote_addr {
        Some(addr) => format!("{backend_label} (remote: {addr})"),
        None => format!("{backend_label} (local)"),
    }
}

pub(super) async fn session_summary_parts(
    session: &AcpSession,
    pal: Palette,
) -> (String, String, PermissionMode, String) {
    let model = current_model_label(session).await;
    let reasoning_suffix = current_reasoning_label(session)
        .await
        .map(|r| format!(" {}[{r}]{}", pal.dim(), pal.reset()))
        .unwrap_or_default();
    let mode = *session.permission_mode().read().await;
    let builtin_policy = if session.allow_agent_tools() {
        format!("{}ALLOWED{}", pal.yellow(), pal.reset())
    } else {
        format!("{}BLOCKED{}", pal.green(), pal.reset())
    };
    (model, reasoning_suffix, mode, builtin_policy)
}

pub(super) fn print_connecting_banner(
    guard: &WorkspaceGuard,
    backend_label: &str,
    remote_addr: Option<&str>,
    pal: Palette,
) {
    let backend_display = format_backend_display(backend_label, remote_addr);
    println!(
        "{}{}mini_harness (repl){}  {}│{}  {}{backend_display}{}  {}│{}  {}workspace:{} {}",
        pal.bold(),
        pal.cyan(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        pal.blue(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        guard.root().display()
    );
    println!(
        "  {}commands:{} /help  /backend  /model  /session  /compact  /settings  /workers  !cmd  /exit",
        pal.dim(),
        pal.reset()
    );
    println!();
    let _ = io::stdout().flush();
}

fn format_account_segment(session: &AcpSession, pal: Palette) -> String {
    session
        .account()
        .map(|acc| {
            format!(
                "  {}│{}  {}account:{} {acc}",
                pal.dim(),
                pal.reset(),
                pal.dim(),
                pal.reset()
            )
        })
        .unwrap_or_default()
}

pub(super) fn prompt_backend_label(backend_label: &str, account: Option<&str>) -> String {
    match account.map(str::trim).filter(|s| !s.is_empty()) {
        Some(acc) => format!("{backend_label}@{acc}"),
        None => backend_label.to_string(),
    }
}

pub(super) async fn print_connected_summary(session: &AcpSession, pal: Palette) {
    let (model, reasoning_suffix, mode, builtin_policy) = session_summary_parts(session, pal).await;
    let account_segment = format_account_segment(session, pal);
    println!(
        "{}✓ Connected:{} {}{}{}  {}│{}  {}backend:{} {}  {}│{}  {}model:{} {}{}{account_segment}  {}│{}  {}mode:{} {}  {}│{}  {}built-ins:{} {}",
        pal.green(),
        pal.reset(),
        pal.bold(),
        session.agent_name(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        session.backend(),
        pal.dim(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        model,
        reasoning_suffix,
        pal.dim(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        mode,
        pal.dim(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        builtin_policy
    );
    println!();
}

pub(super) async fn print_banner(
    session: &AcpSession,
    guard: &WorkspaceGuard,
    backend_label: &str,
    remote_addr: Option<&str>,
    pal: Palette,
) {
    let (model, reasoning_suffix, mode, builtin_policy) = session_summary_parts(session, pal).await;
    let backend_display = format_backend_display(backend_label, remote_addr);
    let account_segment = format_account_segment(session, pal);

    println!(
        "{}{}mini_harness (repl){}  {}│{}  {}{backend_display}{}  {}│{}  agent: {}{}{}",
        pal.bold(),
        pal.cyan(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        pal.blue(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        pal.bold(),
        session.agent_name(),
        pal.reset()
    );
    println!(
        "  {}model:{} {}{}{account_segment}  {}│{}  {}mode:{} {}  {}│{}  {}built-ins:{} {}",
        pal.dim(),
        pal.reset(),
        model,
        reasoning_suffix,
        pal.dim(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        mode,
        pal.dim(),
        pal.reset(),
        pal.dim(),
        pal.reset(),
        builtin_policy
    );
    println!(
        "  {}workspace:{} {}",
        pal.dim(),
        pal.reset(),
        guard.root().display()
    );
    println!(
        "  {}commands:{} /help  /backend  /model  /mode  /session  /compact  /settings  /subagent  /workers  !cmd  /exit (or Ctrl+D)  {}│{}  Ctrl+C cancels turn",
        pal.dim(),
        pal.reset(),
        pal.dim(),
        pal.reset()
    );
    println!();
}

pub(super) fn print_resumed_context(session: &AcpSession, pal: Palette) {
    let Some(mode) = session.resumed_mode() else {
        return;
    };
    println!(
        "{}Resumed session {} via {mode}{}",
        pal.dim(),
        session.session_id(),
        pal.reset()
    );
    let turns: Vec<(&str, &str)> = session
        .restored_entries()
        .iter()
        .filter_map(|entry| match entry {
            HistoryEntry::Turn { role, text, .. } => Some((role.as_str(), text.as_str())),
            _ => None,
        })
        .collect();
    let start = turns.len().saturating_sub(6);
    if start > 0 {
        println!(
            "{}  ... ({} earlier turns omitted){}",
            pal.dim(),
            start,
            pal.reset()
        );
    }
    for (role, text) in &turns[start..] {
        let snippet = compact_preview(text, 160);
        match *role {
            "user" => println!("  {}You:{} {}", pal.cyan(), pal.reset(), snippet),
            "assistant" => println!("  {}Assistant:{} {}", pal.green(), pal.reset(), snippet),
            other => println!("  {}{other}:{} {}", pal.dim(), pal.reset(), snippet),
        }
    }
    println!();
}

pub(super) fn format_prompt_parts(
    backend_label: &str,
    model_display: &str,
    pal: Palette,
) -> (String, String) {
    let plain = format!("{backend_label}[{model_display}] ❯ ");
    let styled = format!(
        "{}{}{}{}[{}{}{}]{} {}❯{} ",
        pal.bold(),
        pal.cyan(),
        backend_label,
        pal.dim(),
        pal.blue(),
        model_display,
        pal.dim(),
        pal.reset(),
        pal.green(),
        pal.reset()
    );
    (plain, styled)
}

pub(super) async fn build_prompt(
    session: &AcpSession,
    backend_label: &str,
    pal: Palette,
) -> (String, String) {
    let model = current_model_label(session).await;
    let model_display = match current_reasoning_label(session).await {
        Some(r) => format!("{model} ({r})"),
        None => model,
    };
    let account = session.account();
    let prompt_label = prompt_backend_label(backend_label, account.as_deref());
    format_prompt_parts(&prompt_label, &model_display, pal)
}

pub(super) async fn print_prompt(session: &AcpSession, backend_label: &str, pal: Palette) {
    let (_plain, styled) = build_prompt(session, backend_label, pal).await;
    print!("{styled}");
    let _ = io::stdout().flush();
}

pub(super) async fn print_status(
    session: &AcpSession,
    guard: &WorkspaceGuard,
    backend_label: &str,
    remote_addr: Option<&str>,
    show_thoughts: bool,
    pal: Palette,
) {
    let model = current_model_label(session).await;
    let reasoning_suffix = current_reasoning_label(session)
        .await
        .map(|r| format!(" [{r}]"))
        .unwrap_or_default();
    let mode = *session.permission_mode().read().await;
    let policy = if session.allow_agent_tools() {
        "ALLOWED"
    } else {
        "BLOCKED"
    };
    let remote = remote_addr.unwrap_or("local");

    println!("{}Session status:{}", pal.bold(), pal.reset());
    println!("  backend:        {backend_label}");
    println!("  remote:         {remote}");
    println!("  agent:          {}", session.agent_name());
    println!("  session_id:     {}", session.session_id());
    println!("  model:          {model}{reasoning_suffix}");
    if let Some(account) = session.account() {
        println!("  account:        {account}");
    }
    println!("  cwd:            {}", guard.root().display());
    println!("  mode:           {mode}");
    println!("  net:            {}", guard.scope().net_policy());
    println!("  built-in tools: {policy}");
    println!(
        "  thoughts:       {}",
        if show_thoughts { "ON" } else { "OFF" }
    );
}

pub(super) fn print_stats(session: &AcpSession, pal: Palette) {
    let stats = session.usage_stats();
    println!("{}Token usage (this session):{}", pal.bold(), pal.reset());
    for line in stats.report_lines() {
        println!("  {line}");
    }
    println!(
        "{}All sessions & subagents (this process):{}",
        pal.bold(),
        pal.reset()
    );
    for line in harness_agent::usage::tracker().report_lines() {
        println!("  {line}");
    }
    let pool = harness_agent::tools::subagent_pool::occupancy_json();
    println!(
        "  warm pool: {} process(es) · {} active session(s) · {} parked",
        pool["processes"], pool["active_sessions"], pool["parked_sessions"]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_backend_label_includes_account_when_present() {
        assert_eq!(prompt_backend_label("claude", None), "claude");
        assert_eq!(prompt_backend_label("claude", Some("")), "claude");
        assert_eq!(
            prompt_backend_label("claude", Some("efe-claude-1")),
            "claude@efe-claude-1"
        );
        let (plain, _) = format_prompt_parts(
            &prompt_backend_label("claude", Some("efe-claude-1")),
            "sonnet",
            Palette { enabled: false },
        );
        assert_eq!(plain, "claude@efe-claude-1[sonnet] ❯ ");
    }
}
