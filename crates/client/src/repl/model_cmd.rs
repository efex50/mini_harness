use super::*;
use crate::backends::preset_id;

pub(super) fn grouped_model_entries(
    current_preset: BackendPreset,
    live_models: &[ModelInfo],
) -> Vec<(BackendPreset, String, Vec<ModelInfo>)> {
    picker_backends()
        .into_iter()
        .map(|provider| {
            let preset = provider.preset();
            let title = if preset == BackendPreset::Agy {
                format!("{} / {}", provider.id(), preset_id(BackendPreset::Gemini))
            } else {
                provider.id().to_string()
            };
            let models = if backends_equivalent(preset, current_preset) {
                merge_models(live_models.to_vec(), preset)
            } else {
                catalog_models_for(preset)
            };
            (preset, title, models)
        })
        .collect()
}

pub(super) async fn handle_backend_command(
    session: &mut AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    backend_label: &mut String,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    if rest.is_empty() {
        let cur = session.backend_preset();
        println!("{}Available backends:{}", out_pal.bold(), out_pal.reset());
        for provider in picker_backends() {
            let is_active = backends_equivalent(provider.preset(), cur);
            let marker = if is_active {
                format!(" {}*{}", out_pal.green(), out_pal.reset())
            } else {
                String::new()
            };
            println!(
                "  {:<16} {}{}{}{}",
                provider.id(),
                out_pal.dim(),
                provider.display_name(),
                out_pal.reset(),
                marker
            );
        }
        println!(
            "{}Hint: /backend <name> [--model <id>]{}",
            out_pal.dim(),
            out_pal.reset()
        );
        return;
    }

    match parse_backend_switch_args(rest) {
        Ok((target_preset, model)) => {
            switch_repl_backend(
                session,
                switcher,
                guard,
                backend_label,
                target_preset,
                model,
                None,
                out_pal,
                err_pal,
            )
            .await;
        }
        Err(err) => {
            eprintln!("{}✗ [backend] {err}{}", err_pal.red(), err_pal.reset());
        }
    }
}

pub(super) async fn handle_model_command(
    session: &mut AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    backend_label: &mut String,
    rest: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let current_preset = session.backend_preset();
    let (current_model, live_models, live_reasoning, has_config_options) = {
        let models_lock = session.models();
        let models = models_lock.read().await;
        (
            models.current_model.clone(),
            models.available.clone(),
            models.available_reasoning.clone(),
            models.has_config_options,
        )
    };
    let groups = grouped_model_entries(current_preset, &live_models);

    if rest.is_empty() {
        let (current_reasoning, available_reasoning, has_config_options) = {
            let models_lock = session.models();
            let models = models_lock.read().await;
            (
                models.current_reasoning.clone(),
                models.available_reasoning.clone(),
                models.has_config_options,
            )
        };
        let shown_current = current_model
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        println!(
            "{}Current backend/model:{} {} / {}",
            out_pal.bold(),
            out_pal.reset(),
            backend_label,
            shown_current
        );
        let shown_reasoning = current_reasoning
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("none (default)");
        println!(
            "{}Current reasoning level:{} {}",
            out_pal.bold(),
            out_pal.reset(),
            shown_reasoning
        );
        let levels = reasoning_levels_for_session(
            current_preset,
            current_model.as_deref(),
            &available_reasoning,
            has_config_options,
        );
        if levels.is_empty() {
            println!(
                "{}This model does not expose configurable reasoning levels.{}",
                out_pal.dim(),
                out_pal.reset()
            );
        } else {
            if available_reasoning.is_empty() {
                println!(
                    "{}Available reasoning levels (backend catalog):{}",
                    out_pal.bold(),
                    out_pal.reset()
                );
            } else {
                println!(
                    "{}Available reasoning levels:{}",
                    out_pal.bold(),
                    out_pal.reset()
                );
            }
            for lvl in levels {
                let is_active = current_reasoning.as_deref() == Some(lvl.id.as_str());
                let marker = if is_active {
                    format!(" {}*{}", out_pal.green(), out_pal.reset())
                } else {
                    String::new()
                };
                let detail = if lvl.name != lvl.id && !lvl.name.is_empty() {
                    format!(" — {}", lvl.name)
                } else if let Some(d) = lvl.description.as_deref().filter(|d| !d.is_empty()) {
                    format!(" {}({d}){}", out_pal.dim(), out_pal.reset())
                } else {
                    String::new()
                };
                println!("  {}{}{}", lvl.id, detail, marker);
            }
        }
        let mut num = 1usize;
        for (preset, title, models) in &groups {
            let is_cur_backend = backends_equivalent(*preset, current_preset);
            let b_marker = if is_cur_backend {
                format!(" {}*{}", out_pal.green(), out_pal.reset())
            } else {
                String::new()
            };
            println!("{}[{title}]{}{b_marker}", out_pal.bold(), out_pal.reset());
            for m in models {
                let is_active = is_cur_backend && current_model.as_deref() == Some(m.id.as_str());
                let marker = if is_active {
                    format!(" {}*{}", out_pal.green(), out_pal.reset())
                } else {
                    String::new()
                };
                match m.description.as_deref().filter(|d| !d.is_empty()) {
                    Some(desc) => println!(
                        "  {:>2}) {} — {} {}({}){}{}",
                        num,
                        m.id,
                        m.name,
                        out_pal.dim(),
                        desc,
                        out_pal.reset(),
                        marker
                    ),
                    None => println!("  {:>2}) {} — {}{}", num, m.id, m.name, marker),
                }
                num += 1;
            }
        }
        println!(
            "{}Hint: /model <number|id|backend/model> [reasoning]  or  /backend <name>{}",
            out_pal.dim(),
            out_pal.reset()
        );
        return;
    }

    // `/model <target> [reasoning]` — model and reasoning chosen together.
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() > 2 {
        println!(
            "{}Usage: /model <number|id|backend/model> [reasoning]{}",
            out_pal.yellow(),
            out_pal.reset()
        );
        return;
    }
    let (model_arg, reasoning_arg) = (tokens[0], tokens.get(1).copied());

    let resolved: Result<(Option<BackendPreset>, String), String> =
        if let Ok(idx) = model_arg.parse::<usize>() {
            let mut target = None;
            let mut cur = 1usize;
            'outer: for (preset, _, models) in &groups {
                for m in models {
                    if cur == idx {
                        let backend_opt =
                            (!backends_equivalent(*preset, current_preset)).then_some(*preset);
                        target = Some((backend_opt, m.id.clone()));
                        break 'outer;
                    }
                    cur += 1;
                }
            }
            target.ok_or_else(|| format!("invalid model number `{idx}` (1..={})", cur - 1))
        } else {
            resolve_model_target_by_name(model_arg, current_preset, &live_models)
        };

    let target_preset = match &resolved {
        Ok((Some(preset), _)) => Some(*preset),
        Ok((None, _)) => Some(current_preset),
        Err(_) => None,
    };
    // Validate the reasoning argument only after the model resolved (an invalid model
    // should surface its own error, not a misleading reasoning error), and check it
    // against the live level list when we stay on the current backend.
    if resolved.is_ok()
        && let Some(reasoning) = reasoning_arg
    {
        let stays_on_current = matches!(&resolved, Ok((None, _)));
        let (live_levels, live_has_cfg) = if stays_on_current {
            (live_reasoning.clone(), has_config_options)
        } else {
            (Vec::new(), false)
        };
        if let Some(err) = validate_reasoning_level(
            target_preset.unwrap_or(current_preset),
            resolved.as_ref().ok().map(|(_, m)| m.as_str()),
            reasoning,
            &live_levels,
            live_has_cfg,
        ) {
            eprintln!("{}✗ [model] {err}{}", err_pal.red(), err_pal.reset());
            return;
        }
    }

    match resolved {
        Ok((Some(target_backend), model_id)) => {
            switch_repl_backend(
                session,
                switcher,
                guard,
                backend_label,
                target_backend,
                Some(model_id),
                reasoning_arg,
                out_pal,
                err_pal,
            )
            .await;
        }
        Ok((None, model_id)) => {
            set_repl_model(session, &model_id, out_pal, err_pal).await;
            if let Some(reasoning) = reasoning_arg {
                apply_repl_reasoning(session, reasoning, out_pal, err_pal).await;
            }
        }
        Err(err) => {
            eprintln!("{}✗ [model] {err}{}", err_pal.red(), err_pal.reset());
        }
    }
}

/// Validates an optional reasoning argument against the target backend's catalog levels.
/// `live_available`/`live_has_config_options` carry the session's live level list when the
/// target is the current backend (backend-advertised levels not in the static catalog are
/// then accepted). Returns an error message, or `None` when the level is acceptable (or
/// unknown to us, in which case the backend validates it).
pub(super) fn validate_reasoning_level(
    target_preset: BackendPreset,
    target_model: Option<&str>,
    reasoning: &str,
    live_available: &[ModelInfo],
    live_has_config_options: bool,
) -> Option<String> {
    let levels = reasoning_levels_for_session(
        target_preset,
        target_model,
        live_available,
        live_has_config_options,
    );
    if levels.is_empty() {
        return None; // backend will validate
    }
    let matched = levels
        .iter()
        .any(|l| l.id.eq_ignore_ascii_case(reasoning.trim()));
    if matched {
        None
    } else {
        Some(format!(
            "unknown reasoning level `{}` for {} (available: {})",
            reasoning.trim(),
            target_model.unwrap_or("the target model"),
            levels
                .iter()
                .map(|l| l.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

pub(super) async fn apply_repl_reasoning(
    session: &AcpSession,
    reasoning: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    match session.set_reasoning(reasoning).await {
        Ok(resolved) => {
            let shown = if resolved.is_empty() {
                reasoning.to_string()
            } else {
                resolved
            };
            println!(
                "{}[reasoning] set to {}{}",
                out_pal.green(),
                shown,
                out_pal.reset()
            );
        }
        Err(err) => {
            eprintln!(
                "{}✗ [reasoning] failed: {err:#}{}",
                err_pal.red(),
                err_pal.reset()
            );
        }
    }
}

pub(super) async fn set_repl_model(
    session: &AcpSession,
    target_id: &str,
    out_pal: Palette,
    err_pal: Palette,
) {
    let cur_model = {
        let models_lock = session.models();
        let guard = models_lock.read().await;
        guard.current_model.clone()
    };
    let model_changed = setting_value_changed(cur_model.as_deref(), target_id);
    let has_turns = session.has_prior_turns();
    match session.set_model(target_id).await {
        Ok(active) => {
            let shown = if active.is_empty() {
                target_id.to_string()
            } else {
                active
            };
            tracing::info!(target: "mh::repl", model = %shown, "model switched");
            println!(
                "{}Model switched to {}{}",
                out_pal.green(),
                shown,
                out_pal.reset()
            );
            if let Some(notice) = cache_change_notice(has_turns, model_changed, false) {
                println!(
                    "{}{}{}{}",
                    out_pal.dim(),
                    out_pal.yellow(),
                    notice,
                    out_pal.reset()
                );
            }
        }
        Err(err) => {
            tracing::error!(target: "mh::repl", model = %target_id, "model switch failed: {err:#}");
            eprintln!("{}✗ [model] {err:#}{}", err_pal.red(), err_pal.reset());
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn switch_repl_backend(
    session: &mut AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    backend_label: &mut String,
    target_backend: BackendPreset,
    model: Option<String>,
    reasoning: Option<&str>,
    out_pal: Palette,
    err_pal: Palette,
) {
    if target_backend == BackendPreset::Custom {
        eprintln!(
            "{}✗ [backend] cannot switch to custom backend interactively{}",
            err_pal.red(),
            err_pal.reset()
        );
        return;
    }
    let new_label = find_backend(&target_backend.to_string())
        .map(|b| b.id().to_string())
        .unwrap_or_else(|| target_backend.to_string());
    let perm = *session.permission_mode().read().await;
    // D1: optionally replay the old session's history into the new session so the
    // conversation context survives the backend switch.
    let replay_context = crate::session::backend_switch_replay_context(session);
    let model_note = model
        .as_deref()
        .map(|m| format!(" (model: {m})"))
        .unwrap_or_default();
    println!(
        "{}● [backend] switching to {new_label}{model_note}...{}",
        out_pal.cyan(),
        out_pal.reset()
    );
    match switcher
        .connect_backend_with_reasoning(
            guard,
            target_backend,
            model,
            reasoning.map(str::to_string),
            perm,
        )
        .await
    {
        Ok(new_session) => {
            tracing::info!(target: "mh::repl", backend = %new_label, "backend switched");
            let mut old = std::mem::replace(session, new_session);
            old.shutdown().await;
            *backend_label = new_label;
            if let Some(ctx) = replay_context {
                session.set_pending_replay_context(ctx).await;
                session.record_system_note(REPLAYED_AFTER_SWITCH_NOTE).await;
                println!(
                    "{}{}{}{}",
                    out_pal.dim(),
                    out_pal.yellow(),
                    REPLAYED_AFTER_SWITCH_HINT,
                    out_pal.reset()
                );
            }
            let active_model = current_model_label(session).await;
            println!(
                "{}✓ [backend] switched to {} (model: {}){}",
                out_pal.green(),
                backend_label,
                active_model,
                out_pal.reset()
            );
        }
        Err(err) => {
            tracing::error!(target: "mh::repl", backend = %new_label, "backend switch failed: {err:#}");
            eprintln!(
                "{}✗ [backend] switch failed: {err:#}{}",
                err_pal.red(),
                err_pal.reset()
            );
        }
    }
}

pub(super) const REPLAYED_AFTER_SWITCH_NOTE: &str =
    "[Conversation context replayed after backend switch]";
pub(super) const REPLAYED_AFTER_SWITCH_HINT: &str = "Note: previous conversation replayed as context (disable: /settings replay backend-switch-replay off)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_groups_keep_display_labels_and_order() {
        let groups = grouped_model_entries(BackendPreset::Gemini, &[]);
        let labels: Vec<_> = groups.iter().map(|(_, label, _)| label.as_str()).collect();
        assert_eq!(labels, ["agy / gemini", "claude", "codex"]);
    }
}
