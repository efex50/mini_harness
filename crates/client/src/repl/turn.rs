use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_agent_turn(
    session: &AcpSession,
    prompt: &str,
    events: &mut mpsc::UnboundedReceiver<HarnessEvent>,
    events_open: &mut bool,
    mut stdin_rx: Option<&mut mpsc::UnboundedReceiver<Option<String>>>,
    show_thoughts: bool,
    out_pal: Palette,
    err_pal: Palette,
) -> TurnOutcome {
    let mut state = StreamState::default();
    let mut cancelled = false;
    let mut eof = false;
    let turn_start = tokio::time::Instant::now();
    let mut emoji_idx = 0usize;
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    tracing::debug!(target: "mh::repl", prompt_bytes = prompt.len(), "turn started");
    let prompt_fut = session.prompt(prompt);
    tokio::pin!(prompt_fut);

    let settle_sleep = tokio::time::sleep(CANCEL_SETTLE_TIMEOUT);
    tokio::pin!(settle_sleep);

    let mut assistant_text = String::new();
    let prompt_result: Option<anyhow::Result<String>> = loop {
        tokio::select! {
            res = &mut prompt_fut => {
                break Some(res);
            }
            maybe_ev = events.recv(), if *events_open => {
                match maybe_ev {
                    Some(HarnessEvent::PermissionPrompt(pending)) => {
                        state.flush(err_pal);
                        match handle_permission_prompt(pending, stdin_rx.as_deref_mut(), out_pal, err_pal).await {
                            PermissionOutcome::Resolved => {}
                            PermissionOutcome::Cancelled => {
                                if !cancelled {
                                    cancelled = true;
                                    let _ = session.cancel().await;
                                    settle_sleep
                                        .as_mut()
                                        .reset(tokio::time::Instant::now() + CANCEL_SETTLE_TIMEOUT);
                                }
                            }
                            PermissionOutcome::Eof => {
                                eof = true;
                                if !cancelled {
                                    cancelled = true;
                                    let _ = session.cancel().await;
                                    settle_sleep
                                        .as_mut()
                                        .reset(tokio::time::Instant::now() + CANCEL_SETTLE_TIMEOUT);
                                }
                            }
                        }
                    }
                    Some(ev) => {
                        if let HarnessEvent::AgentChunk(ref chunk) = ev {
                            assistant_text.push_str(chunk);
                        }
                        render_non_permission_event(ev, show_thoughts, &mut state, err_pal);
                    }
                    None => {
                        *events_open = false;
                    }
                }
            }
            _ = tick.tick(), if !cancelled => {
                if !state.in_agent_line && !state.in_thought && io::stderr().is_terminal() {
                    let emoji = THINKING_EMOJIS[emoji_idx % THINKING_EMOJIS.len()];
                    emoji_idx = emoji_idx.wrapping_add(1);
                    let elapsed = turn_start.elapsed().as_secs_f32();
                    eprint!(
                        "\r\x1b[2K{}{} Thinking... ({elapsed:.1}s){}",
                        err_pal.cyan(),
                        emoji,
                        err_pal.reset()
                    );
                    let _ = io::stderr().flush();
                    state.status_shown = true;
                }
            }
            sig = tokio::signal::ctrl_c(), if !cancelled => {
                if sig.is_ok() {
                    cancelled = true;
                    state.flush(err_pal);
                    let _ = session.cancel().await;
                    eprintln!("{}[cancelled]{}", err_pal.dim(), err_pal.reset());
                    settle_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + CANCEL_SETTLE_TIMEOUT);
                }
            }
            _ = &mut settle_sleep, if cancelled => {
                break None;
            }
        }
    };

    while let Ok(ev) = events.try_recv() {
        match ev {
            // A background subagent may ask just as the turn ends; it still gets an answer.
            HarnessEvent::PermissionPrompt(pending)
                if !cancelled && pending.kind.as_deref() == Some(ESCALATION_KIND) =>
            {
                state.flush(err_pal);
                handle_permission_prompt(pending, stdin_rx.as_deref_mut(), out_pal, err_pal).await;
            }
            HarnessEvent::PermissionPrompt(pending) => {
                let _ = pending.reply.send(PermissionDecision::Reject);
            }
            other => {
                if let HarnessEvent::AgentChunk(ref chunk) = other {
                    assistant_text.push_str(chunk);
                }
                render_non_permission_event(other, show_thoughts, &mut state, err_pal);
            }
        }
    }
    state.flush(err_pal);

    if let Some(res) = prompt_result {
        match res {
            Ok(stop_reason) => {
                if !cancelled
                    && !stop_reason.is_empty()
                    && stop_reason != "end_turn"
                    && stop_reason != "stop"
                {
                    eprintln!("{}[stop: {stop_reason}]{}", err_pal.dim(), err_pal.reset());
                }
            }
            Err(err) => {
                if !cancelled {
                    tracing::error!(target: "mh::repl", "turn failed: {err:#}");
                    eprintln!("{}✗ [error] {err:#}{}", err_pal.red(), err_pal.reset());
                }
            }
        }
    }

    if eof {
        TurnOutcome::Eof
    } else {
        TurnOutcome::Done(assistant_text)
    }
}

pub(super) fn render_non_permission_event(
    ev: HarnessEvent,
    show_thoughts: bool,
    state: &mut StreamState,
    err_pal: Palette,
) {
    match ev {
        HarnessEvent::AgentChunk(chunk) => {
            if chunk.is_empty() {
                return;
            }
            state.clear_status();
            if state.in_thought {
                eprintln!("{}", err_pal.reset());
                state.in_thought = false;
            }
            print!("{chunk}");
            let _ = io::stdout().flush();
            state.in_agent_line = !chunk.ends_with('\n');
        }
        HarnessEvent::ThoughtChunk(chunk) => {
            if !show_thoughts || chunk.is_empty() {
                return;
            }
            state.clear_status();
            if state.in_agent_line {
                println!();
                let _ = io::stdout().flush();
                state.in_agent_line = false;
            }
            if !state.in_thought {
                eprint!("{}[thought] ", err_pal.dim());
                state.in_thought = true;
            }
            eprint!("{chunk}");
            let _ = io::stderr().flush();
        }
        HarnessEvent::ToolCall { title, status, .. } => {
            state.flush(err_pal);
            eprintln!(
                "{}● [tool]{} {} {}({}){}",
                err_pal.cyan(),
                err_pal.reset(),
                title,
                err_pal.dim(),
                status,
                err_pal.reset()
            );
        }
        HarnessEvent::ToolUpdate {
            title,
            status,
            output,
            ..
        } => {
            let status_str = status.as_deref().unwrap_or("");
            if matches!(status_str, "completed" | "failed" | "error" | "cancelled") {
                state.flush(err_pal);
                let title_str = title.as_deref().unwrap_or("tool");
                let status_color = match status_str {
                    "completed" => err_pal.green(),
                    "failed" | "error" => err_pal.red(),
                    _ => err_pal.yellow(),
                };
                eprintln!(
                    "{}● [tool]{} {} {}({}){}",
                    err_pal.cyan(),
                    err_pal.reset(),
                    title_str,
                    status_color,
                    status_str,
                    err_pal.reset()
                );
                if matches!(status_str, "failed" | "error")
                    && let Some(out) = output.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    let snippet: String =
                        out.lines().next().unwrap_or("").chars().take(160).collect();
                    if !snippet.is_empty() {
                        eprintln!("  {}{snippet}{}", err_pal.dim(), err_pal.reset());
                    }
                }
            }
        }
        HarnessEvent::BlockedBuiltinTool { title } => {
            state.flush(err_pal);
            eprintln!(
                "{}⊘ [blocked built-in]{} {title}",
                err_pal.yellow(),
                err_pal.reset()
            );
        }
        HarnessEvent::HarnessToolExecuted {
            name,
            summary,
            is_error,
        } => {
            state.flush(err_pal);
            if is_error {
                eprintln!(
                    "{}✗ [harness:{name}]{} {summary}",
                    err_pal.red(),
                    err_pal.reset()
                );
            } else {
                eprintln!(
                    "{}✓ [harness:{name}]{} {summary}",
                    err_pal.green(),
                    err_pal.reset()
                );
            }
        }
        HarnessEvent::Status(status) => {
            state.flush(err_pal);
            eprintln!("{}ℹ {status}{}", err_pal.dim(), err_pal.reset());
        }
        HarnessEvent::Error(err) => {
            state.flush(err_pal);
            eprintln!("{}✗ [error]{} {err}", err_pal.red(), err_pal.reset());
        }
        HarnessEvent::PermissionPrompt(_) => {}
    }
}

pub(super) async fn handle_permission_prompt(
    pending: PendingPermission,
    stdin_rx: Option<&mut mpsc::UnboundedReceiver<Option<String>>>,
    out_pal: Palette,
    err_pal: Palette,
) -> PermissionOutcome {
    let PendingPermission {
        title,
        kind,
        summary,
        options,
        reply,
        ..
    } = pending;

    let kind_suffix = kind
        .as_deref()
        .filter(|k| !k.is_empty())
        .map(|k| format!(" ({k})"))
        .unwrap_or_default();

    println!(
        "{}┌─ Permission Required:{} {}{kind_suffix}",
        out_pal.yellow(),
        out_pal.reset(),
        title
    );
    if !summary.trim().is_empty() {
        for line in summary.lines() {
            println!(
                "{}│{}  {}{line}{}",
                out_pal.yellow(),
                out_pal.reset(),
                out_pal.dim(),
                out_pal.reset()
            );
        }
    }
    for (idx, opt) in options.iter().enumerate() {
        println!(
            "{}│{}  {}[{}]{} {}",
            out_pal.yellow(),
            out_pal.reset(),
            out_pal.cyan(),
            idx + 1,
            out_pal.reset(),
            opt.name
        );
    }
    let hint = choice_hint(&options);
    print!(
        "{}└─ Select [{hint}]:{} ",
        out_pal.yellow(),
        out_pal.reset()
    );
    let _ = io::stdout().flush();

    if let Some(rx) = stdin_rx {
        loop {
            tokio::select! {
                maybe_line = rx.recv() => {
                    match maybe_line {
                        Some(Some(line)) => {
                            if let Some(decision) = parse_permission_choice(&line, &options) {
                                let _ = reply.send(decision);
                                return PermissionOutcome::Resolved;
                            }
                            print!(
                                "{}Invalid choice. Select [{hint}]:{} ",
                                out_pal.yellow(),
                                out_pal.reset()
                            );
                            let _ = io::stdout().flush();
                        }
                        Some(None) | None => {
                            let _ = reply.send(PermissionDecision::Reject);
                            return PermissionOutcome::Eof;
                        }
                    }
                }
                sig = tokio::signal::ctrl_c() => {
                    if sig.is_ok() {
                        let _ = reply.send(PermissionDecision::Reject);
                        eprintln!("\n{}[cancelled]{}", err_pal.dim(), err_pal.reset());
                        return PermissionOutcome::Cancelled;
                    }
                }
            }
        }
    }

    let raw_guard = RawModeGuard::enter().ok();
    let mut ev_stream = EventStream::new();
    let mut choice_buf = String::new();

    loop {
        match ev_stream.next().await {
            Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('c') if ctrl => {
                        drop(ev_stream);
                        drop(raw_guard);
                        let _ = reply.send(PermissionDecision::Reject);
                        eprintln!("\n{}[cancelled]{}", err_pal.dim(), err_pal.reset());
                        return PermissionOutcome::Cancelled;
                    }
                    KeyCode::Esc => {
                        drop(ev_stream);
                        drop(raw_guard);
                        let _ = reply.send(PermissionDecision::Reject);
                        eprintln!("\n{}[cancelled]{}", err_pal.dim(), err_pal.reset());
                        return PermissionOutcome::Cancelled;
                    }
                    KeyCode::Char('d') if ctrl && choice_buf.is_empty() => {
                        drop(ev_stream);
                        drop(raw_guard);
                        let _ = reply.send(PermissionDecision::Reject);
                        println!();
                        return PermissionOutcome::Eof;
                    }
                    KeyCode::Backspace if choice_buf.pop().is_some() => {
                        print!("\x08 \x08");
                        let _ = io::stdout().flush();
                    }
                    KeyCode::Enter => {
                        if let Some(decision) = parse_permission_choice(&choice_buf, &options) {
                            drop(ev_stream);
                            drop(raw_guard);
                            println!();
                            let _ = reply.send(decision);
                            return PermissionOutcome::Resolved;
                        }
                        choice_buf.clear();
                        print!(
                            "\r\n{}Invalid choice. Select [{hint}]:{} ",
                            out_pal.yellow(),
                            out_pal.reset()
                        );
                        let _ = io::stdout().flush();
                    }
                    KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                        let single_key_candidate = choice_buf.is_empty()
                            && (matches!(c, 'y' | 'Y' | 'a' | 'A' | 'n' | 'N')
                                || (c.is_ascii_digit() && c != '0' && options.len() <= 9));
                        if single_key_candidate {
                            let s = c.to_string();
                            if let Some(decision) = parse_permission_choice(&s, &options) {
                                print!("{c}");
                                let _ = io::stdout().flush();
                                drop(ev_stream);
                                drop(raw_guard);
                                println!();
                                let _ = reply.send(decision);
                                return PermissionOutcome::Resolved;
                            }
                            print!(
                                "\r\n{}Invalid choice. Select [{hint}]:{} ",
                                out_pal.yellow(),
                                out_pal.reset()
                            );
                            let _ = io::stdout().flush();
                        } else if !c.is_control() {
                            choice_buf.push(c);
                            print!("{c}");
                            let _ = io::stdout().flush();
                        }
                    }
                    _ => {}
                }
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => {
                drop(ev_stream);
                drop(raw_guard);
                let _ = reply.send(PermissionDecision::Reject);
                return PermissionOutcome::Eof;
            }
        }
    }
}

pub(super) fn choice_hint(options: &[PermissionOption]) -> String {
    if options.is_empty() {
        "y / a / n".to_string()
    } else {
        format!("1-{} / y / a / n", options.len())
    }
}
