use super::*;
use harness_core::net_policy::NetPolicy;

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_slash_command(
    line: &str,
    session: &mut AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    backend_label: &mut String,
    remote_addr: Option<&str>,
    show_thoughts: &mut bool,
    session_turns: &mut Vec<(String, String)>,
    printer: &mut ConsoleLogPrinter,
    events: &mut mpsc::UnboundedReceiver<HarnessEvent>,
    mut stdin_rx: Option<&mut mpsc::UnboundedReceiver<Option<String>>>,
    out_pal: Palette,
    err_pal: Palette,
) -> SlashAction {
    let mut parts = line.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();

    match cmd {
        "/exit" | "/quit" => return SlashAction::Exit,
        "/clear" => {
            print!("\x1b[2J\x1b[H");
            let _ = io::stdout().flush();
        }
        "/help" => {
            print_help(out_pal);
        }
        "/thoughts" => {
            *show_thoughts = !*show_thoughts;
            println!(
                "{}Thoughts display: {}{}",
                out_pal.dim(),
                if *show_thoughts { "ON" } else { "OFF" },
                out_pal.reset()
            );
        }
        "/history" => {
            handle_history_command(session, rest, out_pal, err_pal);
        }
        "/session" | "/sessions" | "/resume" => {
            handle_session_command(
                session,
                switcher,
                guard,
                backend_label,
                session_turns,
                rest,
                out_pal,
                err_pal,
            )
            .await;
        }
        "/compact" => {
            handle_compact_command(
                session,
                switcher,
                guard,
                backend_label,
                session_turns,
                rest,
                out_pal,
                err_pal,
            )
            .await;
        }
        "/settings" | "/config" => {
            handle_settings_command(rest, out_pal, err_pal);
        }
        "/role" => {
            handle_settings_command(&format!("role {rest}"), out_pal, err_pal);
        }
        "/mode" => match parse_permission_mode_arg(rest) {
            Some(new_mode) => {
                *session.permission_mode().write().await = new_mode;
                println!(
                    "{}Permission mode updated to {}{}",
                    out_pal.green(),
                    new_mode,
                    out_pal.reset()
                );
            }
            None => {
                println!(
                    "{}Usage: /mode <auto-read|plan|ask|auto-all>{}",
                    out_pal.yellow(),
                    out_pal.reset()
                );
            }
        },
        "/net" => {
            handle_net_command(guard, remote_addr, rest, out_pal, err_pal);
        }
        "/backend" => {
            handle_backend_command(
                session,
                switcher,
                guard,
                backend_label,
                rest,
                out_pal,
                err_pal,
            )
            .await;
        }
        "/model" => {
            handle_model_command(
                session,
                switcher,
                guard,
                backend_label,
                rest,
                out_pal,
                err_pal,
            )
            .await;
        }
        "/reason" | "/reasoning" | "/effort" => {
            println!(
                "{}Hint: /reason was merged into /model — use `/model [model] [reasoning]` \
                 (e.g. `/model sonnet high`) or pick model + reasoning together{}",
                out_pal.yellow(),
                out_pal.reset()
            );
        }
        "/ls" => {
            let path = (!rest.is_empty()).then(|| rest.to_string());
            match run_ls(
                guard,
                LsArgs {
                    path,
                    ..Default::default()
                },
            ) {
                Ok(out) => println!("{out}"),
                Err(err) => eprintln!("{}✗ [ls] {err}{}", err_pal.red(), err_pal.reset()),
            }
        }
        "/read" => {
            handle_read_command(guard, rest, out_pal, err_pal);
        }
        "/shell" => {
            if rest.is_empty() {
                println!(
                    "{}Usage: /shell <cmd>  (or !<cmd>){}",
                    out_pal.yellow(),
                    out_pal.reset()
                );
            } else {
                run_local_shell(guard, rest, out_pal, err_pal).await;
            }
        }
        "/subagent" => match parse_subagent_args(rest) {
            Ok(args) => {
                let backend = args.backend.as_deref().unwrap_or("gemini").to_string();
                let model_note = args
                    .model
                    .as_deref()
                    .map(|m| format!(" (model: {m})"))
                    .unwrap_or_default();
                println!(
                    "{}● [subagent:{backend}{model_note}] running...{}",
                    out_pal.cyan(),
                    out_pal.reset()
                );
                let run = run_subagent(guard, args);
                tokio::pin!(run);
                let mut state = StreamState::default();
                let mut events_open = true;
                loop {
                    tokio::select! {
                        res = &mut run => {
                            match res {
                                Ok(out) => println!("{out}"),
                                Err(err) => eprintln!(
                                    "{}✗ [subagent:{backend}] {err:#}{}",
                                    err_pal.red(),
                                    err_pal.reset()
                                ),
                            }
                            break;
                        }
                        event = events.recv(), if events_open => match event {
                            Some(HarnessEvent::PermissionPrompt(pending)) => {
                                state.flush(err_pal);
                                let outcome = handle_permission_prompt(
                                    pending,
                                    stdin_rx.as_deref_mut(),
                                    out_pal,
                                    err_pal,
                                )
                                .await;
                                if !matches!(outcome, PermissionOutcome::Resolved) {
                                    break;
                                }
                            }
                            Some(event) => {
                                render_non_permission_event(event, *show_thoughts, &mut state, err_pal);
                            }
                            None => events_open = false,
                        },
                        sig = tokio::signal::ctrl_c() => {
                            if sig.is_ok() {
                                eprintln!("\n{}[subagent cancelled]{}", err_pal.dim(), err_pal.reset());
                            }
                            break;
                        }
                    }
                }
            }
            Err(usage) => {
                println!("{}{usage}{}", out_pal.yellow(), out_pal.reset());
            }
        },
        "/provision" => {
            let admin = admin_client_from_env();
            let result = match &admin {
                Ok(admin) => run_provision_command(rest, Some(admin)).await,
                Err(err) => Err(anyhow::anyhow!("{err:#}")),
            };
            if let Err(err) = result {
                eprintln!("{}✗ [provision] {err:#}{}", err_pal.red(), err_pal.reset());
            }
        }
        "/design" => {
            let started = crate::design::DesignArgs::parse_line(rest)
                .and_then(|args| crate::design::DesignPlan::load(&args, guard.root(), None))
                .and_then(crate::design::start_design);
            let result = match started {
                Ok(handle) => {
                    let input = match stdin_rx.as_deref_mut() {
                        Some(lines) => crate::design::DesignInput::Lines(lines),
                        None => crate::design::DesignInput::Tty,
                    };
                    crate::design::drive_design_terminal(handle, input)
                        .await
                        .map(drop)
                }
                Err(err) => Err(err),
            };
            if let Err(err) = result {
                eprintln!("{}✗ [design] {err:#}{}", err_pal.red(), err_pal.reset());
            }
        }
        "/workers" | "/fleet" => {
            handle_workers_command(switcher, rest, out_pal, err_pal).await;
        }
        "/status" => {
            print_status(
                session,
                guard,
                backend_label,
                remote_addr,
                *show_thoughts,
                out_pal,
            )
            .await;
        }
        "/debug" => match printer.run_debug(rest) {
            Ok(text) => println!("{text}"),
            Err(err) => eprintln!("{}✗ [debug] {err:#}{}", err_pal.red(), err_pal.reset()),
        },
        "/stats" | "/usage" => {
            print_stats(session, out_pal);
        }
        "/primer" => match harness_agent::primer::command(guard.root(), rest) {
            Ok(text) => println!("{text}"),
            Err(err) => eprintln!("{}✗ [primer] {err:#}{}", err_pal.red(), err_pal.reset()),
        },
        "/skills" => {
            handle_skills_command(guard, remote_addr, rest, out_pal, err_pal);
        }
        other => {
            println!(
                "{}Unknown command: {other} (type /help for commands){}",
                out_pal.yellow(),
                out_pal.reset()
            );
        }
    }

    SlashAction::Continue
}

pub(super) fn handle_net_command(
    guard: &WorkspaceGuard,
    remote_addr: Option<&str>,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        let current = guard.scope().net_policy();
        if remote_addr.is_some() {
            println!(
                "{}Network policy (local guard; remote server controls project EscapePolicy): {current}{}",
                out_pal.dim(),
                out_pal.reset()
            );
        } else {
            println!(
                "{}Network policy: {current}{}",
                out_pal.dim(),
                out_pal.reset()
            );
        }
        return;
    }
    if remote_addr.is_some() {
        eprintln!(
            "{}✗ [net] remote session network policy is governed by the server EscapePolicy; use /projects net <id> <off|ask|on>{}",
            err_pal.red(),
            err_pal.reset()
        );
        return;
    }
    match trimmed.parse::<NetPolicy>() {
        Ok(policy) => {
            guard.scope().set_net_policy(policy);
            println!(
                "{}Network policy updated to {policy}{}",
                out_pal.green(),
                out_pal.reset()
            );
        }
        Err(_) => {
            println!(
                "{}Usage: /net [off|ask|on]{}",
                out_pal.yellow(),
                out_pal.reset()
            );
        }
    }
}

pub(super) fn handle_skills_command(
    guard: &WorkspaceGuard,
    remote_addr: Option<&str>,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let settings_path = default_settings_path();
    handle_skills_command_at(guard, &settings_path, remote_addr, rest, out_pal, err_pal);
}

pub(super) fn handle_skills_command_at(
    guard: &WorkspaceGuard,
    settings_path: &std::path::Path,
    remote_addr: Option<&str>,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    match crate::skills_cmd::run_skills_command(
        guard.root(),
        settings_path,
        rest,
        remote_addr.is_some(),
    ) {
        Ok(out) => println!("{out}"),
        Err(err) => {
            let msg = format!("{err:#}");
            if msg.starts_with("usage:") {
                println!("{}{msg}{}", out_pal.yellow(), out_pal.reset());
            } else {
                eprintln!("{}✗ [skills] {msg}{}", err_pal.red(), err_pal.reset());
            }
        }
    }
}

pub(super) fn print_help(pal: Palette) {
    println!("{}Commands & shortcuts:{}", pal.bold(), pal.reset());
    println!(
        "  {}/design [options] <brief>{}            Multi-model design review (design.panels)",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/provision list|approve|deny|claim{}   Worker provisioning over the Admin API",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/help{}                                Show this help",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/backend{}                             List available backends",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/backend <name> [--model <id>]{}       Switch active backend live",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/model{}                               List grouped backends, models & reasoning",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/model <num|id|backend/model> [lvl]{}  Switch model (and backend if needed) + reasoning",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/mode <auto-read|plan|ask|auto-all>{}  Switch permission mode live",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/net [off|ask|on]{}                   Show or switch network policy live",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/session [list|new|<id|prefix|#>]{}   List, start, or resume sessions",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/compact [focus...]{}                  Compact conversation into a new session",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "                                         {}(summarizer: settings compact_model/compact_backend/compact_reasoning, e.g. `/settings compact-model claude/haiku` for a cheap model; timeout: compact_timeout_secs, default {DEFAULT_COMPACT_TIMEOUT_SECS}){}",
        pal.dim(),
        pal.reset()
    );
    println!(
        "  {}/settings [show|compact-model|...]{}   Show or update harness settings (/config)",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/subagent <backend> [--model M] ...{}  Run a one-shot subagent",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/workers [selector]{}                  List connected fleet workers (/fleet)",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/ls [path]{}                           List workspace files locally",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/read <path> [offset] [limit]{}        Read file locally",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/shell <cmd>{}  or  {}!<cmd>{}             Run local shell command",
        pal.cyan(),
        pal.reset(),
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/thoughts{}                            Toggle thought display",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/history [limit]{}                     List saved conversation sessions",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/status{}                              Show session & policy status",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/stats{}                               Show token usage & prompt-cache hit rate",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/primer [refresh|show|off|on]{}        Project primer shared by subagents",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/skills [read <name>]{}                 List loaded skills or read one",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/debug [level|console|tail|grep|...]{} Diagnostics status, logs and export",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/clear{}                               Clear terminal screen",
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}/exit{}, {}/quit{}, {}Ctrl+D{}                 Exit REPL cleanly",
        pal.cyan(),
        pal.reset(),
        pal.cyan(),
        pal.reset(),
        pal.cyan(),
        pal.reset()
    );
    println!(
        "  {}Ctrl+C{}                               Cancel active turn or local command",
        pal.cyan(),
        pal.reset()
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_session_command(
    session: &mut AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    backend_label: &mut String,
    session_turns: &mut Vec<(String, String)>,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let trimmed = rest.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
        print_numbered_sessions(session, 20, out_pal, err_pal);
        return;
    }

    if let Some((first, tail)) = split_first_token(trimmed)
        && first.eq_ignore_ascii_case("list")
    {
        match tail.trim().parse::<usize>() {
            Ok(n) if n > 0 => print_numbered_sessions(session, n, out_pal, err_pal),
            _ => println!(
                "{}Usage: /session [list [limit] | new | <id|prefix|index>]{}",
                out_pal.yellow(),
                out_pal.reset()
            ),
        }
        return;
    }

    let (current_model, current_reasoning) = {
        let models_lock = session.models();
        let models = models_lock.read().await;
        (
            models.current_model.clone().filter(|s| !s.is_empty()),
            models.current_reasoning.clone().filter(|s| !s.is_empty()),
        )
    };
    let perm = *session.permission_mode().read().await;

    if trimmed.eq_ignore_ascii_case("new") {
        match switcher
            .connect_session(
                guard,
                session.backend_preset(),
                current_model,
                current_reasoning,
                perm,
                None,
                switcher.base_config.persist_history,
                switcher.base_config.disable_mcp,
            )
            .await
        {
            Ok(new_session) => {
                let mut old = std::mem::replace(session, new_session);
                old.shutdown().await;
                session_turns.clear();
                println!(
                    "{}[session] started new session {}{}",
                    out_pal.green(),
                    session.session_id(),
                    out_pal.reset()
                );
            }
            Err(err) => {
                eprintln!("{}✗ [session] {err:#}{}", err_pal.red(), err_pal.reset());
            }
        }
        return;
    }

    let sid = match resolve_session_target(session.history_store(), trimmed) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("{}✗ [session] {err:#}{}", err_pal.red(), err_pal.reset());
            return;
        }
    };

    match switcher
        .connect_session(
            guard,
            session.backend_preset(),
            current_model,
            current_reasoning,
            perm,
            Some(sid),
            switcher.base_config.persist_history,
            switcher.base_config.disable_mcp,
        )
        .await
    {
        Ok(new_session) => {
            let mut old = std::mem::replace(session, new_session);
            old.shutdown().await;
            session_turns.clear();
            if session.backend_preset() != BackendPreset::Custom {
                *backend_label = session.backend_id().to_string();
            }
            if session.resumed_mode().is_some() {
                print_resumed_context(session, out_pal);
            } else {
                println!(
                    "{}[session] resumed session {}{}",
                    out_pal.green(),
                    session.session_id(),
                    out_pal.reset()
                );
            }
        }
        Err(err) => {
            eprintln!("{}✗ [session] {err:#}{}", err_pal.red(), err_pal.reset());
        }
    }
}

pub(super) fn print_numbered_sessions(
    session: &AcpSession,
    limit: usize,
    out_pal: Palette,
    err_pal: Palette,
) {
    match session.history_store().list_sessions(None, limit) {
        Ok(sessions) => {
            if sessions.is_empty() {
                println!(
                    "{}No saved sessions found.{}",
                    out_pal.dim(),
                    out_pal.reset()
                );
                return;
            }
            let active_sid = session.session_id();
            println!(
                "{}Saved sessions (up to {limit}):{}",
                out_pal.bold(),
                out_pal.reset()
            );
            for (idx, s) in sessions.iter().enumerate() {
                let marker = if s.session_id == active_sid {
                    format!(" {}*{}", out_pal.green(), out_pal.reset())
                } else {
                    String::new()
                };
                let model = s
                    .model
                    .as_deref()
                    .filter(|m| !m.is_empty())
                    .unwrap_or("default");
                let preview = compact_preview(&s.preview, 55);
                println!(
                    "  {:>2}) {}  {}{}{}  {}  {} turns  {}{}",
                    idx + 1,
                    s.session_id,
                    out_pal.dim(),
                    s.backend,
                    out_pal.reset(),
                    model,
                    s.turn_count,
                    preview,
                    marker
                );
            }
            println!(
                "{}Hint: /session <index|id|prefix>  |  /session new{}",
                out_pal.dim(),
                out_pal.reset()
            );
        }
        Err(err) => {
            eprintln!("{}✗ [session] {err:#}{}", err_pal.red(), err_pal.reset());
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_compact_command(
    session: &mut AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    backend_label: &mut String,
    session_turns: &mut Vec<(String, String)>,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let focus = (!rest.trim().is_empty()).then_some(rest.trim());
    let settings = load_settings();
    let configured_model = format_compact_model_setting(&settings);

    let start = tokio::time::Instant::now();
    let mut emoji_idx = 0usize;
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut status_shown = false;

    // `Ok(None)`: compacted in place by the agent itself.
    let result: Option<anyhow::Result<Option<CompactResult>>> = {
        let compact_fut = async {
            match try_native_compact(session, &settings, focus).await {
                Some(Ok(())) => return Ok(None),
                Some(Err(err)) => {
                    tracing::warn!(target: "mh::repl", "native compact failed, using summarizer: {err:#}");
                    eprintln!(
                        "\r\x1b[2K{}[compact] native /compact failed ({err:#}); using the summarizer{}",
                        err_pal.dim(),
                        err_pal.reset()
                    );
                }
                None => {}
            }
            compact_active_session(session, switcher, guard, session_turns, focus)
                .await
                .map(Some)
        };
        tokio::pin!(compact_fut);

        loop {
            tokio::select! {
                res = &mut compact_fut => break Some(res),
                _ = tick.tick() => {
                    if io::stderr().is_terminal() {
                        let emoji = THINKING_EMOJIS[emoji_idx % THINKING_EMOJIS.len()];
                        emoji_idx = emoji_idx.wrapping_add(1);
                        let elapsed = start.elapsed().as_secs_f32();
                        eprint!(
                            "\r\x1b[2K{}{} Compacting via {configured_model}... ({elapsed:.1}s){}",
                            err_pal.cyan(),
                            emoji,
                            err_pal.reset()
                        );
                        let _ = io::stderr().flush();
                        status_shown = true;
                    }
                }
                sig = tokio::signal::ctrl_c() => {
                    if sig.is_ok() {
                        break None;
                    }
                }
            }
        }
    };

    if status_shown {
        eprint!("\r\x1b[2K");
        let _ = io::stderr().flush();
    }

    match result {
        Some(Ok(None)) => {
            println!(
                "{}[compact] Compacted natively; session {} continues{}",
                out_pal.green(),
                session.session_id(),
                out_pal.reset()
            );
        }
        Some(Ok(Some(res))) => {
            let mut old = std::mem::replace(session, res.new_session);
            old.shutdown().await;
            session_turns.clear();
            if session.backend_preset() != BackendPreset::Custom {
                *backend_label = session.backend_id().to_string();
            }
            println!(
                "{}[compact] Compacted {} turns via {} -> new session {}{}",
                out_pal.green(),
                res.turn_count,
                res.summarizer_label,
                session.session_id(),
                out_pal.reset()
            );
            let trimmed_summary = res.summary.trim();
            if !trimmed_summary.is_empty() {
                println!("{trimmed_summary}");
            }
        }
        Some(Err(err)) => {
            eprintln!("{}✗ [compact] {err:#}{}", err_pal.red(), err_pal.reset());
        }
        None => {
            // Stops a native turn that may still be running on the active session.
            let _ = session.cancel().await;
            eprintln!("{}[compact cancelled]{}", err_pal.dim(), err_pal.reset());
        }
    }
}
