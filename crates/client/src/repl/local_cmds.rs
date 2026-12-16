use super::*;

pub(super) fn mini_harness_settings_subagent_lines(settings: &HarnessSettings) -> Vec<String> {
    crate::settings::format_subagent_settings(settings)
}

pub(super) fn handle_settings_command(rest: &str, out_pal: Palette, err_pal: Palette) {
    let path = default_settings_path();
    handle_settings_command_at(&path, rest, out_pal, err_pal);
}

pub(super) fn handle_settings_command_at(
    settings_path: &std::path::Path,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let trimmed = rest.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("show") {
        let settings = crate::settings::load_settings_from(settings_path);
        println!("{}Settings:{}", out_pal.bold(), out_pal.reset());
        println!(
            "  compact_model:     {}",
            format_compact_model_setting(&settings)
        );
        println!(
            "  compact_reasoning: {}",
            settings
                .compact_reasoning
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("default")
        );
        println!(
            "  compact_timeout_secs: {}",
            settings
                .compact_timeout_secs
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("default ({DEFAULT_COMPACT_TIMEOUT_SECS})"))
        );
        let stale_ttl = settings.compact_stale_ttl_secs();
        let stale_note = if stale_ttl == 0 {
            " (disabled)"
        } else if settings.compact_stale_ttl_secs.is_none() {
            " (default 48h)"
        } else {
            ""
        };
        println!("  compact_stale_ttl_secs: {stale_ttl}{stale_note}");
        println!("  native_compact:    {}", settings.native_compact);
        println!("  rtk_condense:      {}", settings.rtk_condense);
        println!(
            "  account_strategy:  {}",
            crate::settings::format_account_strategy(settings.account_strategy)
        );
        println!(
            "  advisor_model:     {}",
            format_advisor_model_setting(&settings)
        );
        for line in crate::settings::format_replay_settings(&settings) {
            println!("  {line}");
        }
        for line in mini_harness_settings_subagent_lines(&settings) {
            println!("  {line}");
        }
        println!("  file:              {}", settings_path.display());
        println!(
            "{}Hint: /role <role> <backend> <model> [reasoning]  |  /settings account-strategy <name>  |  /settings subagent <key> <value>  |  /settings replay <key> <value>{}",
            out_pal.dim(),
            out_pal.reset()
        );
        println!(
            "{}Hint: /settings compact native on|off  |  /settings compact stale-ttl <secs|default>  |  /settings compact-model <spec>  |  /settings compact-reasoning <level>  |  /settings advisor-model <spec>  |  /settings reset{}",
            out_pal.dim(),
            out_pal.reset()
        );
        return;
    }

    let Some((subcmd, arg)) = split_first_token(trimmed) else {
        return;
    };
    let arg = arg.trim();

    if subcmd.eq_ignore_ascii_case("compact-model") || subcmd.eq_ignore_ascii_case("advisor-model")
    {
        let is_advisor = subcmd.eq_ignore_ascii_case("advisor-model");
        let cmd_name = if is_advisor {
            "advisor-model"
        } else {
            "compact-model"
        };
        let field_name = if is_advisor {
            "advisor_model"
        } else {
            "compact_model"
        };
        if arg.is_empty() {
            println!(
                "{}Usage: /settings {cmd_name} <backend/model|model|default>{}",
                out_pal.yellow(),
                out_pal.reset()
            );
            return;
        }
        let mut settings = crate::settings::load_settings_from(settings_path);
        let (backend, model) = parse_model_spec(arg);
        if is_advisor {
            settings.advisor_backend = backend;
            settings.advisor_model = model;
        } else {
            settings.compact_backend = backend;
            settings.compact_model = model;
        }
        match save_settings_keeping_design_at(settings_path, &settings) {
            Ok(path) => {
                let formatted = if is_advisor {
                    format_advisor_model_setting(&settings)
                } else {
                    format_compact_model_setting(&settings)
                };
                println!(
                    "{}[settings] {field_name} set to {formatted} (saved to {}){}",
                    out_pal.green(),
                    path.display(),
                    out_pal.reset()
                );
            }
            Err(err) => {
                eprintln!("{}✗ [settings] {err:#}{}", err_pal.red(), err_pal.reset());
            }
        }
        return;
    }

    if subcmd.eq_ignore_ascii_case("compact-reasoning") {
        if arg.is_empty() {
            println!(
                "{}Usage: /settings compact-reasoning <level|default>{}",
                out_pal.yellow(),
                out_pal.reset()
            );
            return;
        }
        let mut settings = crate::settings::load_settings_from(settings_path);
        settings.compact_reasoning = if matches!(
            arg.to_ascii_lowercase().as_str(),
            "default" | "none" | "clear" | "reset"
        ) {
            None
        } else {
            Some(arg.to_string())
        };
        match save_settings_keeping_design_at(settings_path, &settings) {
            Ok(path) => {
                let shown = settings.compact_reasoning.as_deref().unwrap_or("default");
                println!(
                    "{}[settings] compact_reasoning set to {shown} (saved to {}){}",
                    out_pal.green(),
                    path.display(),
                    out_pal.reset()
                );
            }
            Err(err) => {
                eprintln!("{}✗ [settings] {err:#}{}", err_pal.red(), err_pal.reset());
            }
        }
        return;
    }

    if subcmd.eq_ignore_ascii_case("rtk") {
        let enabled = match arg.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "1" => true,
            "off" | "false" | "no" | "0" => false,
            _ => {
                println!(
                    "{}Usage: /settings rtk on|off{}",
                    out_pal.yellow(),
                    out_pal.reset()
                );
                return;
            }
        };
        let mut settings = crate::settings::load_settings_from(settings_path);
        settings.rtk_condense = enabled;
        match save_settings_keeping_design_at(settings_path, &settings) {
            Ok(path) => {
                crate::tools::shell::set_rtk_enabled(enabled);
                println!(
                    "{}[settings] rtk_condense set to {enabled} (saved to {}){}",
                    out_pal.green(),
                    path.display(),
                    out_pal.reset()
                );
            }
            Err(err) => {
                eprintln!("{}✗ [settings] {err:#}{}", err_pal.red(), err_pal.reset());
            }
        }
        return;
    }

    if subcmd.eq_ignore_ascii_case("account-strategy")
        || subcmd.eq_ignore_ascii_case("account_strategy")
    {
        if arg.is_empty() {
            println!(
                "{}Usage: /settings account-strategy <{}|default>{}",
                out_pal.yellow(),
                crate::settings::ACCOUNT_STRATEGIES.join("|"),
                out_pal.reset()
            );
            return;
        }
        match crate::settings::save_account_strategy_to(settings_path, arg) {
            Ok(strategy) => println!(
                "{}[settings] account_strategy = {} (saved to {}){}",
                out_pal.green(),
                crate::settings::format_account_strategy(strategy),
                settings_path.display(),
                out_pal.reset()
            ),
            Err(err) => eprintln!("{}✗ [settings] {err:#}{}", err_pal.red(), err_pal.reset()),
        }
        return;
    }

    if subcmd.eq_ignore_ascii_case("role")
        && crate::settings::is_role_candidate_list_subcommand(arg)
    {
        let settings = crate::settings::load_settings_from(settings_path);
        let rc_path = if cfg!(test) {
            settings_path.with_file_name(harness_core::paths::ROLE_CANDIDATES_FILE)
        } else {
            crate::settings::default_role_candidates_path()
        };
        match crate::settings::apply_role_candidates_file_command(&rc_path, &settings, arg) {
            Ok((msg, true)) => println!(
                "{}[role] {msg} (saved to {}){}",
                out_pal.green(),
                rc_path.display(),
                out_pal.reset()
            ),
            Ok((msg, false)) => println!("{}{msg}{}", out_pal.green(), out_pal.reset()),
            Err(err) => eprintln!("{}✗ [role] {err:#}{}", err_pal.red(), err_pal.reset()),
        }
        return;
    }

    if subcmd.eq_ignore_ascii_case("role")
        || subcmd.eq_ignore_ascii_case("compact")
        || subcmd.eq_ignore_ascii_case("subagent")
        || subcmd.eq_ignore_ascii_case("replay")
    {
        let mut settings = crate::settings::load_settings_from(settings_path);
        let applied = if subcmd.eq_ignore_ascii_case("role") {
            crate::settings::apply_role_command(&mut settings, arg)
        } else if subcmd.eq_ignore_ascii_case("compact") {
            crate::settings::apply_compact_setting(&mut settings, arg)
        } else if subcmd.eq_ignore_ascii_case("subagent") {
            crate::settings::apply_subagent_setting(&mut settings, arg)
        } else {
            crate::settings::apply_replay_setting(&mut settings, arg)
        };
        match applied.and_then(|msg| {
            save_settings_keeping_design_at(settings_path, &settings).map(|p| (msg, p))
        }) {
            Ok((msg, path)) => println!(
                "{}[settings] {msg} (saved to {}){}",
                out_pal.green(),
                path.display(),
                out_pal.reset()
            ),
            Err(err) => eprintln!("{}✗ [settings] {err:#}{}", err_pal.red(), err_pal.reset()),
        }
        return;
    }

    if subcmd.eq_ignore_ascii_case("reset") && arg.is_empty() {
        let settings = HarnessSettings::default();
        match save_settings_keeping_design_at(settings_path, &settings) {
            Ok(path) => {
                println!(
                    "{}[settings] reset to defaults (saved to {}){}",
                    out_pal.green(),
                    path.display(),
                    out_pal.reset()
                );
            }
            Err(err) => {
                eprintln!("{}✗ [settings] {err:#}{}", err_pal.red(), err_pal.reset());
            }
        }
        return;
    }

    println!(
        "{}Usage: /settings [show | account-strategy <name> | compact native on|off | compact stale-ttl <secs|default> | rtk on|off | compact-model <spec> | compact-reasoning <level> | advisor-model <spec> | role <role> <backend> <model> [reasoning] | subagent <key> <value> | replay <key> <value> | reset]{}",
        out_pal.yellow(),
        out_pal.reset()
    );
}

pub(super) fn handle_history_command(
    session: &AcpSession,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let limit = if rest.is_empty() {
        15
    } else {
        match rest.parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => {
                println!(
                    "{}Usage: /history [limit]{}",
                    out_pal.yellow(),
                    out_pal.reset()
                );
                return;
            }
        }
    };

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
            for s in sessions {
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
                let preview = compact_preview(&s.preview, 60);
                println!(
                    "  {}  {}{}{}  {}  {} turns  {}{}",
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
                "{}Hint: Resume later with: mini_harness -r <id> or -c{}",
                out_pal.dim(),
                out_pal.reset()
            );
        }
        Err(err) => {
            eprintln!("{}✗ [history] {err:#}{}", err_pal.red(), err_pal.reset());
        }
    }
}

pub(super) fn compact_preview(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = collapsed.chars().take(keep).collect();
    out.push_str("...");
    out
}

pub(super) fn handle_read_command(
    guard: &WorkspaceGuard,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let args: Vec<&str> = rest.split_whitespace().collect();
    if args.is_empty() {
        println!(
            "{}Usage: /read <path> [offset] [limit]{}",
            out_pal.yellow(),
            out_pal.reset()
        );
        return;
    }

    let path = args[0].to_string();
    let offset = match args.get(1) {
        Some(s) => match s.parse::<usize>() {
            Ok(v) => Some(v),
            Err(_) => {
                eprintln!(
                    "{}✗ [read] invalid offset: {s}{}",
                    err_pal.red(),
                    err_pal.reset()
                );
                return;
            }
        },
        None => None,
    };
    let limit = match args.get(2) {
        Some(s) => match s.parse::<usize>() {
            Ok(v) => Some(v),
            Err(_) => {
                eprintln!(
                    "{}✗ [read] invalid limit: {s}{}",
                    err_pal.red(),
                    err_pal.reset()
                );
                return;
            }
        },
        None => None,
    };

    match run_read(
        guard,
        ReadArgs {
            path,
            offset,
            limit,
            ..Default::default()
        },
    ) {
        Ok(out) => println!("{out}"),
        Err(err) => eprintln!("{}✗ [read] {err}{}", err_pal.red(), err_pal.reset()),
    }
}

pub(super) async fn run_local_shell(
    guard: &WorkspaceGuard,
    command: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    if command.is_empty() {
        println!(
            "{}Usage: !<cmd>  or  /shell <cmd>{}",
            out_pal.yellow(),
            out_pal.reset()
        );
        return;
    }

    tokio::select! {
        res = run_shell(
            guard,
            ShellArgs {
                command: command.to_string(),
                ..Default::default()
            },
        ) => match res {
            Ok(out) => println!("{out}"),
            Err(err) => eprintln!("{}✗ [shell] {err:#}{}", err_pal.red(), err_pal.reset()),
        },
        sig = tokio::signal::ctrl_c() => {
            if sig.is_ok() {
                eprintln!("\n{}[shell cancelled]{}", err_pal.dim(), err_pal.reset());
            }
        }
    }
}

pub(super) async fn handle_workers_command(
    switcher: &SessionSwitcher,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let selector = (!rest.trim().is_empty()).then(|| rest.trim());
    let target: FleetClientTarget = resolve_fleet_client_target(
        switcher.remote_addr.as_deref(),
        switcher.remote_token.as_deref(),
        switcher.remote_tls.clone(),
    );

    match fetch_fleet_list(&target, selector).await {
        Ok(snapshot) => print_workers_snapshot(&snapshot, &target.server, out_pal),
        Err(err) => {
            tracing::warn!(target: "mh::repl", server = %target.server, "workers list failed: {err:#}");
            eprintln!(
                "{}✗ [workers] {err:#} (server: {}){}",
                err_pal.red(),
                target.server,
                err_pal.reset()
            );
            eprintln!(
                "{}  Hint: start `mini_harness serve` or set `--server` / `MINI_HARNESS_SERVER`{}",
                err_pal.dim(),
                err_pal.reset()
            );
        }
    }
}

pub(super) fn pad_cell(text: &str, width: usize) -> String {
    let cur = text.width();
    if cur >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - cur))
    }
}

pub(super) fn print_workers_snapshot(snapshot: &FleetListSnapshot, server: &str, pal: Palette) {
    if snapshot.workers.is_empty() {
        println!("{}No workers matched.{}", pal.dim(), pal.reset());
    } else {
        let headers = [
            "ID", "STATUS", "OS/ARCH", "TAGS", "PERM", "RTT", "TASKS", "CWD",
        ];
        let rows: Vec<[String; 8]> = snapshot
            .workers
            .iter()
            .map(|w| {
                let tags = if w.tags.is_empty() {
                    "-".to_string()
                } else {
                    w.tags.join(",")
                };
                let rtt = w
                    .rtt_ms
                    .map(|ms| format!("{ms}ms"))
                    .unwrap_or_else(|| "-".to_string());
                let tasks = format!("{}/{}", w.active_tasks, w.inflight);
                [
                    w.id.clone(),
                    w.status.clone(),
                    format!("{}/{}", w.os, w.arch),
                    tags,
                    w.permission.clone(),
                    rtt,
                    tasks,
                    w.cwd.clone(),
                ]
            })
            .collect();

        let mut widths = [0usize; 8];
        for (i, h) in headers.iter().enumerate() {
            widths[i] = h.width();
        }
        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.width());
            }
        }

        let mut header_line = String::new();
        for (i, h) in headers.iter().enumerate() {
            if i > 0 {
                header_line.push_str("  ");
            }
            if i == headers.len() - 1 {
                header_line.push_str(h);
            } else {
                header_line.push_str(&pad_cell(h, widths[i]));
            }
        }
        println!("{}{header_line}{}", pal.bold(), pal.reset());

        for row in &rows {
            let status_color = match row[1].as_str() {
                "online" => pal.green(),
                "busy" => pal.yellow(),
                "degraded" => pal.red(),
                _ => pal.dim(),
            };
            let perm_color = match row[4].as_str() {
                "auto-all" => pal.yellow(),
                "auto-read" => pal.green(),
                "plan" => pal.cyan(),
                "ask" => pal.cyan(),
                _ => "",
            };
            let id_col = format!(
                "{}{}{}",
                pal.cyan(),
                pad_cell(&row[0], widths[0]),
                pal.reset()
            );
            let status_col = format!(
                "{status_color}{}{}",
                pad_cell(&row[1], widths[1]),
                pal.reset()
            );
            let os_col = pad_cell(&row[2], widths[2]);
            let tags_col = pad_cell(&row[3], widths[3]);
            let perm_col = format!(
                "{perm_color}{}{}",
                pad_cell(&row[4], widths[4]),
                pal.reset()
            );
            let rtt_col = pad_cell(&row[5], widths[5]);
            let tasks_col = pad_cell(&row[6], widths[6]);
            let cwd_col = format!("{}{}{}", pal.dim(), row[7], pal.reset());

            println!(
                "{id_col}  {status_col}  {os_col}  {tags_col}  {perm_col}  {rtt_col}  {tasks_col}  {cwd_col}"
            );
        }
    }

    println!(
        "{}ACP: {}/{} (server: {server}){}",
        pal.dim(),
        snapshot.acp_active,
        snapshot.acp_max,
        pal.reset()
    );
}

pub(super) fn save_settings_keeping_design_at(
    path: &std::path::Path,
    settings: &HarnessSettings,
) -> anyhow::Result<std::path::PathBuf> {
    crate::design::preserving_design(path, || {
        crate::settings::save_settings_to(path, settings)?;
        Ok(path.to_path_buf())
    })
}
