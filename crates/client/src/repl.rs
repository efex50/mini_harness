use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use futures_util::StreamExt;
use harness_diag::{Diag, LogLevel, LogRecord};
use tokio::sync::{broadcast, mpsc};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::acp::AcpSession;
use crate::acp::callbacks::{HarnessEvent, PendingPermission, PermissionDecision};
use crate::acp::types::{ModelInfo, PermissionOption, SessionModels};
use crate::admin_http::AdminHttpClient;
use crate::backends::{
    all_backends, catalog_models_for, find_backend, merge_models, picker_backends,
};
use crate::config::{BackendPreset, PermissionMode};
use crate::debug_cmd::{
    ConsoleLine, ConsoleLogFilter, ConsoleThreshold, DebugCommand, console_line,
};
use crate::escalation::ESCALATION_KIND;
use crate::fleet::ctl::{
    FleetClientTarget, FleetListSnapshot, fetch_fleet_list, resolve_fleet_client_target,
};
use crate::history::{HistoryEntry, SessionSummary};
use crate::session::{
    CompactResult, SessionSwitcher, backends_equivalent, cache_change_notice,
    compact_active_session, compact_reasoning_levels, parse_backend_switch_args,
    reasoning_levels_for_session, resolve_model_target_by_name, resolve_session_target,
    setting_value_changed, try_native_compact,
};
use crate::settings::{
    DEFAULT_COMPACT_TIMEOUT_SECS, HarnessSettings, default_settings_path,
    format_advisor_model_setting, format_compact_model_setting, load_repl_history, load_settings,
    parse_model_spec, save_repl_history,
};
use crate::tls::TlsClientOptions;
use crate::tools::WorkspaceGuard;
use crate::tools::ls::{LsArgs, run_ls};
use crate::tools::read::{ReadArgs, run_read};
use crate::tools::shell::{ShellArgs, run_shell};
use crate::tools::subagent::{SubagentArgs, run_subagent};
use crate::tools::subagent_broker::with_escalation_context;

pub use crate::session::OutputFilter;

pub(crate) const THINKING_EMOJIS: &[&str] = &["🤔 💭", "🧠 ✨", "💡 ⚡", "🔮 💭", "✨ 🧠", "⚡ 💡"];

const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(2);
const REPL_HISTORY_LIMIT: usize = 1000;
const SUBAGENT_USAGE: &str = "Usage: /subagent <backend|role[/backend]> [--model <id>|--model=<id>] <prompt...> (roles: coder, designer, fast, advisor, research, custom)";

mod args;
mod commands;
mod display;
mod input;
mod line_editor;
mod local_cmds;
mod model_cmd;
mod suggestions;
mod turn;

use args::*;
use commands::*;
use display::*;
use input::*;
use line_editor::*;
use local_cmds::*;
use model_cmd::*;
use suggestions::*;
use turn::*;

pub use args::{
    admin_client_from_env, parse_permission_choice, parse_subagent_args, run_provision_command,
};

enum PermissionOutcome {
    Resolved,
    Eof,
    Cancelled,
}

enum TurnOutcome {
    Done(String),
    Eof,
}

/// Runs the interactive REPL with itself as the root decider of subagent escalations.
pub async fn run_repl(
    initial_session: Option<AcpSession>,
    switcher: SessionSwitcher,
    guard: WorkspaceGuard,
    events: mpsc::UnboundedReceiver<HarnessEvent>,
    backend_label: String,
    remote_addr: Option<String>,
    show_thoughts: bool,
) -> anyhow::Result<()> {
    let context = crate::escalation::local_escalation_context(switcher.events_tx.clone());
    let broker = crate::tools::subagent_broker::broker();
    // Also answers nested harness processes the broker cannot attribute to a task.
    broker.set_root_context(Some(context.clone()));
    let result = with_escalation_context(
        Some(context),
        Box::pin(run_repl_loop(
            initial_session,
            switcher,
            guard,
            events,
            backend_label,
            remote_addr,
            show_thoughts,
        )),
    )
    .await;
    broker.set_root_context(None);
    result
}

async fn run_repl_loop(
    initial_session: Option<AcpSession>,
    switcher: SessionSwitcher,
    guard: WorkspaceGuard,
    mut events: mpsc::UnboundedReceiver<HarnessEvent>,
    mut backend_label: String,
    remote_addr: Option<String>,
    mut show_thoughts: bool,
) -> anyhow::Result<()> {
    let out_pal = Palette::for_stdout();
    let err_pal = Palette::for_stderr();
    let mut events_open = true;
    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let diag = crate::diag::global_diag();
    if let Some(d) = diag.as_ref().filter(|_| is_tty) {
        install_repl_panic_hook(d);
    }
    let mut printer = ConsoleLogPrinter::new(diag, is_tty, err_pal);

    let mut session = if let Some(sess) = initial_session {
        if remote_addr.is_some() || sess.backend_preset() != BackendPreset::Custom {
            backend_label = sess.backend().to_string();
        }
        print_banner(
            &sess,
            &guard,
            &backend_label,
            remote_addr.as_deref(),
            out_pal,
        )
        .await;
        print_resumed_context(&sess, out_pal);
        sess
    } else {
        print_connecting_banner(&guard, &backend_label, remote_addr.as_deref(), out_pal);

        let connect_start = tokio::time::Instant::now();
        let mut emoji_idx = 0usize;
        let mut tick = tokio::time::interval(Duration::from_millis(150));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut connect_state = StreamState::default();

        let connect_fut = switcher.connect_initial(&guard);
        tokio::pin!(connect_fut);

        let result: Option<anyhow::Result<AcpSession>> = loop {
            tokio::select! {
                res = &mut connect_fut => break Some(res),
                maybe_ev = events.recv(), if events_open => {
                    match maybe_ev {
                        Some(ev) => {
                            render_non_permission_event(
                                ev,
                                show_thoughts,
                                &mut connect_state,
                                err_pal,
                            );
                        }
                        None => {
                            events_open = false;
                        }
                    }
                }
                _ = tick.tick() => {
                    if io::stderr().is_terminal() {
                        let emoji = THINKING_EMOJIS[emoji_idx % THINKING_EMOJIS.len()];
                        emoji_idx = emoji_idx.wrapping_add(1);
                        let elapsed = connect_start.elapsed().as_secs_f32();
                        eprint!(
                            "\r\x1b[2K{}{} Connecting to {backend_label}... ({elapsed:.1}s){}",
                            err_pal.cyan(),
                            emoji,
                            err_pal.reset()
                        );
                        let _ = io::stderr().flush();
                        connect_state.status_shown = true;
                    }
                }
                sig = tokio::signal::ctrl_c() => {
                    if sig.is_ok() {
                        break None;
                    }
                }
            }
        };

        connect_state.flush(err_pal);

        let Some(connect_res) = result else {
            eprintln!("{}[connection cancelled]{}", err_pal.dim(), err_pal.reset());
            return Ok(());
        };

        let sess = connect_res.inspect_err(|err| {
            tracing::error!(target: "mh::repl", "connect to {backend_label} failed: {err:#}");
        })?;
        if remote_addr.is_some() || sess.backend_preset() != BackendPreset::Custom {
            backend_label = sess.backend().to_string();
        }
        tracing::info!(
            target: "mh::repl",
            backend = %backend_label,
            elapsed_ms = connect_start.elapsed().as_millis() as u64,
            "connected"
        );
        print_connected_summary(&sess, out_pal).await;
        print_resumed_context(&sess, out_pal);
        sess
    };

    let mut stdin_rx = if is_tty {
        None
    } else {
        Some(spawn_stdin_reader())
    };
    let mut editor = LineEditor::new();
    if is_tty {
        editor.history = load_repl_history(REPL_HISTORY_LIMIT);
    }

    let mut idle_state = StreamState::default();
    let mut session_turns: Vec<(String, String)> = Vec::new();

    loop {
        let raw_line = if let Some(rx) = stdin_rx.as_mut() {
            print_prompt(&session, &backend_label, out_pal).await;

            let line = loop {
                tokio::select! {
                    maybe_line = rx.recv() => {
                        match maybe_line {
                            Some(Some(line)) => break Some(line),
                            Some(None) | None => break None,
                        }
                    }
                    maybe_ev = events.recv(), if events_open => {
                        match maybe_ev {
                            Some(HarnessEvent::PermissionPrompt(pending)) => {
                                println!();
                                match handle_permission_prompt(pending, Some(rx), out_pal, err_pal).await {
                                    PermissionOutcome::Resolved => {
                                        print_prompt(&session, &backend_label, out_pal).await;
                                    }
                                    PermissionOutcome::Cancelled => {
                                        let _ = session.cancel().await;
                                        print_prompt(&session, &backend_label, out_pal).await;
                                    }
                                    PermissionOutcome::Eof => break None,
                                }
                            }
                            Some(ev) => {
                                if !idle_state.in_agent_line && !idle_state.in_thought {
                                    println!();
                                }
                                render_non_permission_event(ev, show_thoughts, &mut idle_state, err_pal);
                                idle_state.flush(err_pal);
                                print_prompt(&session, &backend_label, out_pal).await;
                            }
                            None => {
                                events_open = false;
                            }
                        }
                    }
                    sig = tokio::signal::ctrl_c() => {
                        if sig.is_ok() {
                            println!();
                            println!(
                                "{}Use /exit, /quit, or Ctrl+D to exit.{}",
                                out_pal.dim(),
                                out_pal.reset()
                            );
                            print_prompt(&session, &backend_label, out_pal).await;
                        }
                    }
                }
            };

            let Some(raw_line) = line else {
                println!();
                break;
            };
            raw_line
        } else {
            match read_interactive_line(
                &mut editor,
                &mut session,
                &backend_label,
                &mut events,
                &mut events_open,
                &mut idle_state,
                show_thoughts,
                &mut printer,
                out_pal,
                err_pal,
            )
            .await?
            {
                ReadLineOutcome::Line(line) => line,
                ReadLineOutcome::Eof => {
                    println!();
                    break;
                }
            }
        };

        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(shell_cmd) = trimmed.strip_prefix('!') {
            run_local_shell(&guard, shell_cmd.trim(), out_pal, err_pal).await;
            continue;
        }

        if trimmed.starts_with('/') {
            match handle_slash_command(
                trimmed,
                &mut session,
                &switcher,
                &guard,
                &mut backend_label,
                remote_addr.as_deref(),
                &mut show_thoughts,
                &mut session_turns,
                &mut printer,
                &mut events,
                stdin_rx.as_mut(),
                out_pal,
                err_pal,
            )
            .await
            {
                SlashAction::Continue => continue,
                SlashAction::Exit => break,
            }
        }

        match run_agent_turn(
            &session,
            trimmed,
            &mut events,
            &mut events_open,
            stdin_rx.as_mut(),
            show_thoughts,
            out_pal,
            err_pal,
        )
        .await
        {
            TurnOutcome::Done(assistant_reply) => {
                session_turns.push(("user".to_string(), trimmed.to_string()));
                if !assistant_reply.trim().is_empty() {
                    session_turns.push(("assistant".to_string(), assistant_reply));
                }
            }
            TurnOutcome::Eof => {
                println!();
                break;
            }
        }
    }

    println!("{}Closing session...{}", out_pal.dim(), out_pal.reset());
    session.shutdown().await;
    Ok(())
}

enum SlashAction {
    Continue,
    Exit,
}

#[cfg(test)]
mod tests;
