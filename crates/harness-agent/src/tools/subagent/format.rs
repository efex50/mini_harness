use super::*;

pub(super) fn collect_family_aliases(
    primary: &dyn crate::backends::BackendProvider,
    all: &[&'static dyn crate::backends::BackendProvider],
) -> (Vec<&'static str>, Vec<&'static str>) {
    let mut aliases: Vec<&'static str> = Vec::new();
    let mut secondary_ids: Vec<&'static str> = Vec::new();
    let primary_models = primary.default_models();

    for &alias in primary.aliases() {
        if alias != primary.id() && !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }

    for &other in all {
        if other.id() == primary.id() {
            continue;
        }
        let same_family = other.default_models().len() == primary_models.len()
            && other
                .default_models()
                .iter()
                .zip(primary_models.iter())
                .all(|(a, b)| a.id == b.id);
        if !same_family {
            continue;
        }
        secondary_ids.push(other.id());
        if !aliases.contains(&other.id()) {
            aliases.push(other.id());
        }
        for &alias in other.aliases() {
            if alias != primary.id() && !aliases.contains(&alias) {
                aliases.push(alias);
            }
        }
    }

    (aliases, secondary_ids)
}

pub(super) fn format_backend_catalog(
    guard: &WorkspaceGuard,
    args: &SubagentArgs,
    remote: Option<&RemoteSubagentTarget>,
) -> anyhow::Result<String> {
    let header = match remote {
        Some(target) => format!("[subagent backends (remote: {})]", target.server_addr),
        None => "[subagent backends]".to_string(),
    };
    let mut lines = vec![header];
    let all = crate::backends::all_backends();
    let mut alias_notes: Vec<String> = Vec::new();
    for provider in crate::backends::picker_backends() {
        let (aliases, secondary_ids) = collect_family_aliases(provider, &all);
        for sec in secondary_ids {
            alias_notes.push(format!("{sec} -> alias of {}", provider.id()));
        }
        let alias_suffix = if aliases.is_empty() {
            String::new()
        } else {
            format!(" [aliases: {}]", aliases.join(", "))
        };
        if let Some(target) = remote {
            lines.push(format!(
                "- {} ({}){}: mode: remote server ({})",
                provider.id(),
                provider.display_name(),
                alias_suffix,
                target.server_addr
            ));
        } else {
            let (cmd_str, installed) = match provider.resolve_command() {
                Ok((prog, cmd_args)) => {
                    let full = format_command_line(&prog, &cmd_args);
                    let ok = is_program_installed(&prog);
                    (full, if ok { "yes" } else { "no" })
                }
                Err(err) => (format!("(unresolved: {err})"), "no"),
            };
            lines.push(format!(
                "- {} ({}){}: command=`{}` installed: {}",
                provider.id(),
                provider.display_name(),
                alias_suffix,
                cmd_str,
                installed
            ));
        }
        let models: Vec<String> = provider
            .default_models()
            .iter()
            .map(|m| format!("{} — {}", m.id, m.name))
            .collect();
        if models.is_empty() {
            lines.push("  models: (none)".to_string());
        } else {
            lines.push(format!("  models: {}", models.join(", ")));
        }
    }
    if !alias_notes.is_empty() {
        lines.push(format!("Aliases: {}", alias_notes.join(", ")));
    }

    if args.dry_run == Some(true)
        && (args.backend.is_some() || args.cmd.is_some() || args.role.is_some())
    {
        let selection = select_role(args, remote.is_some())?;
        let (backend, custom_cmd) = resolve_backend_and_cmd(args, &selection)?;
        let raw_cwd = args.cwd.as_deref().unwrap_or(".");
        let cwd = guard.resolve_existing(raw_cwd)?;
        if !cwd.is_dir() {
            bail!("cwd is not a directory: {}", guard.display_rel(&cwd));
        }
        let permission = parse_permission_mode(args.permission.as_deref())?;
        let account_policy = parse_account_policy(args.account_policy.as_deref())?;
        let pinned_account = non_empty_opt(args.account.as_deref());
        let is_remote_acp = remote.is_some() && custom_cmd.is_none();
        if let Some(pin) = pinned_account.as_deref() {
            let remote_override = is_remote_acp.then_some(backend).filter(|_| {
                non_empty_opt(args.backend.as_deref()).is_some()
                    || args
                        .role
                        .as_deref()
                        .and_then(|r| roles::split_role_spec(r).1)
                        .is_some()
            });
            validate_subagent_pinned_account(pin, is_remote_acp, backend, remote_override)?;
        }
        let account_suffix = pinned_account
            .map(|a| format!(" account={a}"))
            .unwrap_or_default();
        let policy_suffix = args
            .account_policy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|_| format!(" account_policy={account_policy}"))
            .unwrap_or_default();
        let model_label = selection.model.as_deref().unwrap_or("default").to_string();
        let model_label = model_label.as_str();

        lines.push(String::new());
        lines.push("[subagent dry_run]".to_string());
        lines.push(format!(
            "role={} resolved: {}{}",
            selection.role,
            roles::role_label(
                &selection.role,
                &backend.to_string(),
                selection.model.as_deref(),
                selection.reasoning.as_deref()
            ),
            selection
                .note
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default()
        ));
        if let Some(target) = remote
            && custom_cmd.is_none()
        {
            lines.push(format!(
                "backend={backend} mode: remote server ({}) cwd={} permission={permission} model={model_label}{account_suffix}{policy_suffix}",
                target.server_addr,
                guard.display_rel(&cwd)
            ));
        } else {
            let (prog, cmd_args) = resolve_backend_command(backend, custom_cmd.as_deref())?;
            let resolved_cmd = format_command_line(&prog, &cmd_args);
            let installed = if is_program_installed(&prog) {
                "yes"
            } else {
                "no"
            };
            lines.push(format!(
                "backend={backend} command=`{resolved_cmd}` installed: {installed} cwd={} permission={permission} model={model_label}{account_suffix}{policy_suffix}",
                guard.display_rel(&cwd)
            ));
        }
    }

    Ok(lines.join("\n"))
}

pub(super) fn format_command_line(prog: &str, args: &[String]) -> String {
    if args.is_empty() {
        prog.to_string()
    } else {
        format!("{prog} {}", args.join(" "))
    }
}

pub(crate) fn is_program_installed(program: &str) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() || path.components().count() > 1 {
        return is_executable_file(path);
    }
    let Some(path_val) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_val).any(|dir| is_executable_file(&dir.join(trimmed)))
}

pub(super) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[allow(clippy::too_many_arguments)]
/// Number of completed turns of a worker session (C14).
pub(super) fn worker_turns(session_id: &str) -> usize {
    harness_core::sync::lock_or_recover(subagent_sessions(), "subagent-sessions")
        .get(session_id.trim())
        .map_or(0, Vec::len)
}

/// Inserts the per-worker turn count and this turn's usage right below the result header.
pub(super) fn add_worker_stats(
    output: &str,
    turns: usize,
    turn_usage: &crate::acp::TokenUsage,
) -> String {
    let (header, rest) = output.split_once('\n').unwrap_or((output, ""));
    let usage_line = if turn_usage.is_zero() {
        "n/a".to_string()
    } else {
        usage::format_usage_line(turn_usage)
    };
    format!("{header}\nworker_turns: {turns}\nusage: {usage_line}\n{rest}")
}

pub(super) fn format_subagent_output(
    backend: &str,
    agent_name: &str,
    model: &str,
    session_id: &str,
    stop_reason: &str,
    elapsed_ms: u128,
    meta: &RunMeta,
    collected: &CollectedSubagentEvents,
) -> String {
    let role = &meta.role;
    let reasoning = meta.reasoning.as_deref().unwrap_or("default");
    let account_part = meta
        .account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|a| format!(" account={a}"))
        .unwrap_or_default();
    let session_part = if session_id.trim().is_empty() {
        String::new()
    } else {
        format!(" session={session_id}")
    };
    let mut out = format!(
        "[subagent backend={backend} role={role} agent=\"{agent_name}\" model={model} reasoning={reasoning}{account_part} stop={stop_reason} elapsed={elapsed_ms}ms{session_part}]"
    );
    if let Some(note) = &meta.note {
        out.push_str("\nnote: ");
        out.push_str(note);
    }

    if !collected.executed_tools.is_empty() {
        out.push_str("\ntools: ");
        out.push_str(&collected.executed_tools.join("; "));
    }
    if !collected.blocked_tools.is_empty() {
        out.push_str("\nblocked_builtins: ");
        out.push_str(&collected.blocked_tools.join(", "));
    }
    if !collected.errors.is_empty() {
        out.push_str("\nerrors: ");
        out.push_str(&collected.errors.join("; "));
    }

    let body = collected.agent_output.trim();
    if !body.is_empty() {
        out.push_str("\n\n");
        out.push_str(body);
    } else {
        out.push_str("\n\n(no output)");
    }

    out
}
