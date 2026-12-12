use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReplSuggestion {
    pub(super) fill: String,
    pub(super) desc: String,
    pub(super) takes_arg: bool,
}

pub(super) struct ReplSuggestionCtx<'a> {
    pub(super) backend_preset: BackendPreset,
    pub(super) backend_label: &'a str,
    pub(super) models: &'a SessionModels,
    pub(super) settings: &'a HarnessSettings,
    pub(super) active_session_id: &'a str,
    pub(super) recent_sessions: &'a [SessionSummary],
    pub(super) skills: &'a [(String, String)],
}

pub(super) async fn compute_repl_suggestions_for_session(
    buf: &str,
    session: &AcpSession,
    backend_label: &str,
) -> Vec<ReplSuggestion> {
    let trimmed = buf.trim_start();
    let needs_sessions = ["/session", "/sessions", "/resume"].iter().any(|cmd| {
        trimmed
            .strip_prefix(cmd)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    });
    let recent_sessions = if needs_sessions {
        session
            .history_store()
            .list_sessions(None, 10)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let settings = if trimmed.starts_with("/settings") || trimmed.starts_with("/config") {
        load_settings()
    } else {
        HarnessSettings::default()
    };
    let skills: Vec<(String, String)> = if trimmed
        .strip_prefix("/skills")
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    {
        crate::skills_cmd::load_workspace_skills(session.guard().root(), &default_settings_path())
            .index
            .entries()
            .iter()
            .map(|e| (e.id.clone(), e.meta.description.clone()))
            .collect()
    } else {
        Vec::new()
    };
    let models = session.models().read().await.clone();
    let ctx = ReplSuggestionCtx {
        backend_preset: session.backend_preset(),
        backend_label,
        models: &models,
        settings: &settings,
        active_session_id: session.session_id(),
        recent_sessions: &recent_sessions,
        skills: &skills,
    };
    compute_repl_suggestions(buf, &ctx)
}

pub(super) fn push_grouped_model_suggestions(
    out: &mut Vec<ReplSuggestion>,
    seen: &mut HashSet<String>,
    cmd_prefix: &str,
    query: &str,
    ctx: &ReplSuggestionCtx<'_>,
    mark_active: bool,
) {
    let query_lower = query.to_ascii_lowercase();
    let cur_models = merge_models(ctx.models.available.clone(), ctx.backend_preset);

    if !query_lower.contains('/') {
        for m in &cur_models {
            if query_lower.is_empty()
                || m.id.to_ascii_lowercase().contains(&query_lower)
                || m.name.to_ascii_lowercase().contains(&query_lower)
            {
                let fill = format!("{cmd_prefix}{}", m.id);
                if seen.insert(fill.clone()) {
                    let is_active =
                        mark_active && ctx.models.current_model.as_deref() == Some(m.id.as_str());
                    let marker = if is_active { " *" } else { "" };
                    out.push(ReplSuggestion {
                        fill,
                        desc: format!("{} ({}){marker}", m.name, ctx.backend_label),
                        takes_arg: false,
                    });
                }
            }
        }
    }

    for b in picker_backends() {
        let is_cur = backends_equivalent(b.preset(), ctx.backend_preset);
        if query_lower.is_empty() && is_cur {
            continue;
        }
        let models = if is_cur {
            cur_models.clone()
        } else {
            catalog_models_for(b.preset())
        };
        for m in models {
            let qualified = format!("{}/{}", b.id(), m.id);
            if query_lower.is_empty()
                || qualified.to_ascii_lowercase().contains(&query_lower)
                || m.id.to_ascii_lowercase().contains(&query_lower)
                || m.name.to_ascii_lowercase().contains(&query_lower)
            {
                let fill = format!("{cmd_prefix}{qualified}");
                if seen.insert(fill.clone()) {
                    let is_active = mark_active
                        && is_cur
                        && ctx.models.current_model.as_deref() == Some(m.id.as_str());
                    let marker = if is_active { " *" } else { "" };
                    out.push(ReplSuggestion {
                        fill,
                        desc: format!("{} ({}){marker}", m.name, b.id()),
                        takes_arg: false,
                    });
                }
            }
        }
    }
}

pub(super) fn compute_repl_suggestions(
    buf: &str,
    ctx: &ReplSuggestionCtx<'_>,
) -> Vec<ReplSuggestion> {
    let trimmed = buf.trim_start();
    if !trimmed.starts_with('/') {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if !trimmed.chars().any(char::is_whitespace) {
        const COMMANDS: &[(&str, &str, bool)] = &[
            ("/help", "Show help", false),
            ("/backend", "Switch active backend", true),
            ("/model", "List or switch model & reasoning", true),
            (
                "/mode",
                "Switch permission mode (auto-read|plan|ask|auto-all)",
                true,
            ),
            ("/net", "Show or switch network policy (off|ask|on)", true),
            ("/session", "List, start, or resume sessions", true),
            ("/compact", "Compact conversation into a new session", false),
            ("/settings", "Show or update harness settings", true),
            (
                "/role",
                "Set subagent role model: /role <role> <backend> <model> [reasoning]",
                true,
            ),
            ("/subagent", "Run a one-shot subagent", true),
            ("/design", "Multi-model design review of a brief", true),
            (
                "/provision",
                "Worker provisioning: list|approve|deny|claim <id>",
                true,
            ),
            (
                "/primer",
                "Project primer: /primer [refresh|show|off|on]",
                true,
            ),
            (
                "/skills",
                "List loaded skills or read one (/skills [read <name>])",
                true,
            ),
            ("/workers", "List connected fleet workers", true),
            (
                "/fleet",
                "List connected fleet workers (alias for /workers)",
                true,
            ),
            ("/ls", "List workspace files locally", false),
            ("/read", "Read a workspace file locally", true),
            ("/shell", "Run a local shell command", true),
            ("/thoughts", "Toggle thought display", false),
            ("/history", "List saved conversation sessions", false),
            ("/status", "Show session & policy status", false),
            ("/stats", "Show token usage & prompt-cache hit rate", false),
            ("/debug", "Inspect and export diagnostics logs", false),
            ("/clear", "Clear terminal screen", false),
            ("/exit", "Exit REPL", false),
            ("/quit", "Exit REPL", false),
        ];
        let lower = trimmed.to_ascii_lowercase();
        for (cmd, desc, takes_arg) in COMMANDS {
            if cmd.starts_with(&lower) {
                out.push(ReplSuggestion {
                    fill: (*cmd).to_string(),
                    desc: (*desc).to_string(),
                    takes_arg: *takes_arg,
                });
            }
        }
        return out;
    }

    if let Some(rest) = trimmed.strip_prefix("/backend")
        && rest.starts_with(char::is_whitespace)
    {
        let prefix = rest.trim_start().to_ascii_lowercase();
        for b in picker_backends() {
            let is_active = backends_equivalent(b.preset(), ctx.backend_preset);
            let marker = if is_active { " *" } else { "" };
            if prefix.is_empty()
                || b.id().to_ascii_lowercase().starts_with(&prefix)
                || b.id().to_ascii_lowercase().contains(&prefix)
                || b.display_name().to_ascii_lowercase().contains(&prefix)
            {
                let fill = format!("/backend {}", b.id());
                if seen.insert(fill.clone()) {
                    out.push(ReplSuggestion {
                        fill,
                        desc: format!("{}{marker}", b.display_name()),
                        takes_arg: false,
                    });
                }
            }
        }
        for b in all_backends() {
            let is_active = backends_equivalent(b.preset(), ctx.backend_preset);
            let marker = if is_active { " *" } else { "" };
            for alias in std::iter::once(b.id()).chain(b.aliases().iter().copied()) {
                let alias_lower = alias.to_ascii_lowercase();
                if prefix.is_empty()
                    || alias_lower.starts_with(&prefix)
                    || alias_lower.contains(&prefix)
                {
                    let fill = format!("/backend {alias}");
                    if seen.insert(fill.clone()) {
                        let note = if alias == b.id() {
                            format!("{}{marker}", b.display_name())
                        } else {
                            format!("alias for {} ({}){marker}", b.id(), b.display_name())
                        };
                        out.push(ReplSuggestion {
                            fill,
                            desc: note,
                            takes_arg: false,
                        });
                    }
                }
            }
        }
        return out;
    }

    if let Some(rest) = trimmed.strip_prefix("/model")
        && rest.starts_with(char::is_whitespace)
    {
        let after = rest.trim_start();
        // Second argument: reasoning level for `/model <model> <reasoning>`.
        if let Some((model_tok, tail)) = split_first_token(after)
            && !tail.is_empty()
        {
            let tail_query = tail.trim_start().to_ascii_lowercase();
            // Resolve the first argument so second-arg suggestions match the *target*
            // model/backend, not the currently active one.
            let (target_preset, target_model) = match resolve_model_target_by_name(
                model_tok,
                ctx.backend_preset,
                &ctx.models.available,
            ) {
                Ok((preset, id)) => (preset.unwrap_or(ctx.backend_preset), Some(id)),
                Err(_) => (ctx.backend_preset, ctx.models.current_model.clone()),
            };
            let same_backend = backends_equivalent(target_preset, ctx.backend_preset);
            let levels = reasoning_levels_for_session(
                target_preset,
                target_model.as_deref(),
                if same_backend {
                    &ctx.models.available_reasoning
                } else {
                    &[]
                },
                same_backend && ctx.models.has_config_options,
            );
            for lvl in levels {
                if tail_query.is_empty()
                    || lvl.id.to_ascii_lowercase().contains(&tail_query)
                    || lvl.name.to_ascii_lowercase().contains(&tail_query)
                {
                    let fill = format!("/model {model_tok} {}", lvl.id);
                    if seen.insert(fill.clone()) {
                        let is_active = same_backend
                            && target_model.as_deref() == ctx.models.current_model.as_deref()
                            && ctx.models.current_reasoning.as_deref() == Some(lvl.id.as_str());
                        let base = if lvl.name != lvl.id && !lvl.name.is_empty() {
                            if let Some(d) = lvl.description.as_deref().filter(|s| !s.is_empty()) {
                                format!("{} ({d})", lvl.name)
                            } else {
                                lvl.name.clone()
                            }
                        } else if let Some(d) = lvl.description.as_deref().filter(|s| !s.is_empty())
                        {
                            d.to_string()
                        } else {
                            "effort level".to_string()
                        };
                        let desc = if is_active { format!("{base} *") } else { base };
                        out.push(ReplSuggestion {
                            fill,
                            desc,
                            takes_arg: false,
                        });
                    }
                }
            }
            return out;
        }
        push_grouped_model_suggestions(
            &mut out,
            &mut seen,
            "/model ",
            rest.trim_start(),
            ctx,
            true,
        );
        return out;
    }

    if let Some(rest) = trimmed.strip_prefix("/mode")
        && rest.starts_with(char::is_whitespace)
    {
        let prefix = rest.trim_start().to_ascii_lowercase();
        for (m, desc) in [
            ("auto-read", "Auto-approve ls/read, prompt on edit/shell"),
            (
                "plan",
                "Read-only: investigate and plan, reject edits/commands",
            ),
            ("ask", "Prompt for every tool permission"),
            ("auto-all", "Auto-approve all harness tools"),
        ] {
            if prefix.is_empty() || m.starts_with(&prefix) || m.contains(&prefix) {
                out.push(ReplSuggestion {
                    fill: format!("/mode {m}"),
                    desc: desc.to_string(),
                    takes_arg: false,
                });
            }
        }
        return out;
    }

    if let Some(rest) = trimmed.strip_prefix("/net")
        && rest.starts_with(char::is_whitespace)
    {
        let prefix = rest.trim_start().to_ascii_lowercase();
        for (p, desc) in [
            (
                "off",
                "Deny network access (web tools & network egress disabled)",
            ),
            (
                "ask",
                "Allow web_search/web_fetch; ask human for egress/browser",
            ),
            ("on", "Allow network access without asking"),
        ] {
            if prefix.is_empty() || p.starts_with(&prefix) || p.contains(&prefix) {
                out.push(ReplSuggestion {
                    fill: format!("/net {p}"),
                    desc: desc.to_string(),
                    takes_arg: false,
                });
            }
        }
        return out;
    }

    for cmd in ["/session", "/sessions", "/resume"] {
        if let Some(rest) = trimmed.strip_prefix(cmd)
            && rest.starts_with(char::is_whitespace)
        {
            let prefix = rest.trim_start().to_ascii_lowercase();
            for (sub, desc) in [
                ("new", "Start a fresh session"),
                ("list", "List saved sessions"),
            ] {
                if prefix.is_empty() || sub.starts_with(&prefix) || sub.contains(&prefix) {
                    let fill = format!("{cmd} {sub}");
                    if seen.insert(fill.clone()) {
                        out.push(ReplSuggestion {
                            fill,
                            desc: desc.to_string(),
                            takes_arg: false,
                        });
                    }
                }
            }
            for (idx, s) in ctx.recent_sessions.iter().enumerate() {
                let num_str = (idx + 1).to_string();
                let marker = if s.session_id == ctx.active_session_id {
                    " *"
                } else {
                    ""
                };
                let preview = compact_preview(&s.preview, 36);
                if prefix.is_empty()
                    || s.session_id.to_ascii_lowercase().contains(&prefix)
                    || num_str.starts_with(&prefix)
                    || s.backend.to_ascii_lowercase().contains(&prefix)
                    || preview.to_ascii_lowercase().contains(&prefix)
                {
                    let fill = format!("{cmd} {}", s.session_id);
                    if seen.insert(fill.clone()) {
                        let model = s
                            .model
                            .as_deref()
                            .filter(|m| !m.is_empty())
                            .unwrap_or("default");
                        let desc = if preview.is_empty() {
                            format!(
                                "#{} {} ({}, {} turns){marker}",
                                idx + 1,
                                s.backend,
                                model,
                                s.turn_count
                            )
                        } else {
                            format!(
                                "#{} {} ({}, {}t): {preview}{marker}",
                                idx + 1,
                                s.backend,
                                model,
                                s.turn_count
                            )
                        };
                        out.push(ReplSuggestion {
                            fill,
                            desc,
                            takes_arg: false,
                        });
                    }
                }
            }
            return out;
        }
    }

    for cmd in ["/settings", "/config"] {
        if let Some(rest) = trimmed.strip_prefix(cmd)
            && rest.starts_with(char::is_whitespace)
        {
            let after_cmd = rest.trim_start();
            for (sub, default_desc) in [
                ("compact-model", "Use active session model"),
                ("advisor-model", "Use default advisor model"),
            ] {
                if let Some(arg) = after_cmd.strip_prefix(sub)
                    && arg.starts_with(char::is_whitespace)
                {
                    let query = arg.trim_start();
                    let query_lower = query.to_ascii_lowercase();
                    if query_lower.is_empty() || "default".starts_with(&query_lower) {
                        let fill = format!("{cmd} {sub} default");
                        if seen.insert(fill.clone()) {
                            out.push(ReplSuggestion {
                                fill,
                                desc: default_desc.to_string(),
                                takes_arg: false,
                            });
                        }
                    }
                    let prefix = format!("{cmd} {sub} ");
                    push_grouped_model_suggestions(&mut out, &mut seen, &prefix, query, ctx, false);
                    return out;
                }
            }

            if let Some(arg) = after_cmd.strip_prefix("compact-reasoning")
                && arg.starts_with(char::is_whitespace)
            {
                let query = arg.trim_start().to_ascii_lowercase();
                if query.is_empty() || "default".starts_with(&query) {
                    let fill = format!("{cmd} compact-reasoning default");
                    if seen.insert(fill.clone()) {
                        out.push(ReplSuggestion {
                            fill,
                            desc: "Clear override (use default)".to_string(),
                            takes_arg: false,
                        });
                    }
                }
                let levels = compact_reasoning_levels(
                    ctx.settings,
                    ctx.backend_preset,
                    ctx.models.current_model.as_deref(),
                    &ctx.models.available_reasoning,
                    ctx.models.has_config_options,
                );
                for lvl in levels {
                    if query.is_empty()
                        || lvl.id.to_ascii_lowercase().contains(&query)
                        || lvl.name.to_ascii_lowercase().contains(&query)
                    {
                        let fill = format!("{cmd} compact-reasoning {}", lvl.id);
                        if seen.insert(fill.clone()) {
                            let desc = if lvl.name != lvl.id && !lvl.name.is_empty() {
                                lvl.name.clone()
                            } else {
                                lvl.description
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("effort level")
                                    .to_string()
                            };
                            out.push(ReplSuggestion {
                                fill,
                                desc,
                                takes_arg: false,
                            });
                        }
                    }
                }
                return out;
            }

            if let Some(arg) = after_cmd.strip_prefix("replay")
                && arg.starts_with(char::is_whitespace)
            {
                let query = arg.trim_start().to_ascii_lowercase();
                for (key, desc) in [
                    (
                        "backend-switch-replay",
                        "Replay old conversation after a backend switch (on|off)",
                    ),
                    ("resume-chars", "Char budget of resume replay context"),
                    ("subagent-chars", "Char budget of subagent replay context"),
                    (
                        "budget-tokens",
                        "Approx. token budget (overrides the char settings)",
                    ),
                ] {
                    if query.is_empty() || key.starts_with(&query) || key.contains(&query) {
                        let fill = format!("{cmd} replay {key}");
                        if seen.insert(fill.clone()) {
                            out.push(ReplSuggestion {
                                fill,
                                desc: desc.to_string(),
                                takes_arg: true,
                            });
                        }
                    }
                }
                let val_query = match split_first_token(arg.trim_start()) {
                    Some((_, tail)) => tail.trim_start().to_ascii_lowercase(),
                    None => String::new(),
                };
                if !val_query.is_empty() && "default".starts_with(val_query.as_str()) {
                    let fill = format!(
                        "{cmd} replay {} default",
                        arg.split_whitespace().next().unwrap_or("")
                    );
                    if seen.insert(fill.clone()) {
                        out.push(ReplSuggestion {
                            fill,
                            desc: "Clear override (use default)".to_string(),
                            takes_arg: false,
                        });
                    }
                }
                return out;
            }

            if let Some(arg) = after_cmd
                .strip_prefix("account-strategy")
                .or_else(|| after_cmd.strip_prefix("account_strategy"))
                .filter(|s| s.starts_with(char::is_whitespace))
            {
                let prefix = arg.trim_start().to_ascii_lowercase();
                for (opt, desc) in [
                    ("failover", "Use primary account until unavailable"),
                    ("least_loaded", "Pick account with fewest active sessions"),
                    ("round_robin", "Rotate across enabled accounts"),
                    ("highest_quota", "Pick account with most remaining quota"),
                    (
                        "cache_robin",
                        "Sticky per-workspace/session, rotate on miss",
                    ),
                ] {
                    let alias_match = opt == "cache_robin"
                        && ("sticky_robin".starts_with(&prefix)
                            || "sticky-robin".starts_with(&prefix));
                    let kebab_match = opt.replace('_', "-").starts_with(&prefix);
                    if prefix.is_empty() || opt.starts_with(&prefix) || kebab_match || alias_match {
                        let fill = format!("{cmd} account-strategy {opt}");
                        if seen.insert(fill.clone()) {
                            out.push(ReplSuggestion {
                                fill,
                                desc: desc.to_string(),
                                takes_arg: false,
                            });
                        }
                    }
                }
                if !prefix.is_empty() && "default".starts_with(&prefix) {
                    let fill = format!("{cmd} account-strategy default");
                    if seen.insert(fill.clone()) {
                        out.push(ReplSuggestion {
                            fill,
                            desc: "Reset to default (cache_robin)".to_string(),
                            takes_arg: false,
                        });
                    }
                }
                return out;
            }

            let prefix = after_cmd.to_ascii_lowercase();
            for (sub, desc, takes_arg) in [
                ("show", "Show current settings & file path", false),
                ("account-strategy", "Set account selection strategy", true),
                (
                    "compact-model",
                    "Set compaction model (<backend/model|model|default>)",
                    true,
                ),
                ("compact-reasoning", "Set compaction reasoning level", true),
                (
                    "advisor-model",
                    "Set advisor model (<backend/model|model|default>)",
                    true,
                ),
                (
                    "replay",
                    "Replay budgets: <backend-switch-replay|resume-chars|subagent-chars|budget-tokens> <value>",
                    true,
                ),
                ("reset", "Reset all settings to defaults", false),
            ] {
                if prefix.is_empty() || sub.starts_with(&prefix) || sub.contains(&prefix) {
                    let fill = format!("{cmd} {sub}");
                    if seen.insert(fill.clone()) {
                        out.push(ReplSuggestion {
                            fill,
                            desc: desc.to_string(),
                            takes_arg,
                        });
                    }
                }
            }
            return out;
        }
    }

    if let Some(rest) = trimmed.strip_prefix("/subagent")
        && rest.starts_with(char::is_whitespace)
    {
        let arg = rest.trim_start();
        if !arg.chars().any(char::is_whitespace) {
            let prefix = arg.to_ascii_lowercase();
            for b in picker_backends().into_iter().chain(all_backends()) {
                if prefix.is_empty()
                    || b.id().to_ascii_lowercase().starts_with(&prefix)
                    || b.display_name().to_ascii_lowercase().contains(&prefix)
                {
                    let fill = format!("/subagent {}", b.id());
                    if seen.insert(fill.clone()) {
                        out.push(ReplSuggestion {
                            fill,
                            desc: b.display_name().to_string(),
                            takes_arg: true,
                        });
                    }
                }
            }
        }
        return out;
    }

    if let Some(rest) = trimmed.strip_prefix("/debug")
        && rest.starts_with(char::is_whitespace)
    {
        let prefix = rest.trim_start().to_ascii_lowercase();
        for (sub, desc, takes_arg) in [
            ("level", "Set capture level: level <level> [target]", true),
            ("console", "Live console threshold (warn|error|off)", true),
            ("console warn", "Print warnings and errors", false),
            ("console error", "Print errors only", false),
            ("console off", "Print no live logs", false),
            ("tail", "Show the newest records", true),
            ("grep", "Search records", true),
            ("clear", "Empty the log ring", false),
            ("export", "Write the redacted ring to a file", true),
        ] {
            if sub.starts_with(&prefix) {
                out.push(ReplSuggestion {
                    fill: format!("/debug {sub}"),
                    desc: desc.to_string(),
                    takes_arg,
                });
            }
        }
        return out;
    }

    for cmd in ["/workers", "/fleet"] {
        if let Some(rest) = trimmed.strip_prefix(cmd)
            && rest.starts_with(char::is_whitespace)
        {
            let prefix = rest.trim_start().to_ascii_lowercase();
            for (sel, desc, takes_arg) in [
                ("all", "Match all connected workers", false),
                ("tag:", "Filter workers by tag (tag:<name>)", true),
                ("os:", "Filter workers by OS (os:linux|macos|windows)", true),
                (
                    "arch:",
                    "Filter workers by arch (arch:x86_64|aarch64)",
                    true,
                ),
                (
                    "perm:",
                    "Filter workers by permission (perm:auto-all|auto-read|plan|ask)",
                    true,
                ),
            ] {
                if prefix.is_empty() || sel.starts_with(&prefix) || sel.contains(&prefix) {
                    let fill = format!("{cmd} {sel}");
                    if seen.insert(fill.clone()) {
                        out.push(ReplSuggestion {
                            fill,
                            desc: desc.to_string(),
                            takes_arg,
                        });
                    }
                }
            }
            return out;
        }
    }

    if let Some(rest) = trimmed.strip_prefix("/skills")
        && rest.starts_with(char::is_whitespace)
    {
        let after = rest.trim_start();
        if let Some(tail) = after
            .strip_prefix("read")
            .filter(|s| s.starts_with(char::is_whitespace))
        {
            let query = tail.trim_start().to_ascii_lowercase();
            for (id, desc) in ctx.skills {
                if query.is_empty()
                    || id.to_ascii_lowercase().contains(&query)
                    || desc.to_ascii_lowercase().contains(&query)
                {
                    let fill = format!("/skills read {id}");
                    if seen.insert(fill.clone()) {
                        out.push(ReplSuggestion {
                            fill,
                            desc: desc.clone(),
                            takes_arg: false,
                        });
                    }
                }
            }
            return out;
        }
        let prefix = after.to_ascii_lowercase();
        if prefix.is_empty() || "read".starts_with(&prefix) {
            out.push(ReplSuggestion {
                fill: "/skills read".to_string(),
                desc: "Display a skill's SKILL.md body".to_string(),
                takes_arg: true,
            });
        }
        return out;
    }

    out
}
