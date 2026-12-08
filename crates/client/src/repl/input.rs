use super::*;

/// Prints captured warnings and errors for the REPL without disturbing the prompt.
pub(super) struct ConsoleLogPrinter {
    pub(super) diag: Option<Diag>,
    pub(super) rx: Option<broadcast::Receiver<Arc<LogRecord>>>,
    pub(super) threshold: ConsoleThreshold,
    pub(super) filter: ConsoleLogFilter,
    pub(super) lagged: u64,
    pub(super) pal: Palette,
}

impl ConsoleLogPrinter {
    /// `live` is false without a terminal; warnings then stay on plain stderr.
    pub(super) fn new(diag: Option<Diag>, live: bool, pal: Palette) -> Self {
        let rx = diag.as_ref().filter(|_| live).map(|d| d.store.subscribe());
        if rx.is_some() {
            harness_core::console::set_owned(true);
        }
        Self {
            diag,
            rx,
            threshold: ConsoleThreshold::default(),
            filter: ConsoleLogFilter::default(),
            lagged: 0,
            pal,
        }
    }

    pub(super) fn accept(&mut self, record: &LogRecord) -> Vec<ConsoleLine> {
        // `mh::repl` events are already reported to the user where they happen, and the
        // panic hook chains to the default hook which prints.
        if !self.threshold.allows(record.level)
            || record.target == "mh::repl"
            || record.target == "mh::panic"
        {
            return Vec::new();
        }
        self.filter.push(console_line(record), Instant::now())
    }

    /// Waits until there is something to print. Cancel safe.
    pub(super) async fn next_lines(&mut self) -> Vec<ConsoleLine> {
        loop {
            let Some(rx) = self.rx.as_mut() else {
                return std::future::pending().await;
            };
            let deadline = self.filter.next_deadline();
            let flush_at = tokio::time::Instant::from_std(deadline.unwrap_or_else(Instant::now));
            let lines = tokio::select! {
                received = rx.recv() => match received {
                    Ok(record) => self.accept(&record),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        self.lagged += n;
                        Vec::new()
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        self.rx = None;
                        Vec::new()
                    }
                },
                _ = tokio::time::sleep_until(flush_at), if deadline.is_some() => {
                    self.filter.flush_due(Instant::now())
                }
            };
            if !lines.is_empty() {
                return lines;
            }
        }
    }

    /// Writes with explicit `\r\n` so output is correct in raw mode too.
    pub(super) fn print(&self, lines: &[ConsoleLine]) {
        let mut err = io::stderr().lock();
        for line in lines {
            let color = if line.level == LogLevel::Error {
                self.pal.red()
            } else {
                self.pal.yellow()
            };
            let _ = write!(err, "{color}{}{}\r\n", line.text, self.pal.reset());
        }
        let _ = err.flush();
    }

    pub(super) fn run_debug(&mut self, rest: &str) -> anyhow::Result<String> {
        let command = DebugCommand::parse(rest)?;
        let diag = self.diag.as_ref().context(
            "diagnostics unavailable: another tracing subscriber is installed in this process",
        )?;
        command.execute(
            diag,
            &mut self.threshold,
            self.filter.suppressed_total() + self.lagged,
        )
    }
}

impl Drop for ConsoleLogPrinter {
    /// Shows what is still queued (e.g. when connecting failed) and releases the console.
    fn drop(&mut self) {
        let Some(mut rx) = self.rx.take() else {
            return;
        };
        let mut lines = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(record) => lines.extend(self.accept(&record)),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
        lines.extend(self.filter.flush_all(Instant::now()));
        self.print(&lines);
        harness_core::console::set_owned(false);
    }
}

/// Restores the terminal before a panic is reported, once per process.
pub(super) fn install_repl_panic_hook(diag: &Diag) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        harness_diag::install_panic_hook(diag.store.clone(), || {
            if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), DisableBracketedPaste);
                eprint!("\r\n");
            }
            eprintln!("mini_harness crashed; details follow.");
        });
    });
}

pub(super) fn clear_editor_display(editor: &mut LineEditor) {
    let mut out = String::new();
    if editor.prev_cursor_row > 0 {
        let _ = write!(out, "\x1b[{}A", editor.prev_cursor_row);
    }
    out.push_str("\r\x1b[J");
    let mut stdout = io::stdout();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
    editor.prev_cursor_row = 0;
}

pub(super) fn commit_editor_line(editor: &mut LineEditor, styled_prompt: &str) {
    let mut out = String::new();
    if editor.prev_cursor_row > 0 {
        let _ = write!(out, "\x1b[{}A", editor.prev_cursor_row);
    }
    out.push_str("\r\x1b[J");
    out.push_str(styled_prompt);
    out.push_str(&editor.buf);
    out.push_str("\r\n");
    let mut stdout = io::stdout();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
    editor.prev_cursor_row = 0;
}

pub(super) fn render_editor(
    editor: &mut LineEditor,
    plain_prompt: &str,
    styled_prompt: &str,
    suggestions: &[ReplSuggestion],
    pal: Palette,
) {
    let (term_cols, term_rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let cols = term_cols.max(1) as usize;

    let mut out = String::with_capacity(256);
    if editor.prev_cursor_row > 0 {
        let _ = write!(out, "\x1b[{}A", editor.prev_cursor_row);
    }
    out.push_str("\r\x1b[J");
    out.push_str(styled_prompt);
    out.push_str(&editor.buf);

    let (total_rows, cursor_row, cursor_col, ends_on_boundary) =
        compute_cursor_layout(plain_prompt, &editor.buf, editor.cursor, term_cols);

    // Normalize pending-wrap state when text ends on an exact terminal column boundary.
    if ends_on_boundary {
        out.push_str(" \x08");
    }

    let mut popup_rows = 0u16;
    if !suggestions.is_empty() {
        let max_rows = MAX_POPUP_ROWS.min(term_rows.saturating_sub(2).max(1) as usize);
        let total = suggestions.len();
        let visible_count = total.min(max_rows);
        let selected = editor.popup_selected.min(total.saturating_sub(1));
        let window_start = if selected >= visible_count {
            selected + 1 - visible_count
        } else {
            0
        };
        let window_end = (window_start + visible_count).min(total);
        let max_line_cols = cols.saturating_sub(2).max(1);

        for (offset, item) in suggestions[window_start..window_end].iter().enumerate() {
            let abs_idx = window_start + offset;
            let is_selected = abs_idx == selected;
            let marker = if is_selected { "▸ " } else { "  " };
            let raw_line = format!("{marker}{}  — {}", item.fill, item.desc);
            let truncated = truncate_to_display_width(&raw_line, max_line_cols);
            out.push_str("\r\n");
            if is_selected {
                if pal.enabled {
                    let _ = write!(out, "\x1b[7;36m{truncated}\x1b[0m");
                } else {
                    out.push_str(&truncated);
                }
            } else if pal.enabled {
                let marker_fill = format!("{marker}{}", item.fill);
                let marker_fill_w = str_display_width(&marker_fill);
                if marker_fill_w >= max_line_cols {
                    out.push_str(&truncated);
                } else {
                    let desc_part = truncate_to_display_width(
                        &format!("  — {}", item.desc),
                        max_line_cols - marker_fill_w,
                    );
                    let _ = write!(out, "{marker_fill}\x1b[2m{desc_part}\x1b[0m");
                }
            } else {
                out.push_str(&truncated);
            }
            popup_rows += 1;
        }
    }

    let up = (total_rows + popup_rows).saturating_sub(cursor_row);
    if up > 0 {
        let _ = write!(out, "\x1b[{up}A");
    }
    out.push('\r');
    if cursor_col > 0 {
        let _ = write!(out, "\x1b[{cursor_col}C");
    }

    editor.prev_cursor_row = cursor_row;

    let mut stdout = io::stdout();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

pub(super) enum ReadLineOutcome {
    Line(String),
    Eof,
}

pub(super) fn submit_editor_line(editor: &mut LineEditor, styled_prompt: &str) -> ReadLineOutcome {
    commit_editor_line(editor, styled_prompt);
    let line = std::mem::take(&mut editor.buf);
    if editor.push_history(&line) {
        let _ = save_repl_history(&editor.history, REPL_HISTORY_LIMIT);
    }
    ReadLineOutcome::Line(line)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn read_interactive_line(
    editor: &mut LineEditor,
    session: &mut AcpSession,
    backend_label: &str,
    events: &mut mpsc::UnboundedReceiver<HarnessEvent>,
    events_open: &mut bool,
    idle_state: &mut StreamState,
    show_thoughts: bool,
    printer: &mut ConsoleLogPrinter,
    out_pal: Palette,
    err_pal: Palette,
) -> anyhow::Result<ReadLineOutcome> {
    editor.reset_prompt();

    'outer: loop {
        let (plain_prompt, styled_prompt) = build_prompt(session, backend_label, out_pal).await;
        let raw_guard = RawModeGuard::enter()?;
        let mut ev_stream = EventStream::new();

        let mut suggestions =
            compute_repl_suggestions_for_session(&editor.buf, session, backend_label).await;
        if !suggestions.is_empty() && editor.popup_selected >= suggestions.len() {
            editor.popup_selected = 0;
        }
        let mut popup_open = !suggestions.is_empty() && !editor.popup_dismissed;
        render_editor(
            editor,
            &plain_prompt,
            &styled_prompt,
            if popup_open { &suggestions } else { &[] },
            out_pal,
        );

        loop {
            tokio::select! {
                maybe_term = ev_stream.next() => {
                    match maybe_term {
                        Some(Ok(Event::Resize(_, _))) => {
                            render_editor(
                                editor,
                                &plain_prompt,
                                &styled_prompt,
                                if popup_open { &suggestions } else { &[] },
                                out_pal,
                            );
                        }
                        Some(Ok(Event::Paste(data))) => {
                            editor.insert_paste(&data);
                            suggestions = compute_repl_suggestions_for_session(
                                &editor.buf,
                                session,
                                backend_label,
                            )
                            .await;
                            popup_open = !suggestions.is_empty() && !editor.popup_dismissed;
                            render_editor(
                                editor,
                                &plain_prompt,
                                &styled_prompt,
                                if popup_open { &suggestions } else { &[] },
                                out_pal,
                            );
                        }
                        Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                            let alt = key.modifiers.contains(KeyModifiers::ALT);
                            let mut changed = false;

                            match key.code {
                                KeyCode::Char('c') if ctrl => {
                                    if !editor.buf.is_empty() {
                                        editor.clear_line();
                                        changed = true;
                                    } else {
                                        clear_editor_display(editor);
                                        drop(ev_stream);
                                        drop(raw_guard);
                                        println!(
                                            "{}Use /exit, /quit, or Ctrl+D to exit.{}",
                                            out_pal.dim(),
                                            out_pal.reset()
                                        );
                                        continue 'outer;
                                    }
                                }
                                KeyCode::Char('d') if ctrl => {
                                    if editor.buf.is_empty() {
                                        clear_editor_display(editor);
                                        drop(ev_stream);
                                        drop(raw_guard);
                                        return Ok(ReadLineOutcome::Eof);
                                    } else {
                                        changed = editor.delete_char();
                                    }
                                }
                                KeyCode::Char('l') if ctrl => {
                                    let mut stdout = io::stdout();
                                    let _ = stdout.write_all(b"\x1b[2J\x1b[H");
                                    let _ = stdout.flush();
                                    editor.prev_cursor_row = 0;
                                    changed = true;
                                }
                                KeyCode::Char('a') if ctrl => {
                                    editor.move_home();
                                    changed = true;
                                }
                                KeyCode::Char('e') if ctrl => {
                                    editor.move_end();
                                    changed = true;
                                }
                                KeyCode::Char('w') if ctrl => {
                                    changed = editor.delete_word_backward();
                                }
                                KeyCode::Char('u') if ctrl => {
                                    changed = editor.delete_to_start();
                                }
                                KeyCode::Char('k') if ctrl => {
                                    changed = editor.delete_to_end();
                                }
                                KeyCode::Home => {
                                    editor.move_home();
                                    changed = true;
                                }
                                KeyCode::End => {
                                    editor.move_end();
                                    changed = true;
                                }
                                KeyCode::Left if ctrl => {
                                    editor.move_word_left();
                                    changed = true;
                                }
                                KeyCode::Right if ctrl => {
                                    editor.move_word_right();
                                    changed = true;
                                }
                                KeyCode::Left => {
                                    editor.move_left();
                                    changed = true;
                                }
                                KeyCode::Right => {
                                    editor.move_right();
                                    changed = true;
                                }
                                KeyCode::Backspace => {
                                    changed = editor.backspace();
                                }
                                KeyCode::Delete => {
                                    changed = editor.delete_char();
                                }
                                KeyCode::Esc if popup_open => {
                                    editor.popup_dismissed = true;
                                    editor.popup_touched = false;
                                    changed = true;
                                }
                                KeyCode::Tab if !suggestions.is_empty() => {
                                    if !popup_open {
                                        editor.popup_dismissed = false;
                                        editor.popup_selected = 0;
                                    } else {
                                        editor.popup_selected =
                                            (editor.popup_selected + 1) % suggestions.len();
                                    }
                                    editor.popup_touched = true;
                                    changed = true;
                                }
                                KeyCode::BackTab if !suggestions.is_empty() => {
                                    if !popup_open {
                                        editor.popup_dismissed = false;
                                        editor.popup_selected = suggestions.len() - 1;
                                    } else {
                                        editor.popup_selected = (editor.popup_selected
                                            + suggestions.len()
                                            - 1)
                                            % suggestions.len();
                                    }
                                    editor.popup_touched = true;
                                    changed = true;
                                }
                                KeyCode::Up => {
                                    if popup_open {
                                        editor.popup_selected = (editor.popup_selected
                                            + suggestions.len()
                                            - 1)
                                            % suggestions.len();
                                        editor.popup_touched = true;
                                        changed = true;
                                    } else {
                                        changed = editor.history_up();
                                    }
                                }
                                KeyCode::Down => {
                                    if popup_open {
                                        editor.popup_selected =
                                            (editor.popup_selected + 1) % suggestions.len();
                                        editor.popup_touched = true;
                                        changed = true;
                                    } else {
                                        changed = editor.history_down();
                                    }
                                }
                                KeyCode::Char(' ') if !ctrl && !alt => {
                                    if popup_open {
                                        let sel = &suggestions
                                            [editor.popup_selected.min(suggestions.len() - 1)];
                                        let is_top_level =
                                            !editor.buf.trim_start().chars().any(char::is_whitespace);
                                        if is_top_level || sel.takes_arg {
                                            editor.buf = format!("{} ", sel.fill);
                                            editor.cursor = editor.buf.len();
                                            editor.on_buffer_edited();
                                        } else {
                                            editor.buf = sel.fill.clone();
                                            editor.cursor = editor.buf.len();
                                            editor.history_idx = None;
                                            editor.popup_dismissed = true;
                                            editor.popup_touched = false;
                                            editor.popup_selected = 0;
                                        }
                                    } else {
                                        editor.insert_char(' ');
                                    }
                                    changed = true;
                                }
                                KeyCode::Enter => {
                                    if popup_open {
                                        let trimmed = editor.buf.trim_start();
                                        let is_incomplete_top = !trimmed
                                            .chars()
                                            .any(char::is_whitespace)
                                            && !suggestions
                                                .iter()
                                                .any(|s| s.fill.eq_ignore_ascii_case(trimmed));
                                        if editor.popup_touched || is_incomplete_top {
                                            let sel = &suggestions
                                                [editor.popup_selected.min(suggestions.len() - 1)];
                                            if sel.takes_arg {
                                                editor.buf = format!("{} ", sel.fill);
                                                editor.cursor = editor.buf.len();
                                                editor.on_buffer_edited();
                                                changed = true;
                                            } else {
                                                editor.buf = sel.fill.clone();
                                                editor.cursor = editor.buf.len();
                                                drop(ev_stream);
                                                drop(raw_guard);
                                                return Ok(submit_editor_line(editor, &styled_prompt));
                                            }
                                        } else {
                                            drop(ev_stream);
                                            drop(raw_guard);
                                            return Ok(submit_editor_line(editor, &styled_prompt));
                                        }
                                    } else {
                                        drop(ev_stream);
                                        drop(raw_guard);
                                        return Ok(submit_editor_line(editor, &styled_prompt));
                                    }
                                }
                                KeyCode::Char(c) if !ctrl && !alt => {
                                    editor.insert_char(c);
                                    changed = true;
                                }
                                _ => {}
                            }

                            if changed {
                                suggestions = compute_repl_suggestions_for_session(
                                    &editor.buf,
                                    session,
                                    backend_label,
                                )
                                .await;
                                if !suggestions.is_empty()
                                    && editor.popup_selected >= suggestions.len()
                                {
                                    editor.popup_selected = 0;
                                }
                                popup_open = !suggestions.is_empty() && !editor.popup_dismissed;
                                render_editor(
                                    editor,
                                    &plain_prompt,
                                    &styled_prompt,
                                    if popup_open { &suggestions } else { &[] },
                                    out_pal,
                                );
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(err)) => {
                            clear_editor_display(editor);
                            drop(ev_stream);
                            drop(raw_guard);
                            return Err(err.into());
                        }
                        None => {
                            clear_editor_display(editor);
                            drop(ev_stream);
                            drop(raw_guard);
                            return Ok(ReadLineOutcome::Eof);
                        }
                    }
                }
                lines = printer.next_lines() => {
                    clear_editor_display(editor);
                    printer.print(&lines);
                    render_editor(
                        editor,
                        &plain_prompt,
                        &styled_prompt,
                        if popup_open { &suggestions } else { &[] },
                        out_pal,
                    );
                }
                maybe_ev = events.recv(), if *events_open => {
                    clear_editor_display(editor);
                    drop(ev_stream);
                    drop(raw_guard);
                    match maybe_ev {
                        Some(HarnessEvent::PermissionPrompt(pending)) => {
                            match handle_permission_prompt(pending, None, out_pal, err_pal).await {
                                PermissionOutcome::Resolved => {}
                                PermissionOutcome::Cancelled => {
                                    let _ = session.cancel().await;
                                }
                                PermissionOutcome::Eof => {
                                    return Ok(ReadLineOutcome::Eof);
                                }
                            }
                        }
                        Some(ev) => {
                            render_non_permission_event(ev, show_thoughts, idle_state, err_pal);
                            idle_state.flush(err_pal);
                        }
                        None => {
                            *events_open = false;
                        }
                    }
                    continue 'outer;
                }
            }
        }
    }
}
pub(super) fn spawn_stdin_reader() -> mpsc::UnboundedReceiver<Option<String>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = std::thread::Builder::new()
        .name("repl-stdin".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut buf = String::new();
            loop {
                buf.clear();
                match reader.read_line(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(None);
                        break;
                    }
                    Ok(_) => {
                        let line = buf.trim_end_matches(['\r', '\n']).to_string();
                        if tx.send(Some(line)).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    rx
}
