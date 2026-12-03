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
use crate::backends::{
    all_backends, catalog_models_for, find_backend, merge_models, picker_backends,
};
use crate::config::{BackendPreset, PermissionMode};
use crate::debug_cmd::{
    ConsoleLine, ConsoleLogFilter, ConsoleThreshold, DebugCommand, console_line,
};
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
    parse_model_spec, save_repl_history, save_settings,
};
use crate::tools::WorkspaceGuard;
use crate::tools::ls::{LsArgs, run_ls};
use crate::tools::read::{ReadArgs, run_read};
use crate::tools::shell::{ShellArgs, run_shell};
use crate::tools::subagent::{SubagentArgs, run_subagent};

pub use crate::session::OutputFilter;

pub(crate) const THINKING_EMOJIS: &[&str] = &["🤔 💭", "🧠 ✨", "💡 ⚡", "🔮 💭", "✨ 🧠", "⚡ 💡"];

const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(2);
const REPL_HISTORY_LIMIT: usize = 1000;
const SUBAGENT_USAGE: &str = "Usage: /subagent <backend|role[/backend]> [--model <id>|--model=<id>] <prompt...> (roles: coder, designer, fast, custom)";

#[derive(Clone, Copy)]
struct Palette {
    enabled: bool,
}

impl Palette {
    fn for_stdout() -> Self {
        Self {
            enabled: io::stdout().is_terminal() && !no_color_env(),
        }
    }

    fn for_stderr() -> Self {
        Self {
            enabled: io::stderr().is_terminal() && !no_color_env(),
        }
    }

    fn code(self, seq: &'static str) -> &'static str {
        if self.enabled { seq } else { "" }
    }

    fn reset(self) -> &'static str {
        self.code("\x1b[0m")
    }

    fn bold(self) -> &'static str {
        self.code("\x1b[1m")
    }

    fn dim(self) -> &'static str {
        self.code("\x1b[2m")
    }

    fn red(self) -> &'static str {
        self.code("\x1b[31m")
    }

    fn green(self) -> &'static str {
        self.code("\x1b[32m")
    }

    fn yellow(self) -> &'static str {
        self.code("\x1b[33m")
    }

    fn blue(self) -> &'static str {
        self.code("\x1b[34m")
    }

    fn cyan(self) -> &'static str {
        self.code("\x1b[36m")
    }
}

fn no_color_env() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

#[derive(Default)]
struct StreamState {
    in_agent_line: bool,
    in_thought: bool,
    status_shown: bool,
}

impl StreamState {
    fn clear_status(&mut self) {
        if self.status_shown {
            eprint!("\r\x1b[2K");
            let _ = io::stderr().flush();
            self.status_shown = false;
        }
    }

    fn flush(&mut self, err_pal: Palette) {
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

enum PermissionOutcome {
    Resolved,
    Eof,
    Cancelled,
}

enum TurnOutcome {
    Done(String),
    Eof,
}

const MAX_POPUP_ROWS: usize = 8;

/// RAII guard that enables terminal raw mode and bracketed paste on entry,
/// and unconditionally restores cooked mode on drop (return, error, or panic).
struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(err) = execute!(io::stdout(), EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        Ok(Self { active: true })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let _ = execute!(io::stdout(), DisableBracketedPaste);
            let _ = disable_raw_mode();
        }
    }
}

/// Sanitize pasted or inserted text so raw tabs, newlines, and control chars
/// never desync terminal cursor column calculations.
fn sanitize_pasted_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_cr = false;
    for c in text.chars() {
        match c {
            '\t' => {
                out.push_str("    ");
                prev_cr = false;
            }
            '\r' => {
                out.push(' ');
                prev_cr = true;
            }
            '\n' => {
                if !prev_cr {
                    out.push(' ');
                }
                prev_cr = false;
            }
            c if c.is_control() => {
                prev_cr = false;
            }
            c => {
                out.push(c);
                prev_cr = false;
            }
        }
    }
    out
}

/// Terminal display width of a single Unicode scalar value (0, 1, or 2 columns).
#[cfg(test)]
pub(crate) fn char_display_width(c: char) -> usize {
    if c == '\0' || c.is_control() {
        return 0;
    }
    let mut buf = [0u8; 4];
    UnicodeWidthStr::width(c.encode_utf8(&mut buf))
}

fn grapheme_display_width(g: &str) -> usize {
    if g.chars().all(|c| c == '\0' || c.is_control()) {
        return 0;
    }
    if !g.chars().any(|c| c == '\0' || c.is_control()) {
        return UnicodeWidthStr::width(g);
    }
    let filtered: String = g
        .chars()
        .filter(|c| *c != '\0' && !c.is_control())
        .collect();
    UnicodeWidthStr::width(filtered.as_str())
}

/// Terminal display width of a string (without ANSI escape sequences).
pub(crate) fn str_display_width(s: &str) -> usize {
    s.graphemes(true).map(grapheme_display_width).sum()
}

fn advance_display_cols(mut col: usize, s: &str, term_cols: usize) -> usize {
    let cols = term_cols.max(1);
    for g in s.graphemes(true) {
        let w = grapheme_display_width(g);
        if w == 2 && cols >= 2 && (col % cols) == cols - 1 {
            col += 1;
        }
        col += w;
    }
    col
}

/// Compute `(total_rows, cursor_row, cursor_col, ends_on_col_boundary)` for a wrapped prompt + input line.
fn compute_cursor_layout(
    prompt: &str,
    buf: &str,
    cursor_byte: usize,
    term_cols: u16,
) -> (u16, u16, u16, bool) {
    let cols = term_cols.max(1) as usize;
    let clamped = cursor_byte.min(buf.len());
    let prompt_cols = advance_display_cols(0, prompt, cols);
    let cursor_total_cols = advance_display_cols(prompt_cols, &buf[..clamped], cols);
    let total_cols = advance_display_cols(cursor_total_cols, &buf[clamped..], cols);
    let total_rows = (total_cols / cols) as u16;
    let cursor_row = (cursor_total_cols / cols) as u16;
    let cursor_col = (cursor_total_cols % cols) as u16;
    let ends_on_boundary = total_cols > 0 && total_cols.is_multiple_of(cols);
    (total_rows, cursor_row, cursor_col, ends_on_boundary)
}

#[cfg(test)]
fn compute_cursor_pos(
    prompt: &str,
    buf: &str,
    cursor_byte: usize,
    term_cols: u16,
) -> (u16, u16, u16) {
    let (total_rows, cursor_row, cursor_col, _) =
        compute_cursor_layout(prompt, buf, cursor_byte, term_cols);
    (total_rows, cursor_row, cursor_col)
}

fn truncate_to_display_width(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if str_display_width(s) <= max_cols {
        return s.to_string();
    }
    let mut out = String::new();
    let mut width = 0usize;
    let target = max_cols.saturating_sub(1);
    for g in s.graphemes(true) {
        let w = grapheme_display_width(g);
        if width + w > target {
            break;
        }
        out.push_str(g);
        width += w;
    }
    out.push('…');
    out
}

#[derive(Debug, Default)]
struct LineEditor {
    buf: String,
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    draft: String,
    prev_cursor_row: u16,
    popup_dismissed: bool,
    popup_selected: usize,
    popup_touched: bool,
}

impl LineEditor {
    fn new() -> Self {
        Self::default()
    }

    fn reset_prompt(&mut self) {
        self.buf.clear();
        self.cursor = 0;
        self.history_idx = None;
        self.draft.clear();
        self.prev_cursor_row = 0;
        self.popup_dismissed = false;
        self.popup_selected = 0;
        self.popup_touched = false;
    }

    fn on_buffer_edited(&mut self) {
        self.history_idx = None;
        self.popup_dismissed = false;
        self.popup_selected = 0;
        self.popup_touched = false;
    }

    fn insert_char(&mut self, c: char) {
        if c == '\t' {
            self.insert_paste("    ");
            return;
        }
        if c.is_control() {
            return;
        }
        self.buf.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.on_buffer_edited();
    }

    fn insert_paste(&mut self, data: &str) {
        let clean = sanitize_pasted_text(data);
        if clean.is_empty() {
            return;
        }
        self.buf.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.on_buffer_edited();
    }

    fn prev_grapheme_boundary(&self) -> Option<usize> {
        if self.cursor == 0 {
            return None;
        }
        self.buf[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
    }

    fn next_grapheme_boundary(&self) -> Option<usize> {
        if self.cursor >= self.buf.len() {
            return None;
        }
        self.buf[self.cursor..]
            .grapheme_indices(true)
            .next()
            .map(|(rel, g)| self.cursor + rel + g.len())
    }

    fn move_left(&mut self) {
        if let Some(idx) = self.prev_grapheme_boundary() {
            self.cursor = idx;
        }
    }

    fn move_right(&mut self) {
        if let Some(next) = self.next_grapheme_boundary() {
            self.cursor = next;
        }
    }

    fn move_home(&mut self) {
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.cursor = self.buf.len();
    }

    fn prev_word_boundary(&self) -> usize {
        let mut idx = self.cursor;
        let before = &self.buf[..idx];
        let mut iter = before.char_indices().rev().peekable();
        while let Some(&(pos, c)) = iter.peek() {
            if c.is_whitespace() {
                idx = pos;
                iter.next();
            } else {
                break;
            }
        }
        while let Some(&(pos, c)) = iter.peek() {
            if !c.is_whitespace() {
                idx = pos;
                iter.next();
            } else {
                break;
            }
        }
        idx
    }

    fn next_word_boundary(&self) -> usize {
        let mut idx = self.cursor;
        let after = &self.buf[idx..];
        let mut iter = after.char_indices().peekable();
        while let Some(&(rel, c)) = iter.peek() {
            if c.is_whitespace() {
                idx = self.cursor + rel + c.len_utf8();
                iter.next();
            } else {
                break;
            }
        }
        while let Some(&(rel, c)) = iter.peek() {
            if !c.is_whitespace() {
                idx = self.cursor + rel + c.len_utf8();
                iter.next();
            } else {
                break;
            }
        }
        idx
    }

    fn move_word_left(&mut self) {
        self.cursor = self.prev_word_boundary();
    }

    fn move_word_right(&mut self) {
        self.cursor = self.next_word_boundary();
    }

    fn backspace(&mut self) -> bool {
        if let Some(prev) = self.prev_grapheme_boundary() {
            self.buf.drain(prev..self.cursor);
            self.cursor = prev;
            self.on_buffer_edited();
            return true;
        }
        false
    }

    fn delete_char(&mut self) -> bool {
        if let Some(next) = self.next_grapheme_boundary() {
            self.buf.drain(self.cursor..next);
            self.on_buffer_edited();
            return true;
        }
        false
    }

    fn delete_word_backward(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let target = self.prev_word_boundary();
        if target < self.cursor {
            self.buf.drain(target..self.cursor);
            self.cursor = target;
            self.on_buffer_edited();
            return true;
        }
        false
    }

    fn delete_to_start(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.buf.drain(0..self.cursor);
        self.cursor = 0;
        self.on_buffer_edited();
        true
    }

    fn delete_to_end(&mut self) -> bool {
        if self.cursor >= self.buf.len() {
            return false;
        }
        self.buf.truncate(self.cursor);
        self.on_buffer_edited();
        true
    }

    fn clear_line(&mut self) {
        self.buf.clear();
        self.cursor = 0;
        self.on_buffer_edited();
    }

    fn push_history(&mut self, line: &str) -> bool {
        if line.trim().is_empty() {
            self.history_idx = None;
            self.draft.clear();
            return false;
        }
        if self.history.last().is_some_and(|last| last == line) {
            self.history_idx = None;
            self.draft.clear();
            return false;
        }
        self.history.push(line.to_string());
        if self.history.len() > REPL_HISTORY_LIMIT {
            let drop_count = self.history.len() - REPL_HISTORY_LIMIT;
            self.history.drain(..drop_count);
        }
        self.history_idx = None;
        self.draft.clear();
        true
    }

    fn history_up(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        match self.history_idx {
            None => {
                self.draft = self.buf.clone();
                let idx = self.history.len() - 1;
                self.history_idx = Some(idx);
                self.buf = self.history[idx].clone();
            }
            Some(0) => return false,
            Some(idx) => {
                let next = idx - 1;
                self.history_idx = Some(next);
                self.buf = self.history[next].clone();
            }
        }
        self.cursor = self.buf.len();
        self.popup_dismissed = false;
        self.popup_selected = 0;
        self.popup_touched = false;
        true
    }

    fn history_down(&mut self) -> bool {
        match self.history_idx {
            None => return false,
            Some(idx) => {
                if idx + 1 < self.history.len() {
                    let next = idx + 1;
                    self.history_idx = Some(next);
                    self.buf = self.history[next].clone();
                } else {
                    self.history_idx = None;
                    self.buf = std::mem::take(&mut self.draft);
                }
            }
        }
        self.cursor = self.buf.len();
        self.popup_dismissed = false;
        self.popup_selected = 0;
        self.popup_touched = false;
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplSuggestion {
    fill: String,
    desc: String,
    takes_arg: bool,
}

struct ReplSuggestionCtx<'a> {
    backend_preset: BackendPreset,
    backend_label: &'a str,
    models: &'a SessionModels,
    settings: &'a HarnessSettings,
    active_session_id: &'a str,
    recent_sessions: &'a [SessionSummary],
}

async fn compute_repl_suggestions_for_session(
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
    let models = session.models().read().await.clone();
    let ctx = ReplSuggestionCtx {
        backend_preset: session.backend_preset(),
        backend_label,
        models: &models,
        settings: &settings,
        active_session_id: session.session_id(),
        recent_sessions: &recent_sessions,
    };
    compute_repl_suggestions(buf, &ctx)
}

fn push_grouped_model_suggestions(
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

fn compute_repl_suggestions(buf: &str, ctx: &ReplSuggestionCtx<'_>) -> Vec<ReplSuggestion> {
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
            ("/session", "List, start, or resume sessions", true),
            ("/compact", "Compact conversation into a new session", false),
            ("/settings", "Show or update harness settings", true),
            (
                "/role",
                "Set subagent role model: /role <role> <backend> <model> [reasoning]",
                true,
            ),
            ("/subagent", "Run a one-shot subagent", true),
            (
                "/primer",
                "Project primer: /primer [refresh|show|off|on]",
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

            let prefix = after_cmd.to_ascii_lowercase();
            for (sub, desc, takes_arg) in [
                ("show", "Show current settings & file path", false),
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

    out
}

/// Prints captured warnings and errors for the REPL without disturbing the prompt.
struct ConsoleLogPrinter {
    diag: Option<Diag>,
    rx: Option<broadcast::Receiver<Arc<LogRecord>>>,
    threshold: ConsoleThreshold,
    filter: ConsoleLogFilter,
    lagged: u64,
    pal: Palette,
}

impl ConsoleLogPrinter {
    /// `live` is false without a terminal; warnings then stay on plain stderr.
    fn new(diag: Option<Diag>, live: bool, pal: Palette) -> Self {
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

    fn accept(&mut self, record: &LogRecord) -> Vec<ConsoleLine> {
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
    async fn next_lines(&mut self) -> Vec<ConsoleLine> {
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
    fn print(&self, lines: &[ConsoleLine]) {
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

    fn run_debug(&mut self, rest: &str) -> anyhow::Result<String> {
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
fn install_repl_panic_hook(diag: &Diag) {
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

fn clear_editor_display(editor: &mut LineEditor) {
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

fn commit_editor_line(editor: &mut LineEditor, styled_prompt: &str) {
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

fn render_editor(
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

enum ReadLineOutcome {
    Line(String),
    Eof,
}

fn submit_editor_line(editor: &mut LineEditor, styled_prompt: &str) -> ReadLineOutcome {
    commit_editor_line(editor, styled_prompt);
    let line = std::mem::take(&mut editor.buf);
    if editor.push_history(&line) {
        let _ = save_repl_history(&editor.history, REPL_HISTORY_LIMIT);
    }
    ReadLineOutcome::Line(line)
}

#[allow(clippy::too_many_arguments)]
async fn read_interactive_line(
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

pub async fn run_repl(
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

fn spawn_stdin_reader() -> mpsc::UnboundedReceiver<Option<String>> {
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

async fn current_model_label(session: &AcpSession) -> String {
    session
        .models()
        .read()
        .await
        .current_model
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string())
}

async fn current_reasoning_label(session: &AcpSession) -> Option<String> {
    session
        .models()
        .read()
        .await
        .current_reasoning
        .clone()
        .filter(|s| !s.is_empty())
}

fn format_backend_display(backend_label: &str, remote_addr: Option<&str>) -> String {
    match remote_addr {
        Some(addr) => format!("{backend_label} (remote: {addr})"),
        None => format!("{backend_label} (local)"),
    }
}

async fn session_summary_parts(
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

fn print_connecting_banner(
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

async fn print_connected_summary(session: &AcpSession, pal: Palette) {
    let (model, reasoning_suffix, mode, builtin_policy) = session_summary_parts(session, pal).await;
    println!(
        "{}✓ Connected:{} {}{}{}  {}│{}  {}model:{} {}{}  {}│{}  {}mode:{} {}  {}│{}  {}built-ins:{} {}",
        pal.green(),
        pal.reset(),
        pal.bold(),
        session.agent_name(),
        pal.reset(),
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

async fn print_banner(
    session: &AcpSession,
    guard: &WorkspaceGuard,
    backend_label: &str,
    remote_addr: Option<&str>,
    pal: Palette,
) {
    let (model, reasoning_suffix, mode, builtin_policy) = session_summary_parts(session, pal).await;
    let backend_display = format_backend_display(backend_label, remote_addr);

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
        "  {}model:{} {}{}  {}│{}  {}mode:{} {}  {}│{}  {}built-ins:{} {}",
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

fn print_resumed_context(session: &AcpSession, pal: Palette) {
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

fn format_prompt_parts(backend_label: &str, model_display: &str, pal: Palette) -> (String, String) {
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

async fn build_prompt(session: &AcpSession, backend_label: &str, pal: Palette) -> (String, String) {
    let model = current_model_label(session).await;
    let model_display = match current_reasoning_label(session).await {
        Some(r) => format!("{model} ({r})"),
        None => model,
    };
    format_prompt_parts(backend_label, &model_display, pal)
}

async fn print_prompt(session: &AcpSession, backend_label: &str, pal: Palette) {
    let (_plain, styled) = build_prompt(session, backend_label, pal).await;
    print!("{styled}");
    let _ = io::stdout().flush();
}

enum SlashAction {
    Continue,
    Exit,
}

#[allow(clippy::too_many_arguments)]
async fn handle_slash_command(
    line: &str,
    session: &mut AcpSession,
    switcher: &SessionSwitcher,
    guard: &WorkspaceGuard,
    backend_label: &mut String,
    remote_addr: Option<&str>,
    show_thoughts: &mut bool,
    session_turns: &mut Vec<(String, String)>,
    printer: &mut ConsoleLogPrinter,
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
                tokio::select! {
                    res = run_subagent(guard, args) => match res {
                        Ok(out) => println!("{out}"),
                        Err(err) => eprintln!(
                            "{}✗ [subagent:{backend}] {err:#}{}",
                            err_pal.red(),
                            err_pal.reset()
                        ),
                    },
                    sig = tokio::signal::ctrl_c() => {
                        if sig.is_ok() {
                            eprintln!("\n{}[subagent cancelled]{}", err_pal.dim(), err_pal.reset());
                        }
                    }
                }
            }
            Err(usage) => {
                println!("{}{usage}{}", out_pal.yellow(), out_pal.reset());
            }
        },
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

fn print_help(pal: Palette) {
    println!("{}Commands & shortcuts:{}", pal.bold(), pal.reset());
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
async fn handle_session_command(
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

fn print_numbered_sessions(session: &AcpSession, limit: usize, out_pal: Palette, err_pal: Palette) {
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
async fn handle_compact_command(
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

fn mini_harness_settings_subagent_lines(settings: &HarnessSettings) -> Vec<String> {
    crate::settings::format_subagent_settings(settings)
}

fn handle_settings_command(rest: &str, out_pal: Palette, err_pal: Palette) {
    let trimmed = rest.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("show") {
        let settings = load_settings();
        let path = default_settings_path();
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
        println!("  native_compact:    {}", settings.native_compact);
        println!("  rtk_condense:      {}", settings.rtk_condense);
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
        println!("  file:              {}", path.display());
        println!(
            "{}Hint: /role <role> <backend> <model> [reasoning]  |  /settings subagent <key> <value>  |  /settings replay <key> <value>{}",
            out_pal.dim(),
            out_pal.reset()
        );
        println!(
            "{}Hint: /settings compact native on|off  |  /settings compact-model <spec>  |  /settings compact-reasoning <level>  |  /settings advisor-model <spec>  |  /settings reset{}",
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
        let mut settings = load_settings();
        let (backend, model) = parse_model_spec(arg);
        if is_advisor {
            settings.advisor_backend = backend;
            settings.advisor_model = model;
        } else {
            settings.compact_backend = backend;
            settings.compact_model = model;
        }
        match save_settings(&settings) {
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
        let mut settings = load_settings();
        settings.compact_reasoning = if matches!(
            arg.to_ascii_lowercase().as_str(),
            "default" | "none" | "clear" | "reset"
        ) {
            None
        } else {
            Some(arg.to_string())
        };
        match save_settings(&settings) {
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
        let mut settings = load_settings();
        settings.rtk_condense = enabled;
        match save_settings(&settings) {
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

    if subcmd.eq_ignore_ascii_case("role")
        || subcmd.eq_ignore_ascii_case("compact")
        || subcmd.eq_ignore_ascii_case("subagent")
        || subcmd.eq_ignore_ascii_case("replay")
    {
        let mut settings = load_settings();
        let applied = if subcmd.eq_ignore_ascii_case("role") {
            crate::settings::apply_role_command(&mut settings, arg)
        } else if subcmd.eq_ignore_ascii_case("compact") {
            crate::settings::apply_compact_setting(&mut settings, arg)
        } else if subcmd.eq_ignore_ascii_case("subagent") {
            crate::settings::apply_subagent_setting(&mut settings, arg)
        } else {
            crate::settings::apply_replay_setting(&mut settings, arg)
        };
        match applied.and_then(|msg| save_settings(&settings).map(|p| (msg, p))) {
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
        match save_settings(&settings) {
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
        "{}Usage: /settings [show | compact native on|off | rtk on|off | compact-model <spec> | compact-reasoning <level> | advisor-model <spec> | role <role> <backend> <model> [reasoning] | subagent <key> <value> | replay <key> <value> | reset]{}",
        out_pal.yellow(),
        out_pal.reset()
    );
}

fn handle_history_command(session: &AcpSession, rest: &str, out_pal: Palette, err_pal: Palette) {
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

fn compact_preview(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = collapsed.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn grouped_model_entries(
    current_preset: BackendPreset,
    live_models: &[ModelInfo],
) -> Vec<(BackendPreset, String, Vec<ModelInfo>)> {
    picker_backends()
        .into_iter()
        .map(|provider| {
            let preset = provider.preset();
            let title = if preset == BackendPreset::Agy {
                "agy / gemini".to_string()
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

async fn handle_backend_command(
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

async fn handle_model_command(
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
fn validate_reasoning_level(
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

async fn apply_repl_reasoning(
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

async fn set_repl_model(session: &AcpSession, target_id: &str, out_pal: Palette, err_pal: Palette) {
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
async fn switch_repl_backend(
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
                let _ = session.set_pending_replay_context(ctx).await;
                let _ = session.record_system_note(REPLAYED_AFTER_SWITCH_NOTE).await;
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

const REPLAYED_AFTER_SWITCH_NOTE: &str = "[Conversation context replayed after backend switch]";
const REPLAYED_AFTER_SWITCH_HINT: &str = "Note: previous conversation replayed as context (disable: /settings replay backend-switch-replay off)";

fn handle_read_command(guard: &WorkspaceGuard, rest: &str, out_pal: Palette, err_pal: Palette) {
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

async fn run_local_shell(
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

async fn handle_workers_command(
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

fn pad_cell(text: &str, width: usize) -> String {
    let cur = text.width();
    if cur >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - cur))
    }
}

fn print_workers_snapshot(snapshot: &FleetListSnapshot, server: &str, pal: Palette) {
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

async fn print_status(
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
    println!("  cwd:            {}", guard.root().display());
    println!("  mode:           {mode}");
    println!("  built-in tools: {policy}");
    println!(
        "  thoughts:       {}",
        if show_thoughts { "ON" } else { "OFF" }
    );
}

fn print_stats(session: &AcpSession, pal: Palette) {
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

#[allow(clippy::too_many_arguments)]
async fn run_agent_turn(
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

fn render_non_permission_event(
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

async fn handle_permission_prompt(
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

fn choice_hint(options: &[PermissionOption]) -> String {
    if options.is_empty() {
        "y / a / n".to_string()
    } else {
        format!("1-{} / y / a / n", options.len())
    }
}

fn parse_permission_mode_arg(input: &str) -> Option<PermissionMode> {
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

fn decision_for_option(opt: &PermissionOption) -> PermissionDecision {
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

fn split_first_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(idx) => Some((&s[..idx], &s[idx..])),
        None => Some((s, "")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_options() -> Vec<PermissionOption> {
        vec![
            PermissionOption {
                option_id: "allow_once".to_string(),
                name: "Allow once".to_string(),
                kind: "allow_once".to_string(),
            },
            PermissionOption {
                option_id: "allow_always".to_string(),
                name: "Allow always".to_string(),
                kind: "allow_always".to_string(),
            },
            PermissionOption {
                option_id: "reject_once".to_string(),
                name: "Reject".to_string(),
                kind: "reject_once".to_string(),
            },
        ]
    }

    #[test]
    fn parses_permission_choice_numeric_and_shorthands() {
        let opts = sample_options();

        assert!(matches!(
            parse_permission_choice("1", &opts),
            Some(PermissionDecision::SelectOption(ref id)) if id == "allow_once"
        ));
        assert!(matches!(
            parse_permission_choice(" 2 ", &opts),
            Some(PermissionDecision::AllowAlways(ref id)) if id == "allow_always"
        ));
        assert!(matches!(
            parse_permission_choice("3", &opts),
            Some(PermissionDecision::Reject)
        ));

        assert!(matches!(
            parse_permission_choice("y", &opts),
            Some(PermissionDecision::SelectOption(ref id)) if id == "allow_once"
        ));
        assert!(matches!(
            parse_permission_choice("YES", &opts),
            Some(PermissionDecision::SelectOption(ref id)) if id == "allow_once"
        ));
        assert!(matches!(
            parse_permission_choice("a", &opts),
            Some(PermissionDecision::AllowAlways(ref id)) if id == "allow_always"
        ));
        assert!(matches!(
            parse_permission_choice("always", &opts),
            Some(PermissionDecision::AllowAlways(ref id)) if id == "allow_always"
        ));
        assert!(matches!(
            parse_permission_choice("n", &opts),
            Some(PermissionDecision::Reject)
        ));
        assert!(matches!(
            parse_permission_choice("No", &opts),
            Some(PermissionDecision::Reject)
        ));
        assert!(matches!(
            parse_permission_choice("reject", &opts),
            Some(PermissionDecision::Reject)
        ));
    }

    #[test]
    fn parses_permission_choice_invalid_and_empty_options() {
        let opts = sample_options();
        assert!(parse_permission_choice("", &opts).is_none());
        assert!(parse_permission_choice("   ", &opts).is_none());
        assert!(parse_permission_choice("0", &opts).is_none());
        assert!(parse_permission_choice("4", &opts).is_none());
        assert!(parse_permission_choice("maybe", &opts).is_none());

        assert!(matches!(
            parse_permission_choice("y", &[]),
            Some(PermissionDecision::SelectOption(ref id)) if id == "allow_once"
        ));
        assert!(matches!(
            parse_permission_choice("a", &[]),
            Some(PermissionDecision::AllowAlways(ref id)) if id == "allow_always"
        ));
        assert!(matches!(
            parse_permission_choice("n", &[]),
            Some(PermissionDecision::Reject)
        ));
        assert!(parse_permission_choice("1", &[]).is_none());
    }

    #[test]
    fn parses_subagent_args_variants() {
        let basic = parse_subagent_args("claude summarize src/main.rs").unwrap();
        assert_eq!(basic.backend.as_deref(), Some("claude"));
        assert_eq!(basic.model, None);
        assert_eq!(basic.prompt, "summarize src/main.rs");

        let with_space_model =
            parse_subagent_args("agy --model gemini-2.5-pro inspect tests").unwrap();
        assert_eq!(with_space_model.backend.as_deref(), Some("agy"));
        assert_eq!(with_space_model.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(with_space_model.prompt, "inspect tests");

        let with_eq_model =
            parse_subagent_args("  gemini --model=gemini-2.5-flash   check Cargo.toml  ").unwrap();
        assert_eq!(with_eq_model.backend.as_deref(), Some("gemini"));
        assert_eq!(with_eq_model.model.as_deref(), Some("gemini-2.5-flash"));
        assert_eq!(with_eq_model.prompt, "check Cargo.toml");
    }

    #[test]
    fn rejects_invalid_subagent_args() {
        assert!(parse_subagent_args("").is_err());
        assert!(parse_subagent_args("   ").is_err());
        assert!(parse_subagent_args("claude").is_err());
        assert!(parse_subagent_args("claude --model").is_err());
        assert!(parse_subagent_args("claude --model opus").is_err());
        assert!(parse_subagent_args("claude --model=opus").is_err());
        assert!(parse_subagent_args("claude --model= do something").is_err());
    }

    #[test]
    fn line_editor_utf8_turkish_and_editing_shortcuts() {
        let mut ed = LineEditor::new();
        for c in "merhaba ğüşçıöİ!".chars() {
            ed.insert_char(c);
        }
        assert_eq!(ed.buf, "merhaba ğüşçıöİ!");
        assert_eq!(ed.cursor, ed.buf.len());

        // Backspace at start is a safe no-op.
        ed.move_home();
        assert_eq!(ed.cursor, 0);
        assert!(!ed.backspace());
        assert_eq!(ed.cursor, 0);
        assert_eq!(ed.buf, "merhaba ğüşçıöİ!");

        // Right/Left across multi-byte Turkish chars.
        ed.move_end();
        ed.move_left(); // before '!'
        ed.move_left(); // before 'İ'
        assert_eq!(&ed.buf[ed.cursor..], "İ!");
        assert!(ed.delete_char()); // deletes 'İ'
        assert_eq!(ed.buf, "merhaba ğüşçıö!");

        // Ctrl+W deletes previous word; Ctrl+U deletes to start; Ctrl+K deletes to end.
        ed.move_end();
        assert!(ed.delete_word_backward()); // deletes "ğüşçıö!"
        assert_eq!(ed.buf, "merhaba ");
        ed.move_left(); // before trailing space
        assert!(ed.delete_to_end());
        assert_eq!(ed.buf, "merhaba");
        ed.move_right();
        assert!(ed.delete_to_start());
        assert_eq!(ed.buf, "");
        assert_eq!(ed.cursor, 0);
    }

    #[test]
    fn line_editor_sanitizes_tabs_newlines_and_controls_on_paste() {
        let mut ed = LineEditor::new();
        ed.insert_paste("a\tb\r\nc\nd\re\x07f");
        assert_eq!(ed.buf, "a    b c d ef");
        assert_eq!(ed.cursor, ed.buf.len());
    }

    #[test]
    fn line_editor_history_preserves_draft_and_skips_dups() {
        let mut ed = LineEditor::new();
        ed.push_history("");
        ed.push_history("   ");
        ed.push_history("first");
        ed.push_history("first"); // consecutive duplicate skipped
        ed.push_history("second");
        assert_eq!(ed.history, vec!["first", "second"]);

        for c in "draft text".chars() {
            ed.insert_char(c);
        }
        assert!(ed.history_up());
        assert_eq!(ed.buf, "second");
        assert!(ed.history_up());
        assert_eq!(ed.buf, "first");
        assert!(!ed.history_up()); // already at oldest

        assert!(ed.history_down());
        assert_eq!(ed.buf, "second");
        assert!(ed.history_down()); // past newest restores draft
        assert_eq!(ed.buf, "draft text");
        assert!(!ed.history_down());
    }

    #[test]
    fn compute_repl_suggestions_covers_commands_and_submenus() {
        let models = SessionModels {
            current_model: Some("opus".to_string()),
            available: vec![
                ModelInfo {
                    id: "opus".to_string(),
                    name: "Opus 5.5".to_string(),
                    description: None,
                },
                ModelInfo {
                    id: "sonnet".to_string(),
                    name: "Sonnet 5.5".to_string(),
                    description: None,
                },
            ],
            current_reasoning: Some("high".to_string()),
            available_reasoning: Vec::new(),
            ..Default::default()
        };
        let recent_sessions = vec![
            SessionSummary {
                session_id: "sess-abc123".to_string(),
                backend: "claude".to_string(),
                agent_name: "claude".to_string(),
                cwd: ".".to_string(),
                model: Some("opus".to_string()),
                updated_at_secs: 200,
                turn_count: 4,
                preview: "refactor repl".to_string(),
            },
            SessionSummary {
                session_id: "sess-xyz789".to_string(),
                backend: "agy".to_string(),
                agent_name: "agy".to_string(),
                cwd: ".".to_string(),
                model: None,
                updated_at_secs: 100,
                turn_count: 2,
                preview: "fix tests".to_string(),
            },
        ];
        let default_settings = HarnessSettings::default();
        let ctx = ReplSuggestionCtx {
            backend_preset: BackendPreset::Claude,
            backend_label: "claude",
            models: &models,
            settings: &default_settings,
            active_session_id: "sess-abc123",
            recent_sessions: &recent_sessions,
        };

        // Top-level /m
        let top_m: Vec<String> = compute_repl_suggestions("/m", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert_eq!(top_m, vec!["/model", "/mode"]);

        // Top-level /co -> /compact
        let top_co: Vec<String> = compute_repl_suggestions("/co", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert_eq!(top_co, vec!["/compact"]);

        // Top-level /st -> /status, /stats
        let top_st: Vec<String> = compute_repl_suggestions("/st", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert_eq!(top_st, vec!["/status", "/stats"]);

        // /backend
        let backends: Vec<String> = compute_repl_suggestions("/backend ", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert!(backends.contains(&"/backend agy".to_string()));
        assert!(backends.contains(&"/backend claude".to_string()));
        assert!(backends.contains(&"/backend gemini".to_string()));

        // /model
        let model_sugs = compute_repl_suggestions("/model ", &ctx);
        let opus = model_sugs.iter().find(|s| s.fill == "/model opus").unwrap();
        assert!(opus.desc.contains('*'));
        assert!(
            model_sugs
                .iter()
                .any(|s| s.fill == "/model agy/gemini-4-neon")
        );

        // /model with a second argument: reasoning levels for the current model
        let flash_models = SessionModels {
            current_model: Some("gemini-3.8-flash".to_string()),
            current_reasoning: Some("medium".to_string()),
            ..Default::default()
        };
        let flash_ctx = ReplSuggestionCtx {
            backend_preset: BackendPreset::Agy,
            backend_label: "agy",
            models: &flash_models,
            settings: &default_settings,
            active_session_id: "sess-flash",
            recent_sessions: &[],
        };
        let model_reason: Vec<String> =
            compute_repl_suggestions("/model gemini-3.8-flash ", &flash_ctx)
                .into_iter()
                .map(|s| s.fill)
                .collect();
        assert_eq!(
            model_reason,
            vec![
                "/model gemini-3.8-flash low",
                "/model gemini-3.8-flash medium",
                "/model gemini-3.8-flash high",
            ]
        );
        let model_reason_q: Vec<String> =
            compute_repl_suggestions("/model gemini-3.8-flash h", &flash_ctx)
                .into_iter()
                .map(|s| s.fill)
                .collect();
        assert_eq!(model_reason_q, vec!["/model gemini-3.8-flash high"]);

        // /mode
        let modes: Vec<String> = compute_repl_suggestions("/mode a", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert_eq!(
            modes,
            vec![
                "/mode auto-read",
                "/mode plan",
                "/mode ask",
                "/mode auto-all"
            ]
        );

        // /session
        let sess_sugs = compute_repl_suggestions("/session ", &ctx);
        assert!(sess_sugs.iter().any(|s| s.fill == "/session new"));
        assert!(sess_sugs.iter().any(|s| s.fill == "/session list"));
        let active_sess = sess_sugs
            .iter()
            .find(|s| s.fill == "/session sess-abc123")
            .unwrap();
        assert!(active_sess.desc.contains('*'));
        assert!(sess_sugs.iter().any(|s| s.fill == "/session sess-xyz789"));

        // /settings + nested submenus
        let settings_sugs = compute_repl_suggestions("/settings ", &ctx);
        assert_eq!(
            settings_sugs
                .iter()
                .map(|s| s.fill.as_str())
                .collect::<Vec<_>>(),
            vec![
                "/settings show",
                "/settings compact-model",
                "/settings compact-reasoning",
                "/settings advisor-model",
                "/settings replay",
                "/settings reset",
            ]
        );
        let replay_keys: Vec<String> = compute_repl_suggestions("/settings replay ", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert_eq!(
            replay_keys,
            vec![
                "/settings replay backend-switch-replay",
                "/settings replay resume-chars",
                "/settings replay subagent-chars",
                "/settings replay budget-tokens",
            ]
        );
        let replay_default: Vec<String> =
            compute_repl_suggestions("/settings replay resume-chars def", &ctx)
                .into_iter()
                .map(|s| s.fill)
                .collect();
        assert_eq!(
            replay_default,
            vec!["/settings replay resume-chars default"]
        );
        let cm_sugs = compute_repl_suggestions("/settings compact-model ", &ctx);
        assert!(
            cm_sugs
                .iter()
                .any(|s| s.fill == "/settings compact-model default")
        );
        assert!(
            cm_sugs
                .iter()
                .any(|s| s.fill == "/settings compact-model opus")
        );
        assert!(
            cm_sugs
                .iter()
                .any(|s| s.fill == "/settings compact-model agy/gemini-4-neon")
        );
        let am_sugs = compute_repl_suggestions("/settings advisor-model ", &ctx);
        assert!(
            am_sugs
                .iter()
                .any(|s| s.fill == "/settings advisor-model default")
        );
        assert!(
            am_sugs
                .iter()
                .any(|s| s.fill == "/settings advisor-model opus")
        );
        assert!(
            am_sugs
                .iter()
                .any(|s| s.fill == "/settings advisor-model agy/gemini-4-neon")
        );
        let cr_sugs = compute_repl_suggestions("/settings compact-reasoning ", &ctx);
        assert!(
            cr_sugs
                .iter()
                .any(|s| s.fill == "/settings compact-reasoning default")
        );
        assert!(
            cr_sugs
                .iter()
                .any(|s| s.fill == "/settings compact-reasoning high")
        );
        assert!(
            cr_sugs
                .iter()
                .any(|s| s.fill == "/settings compact-reasoning max")
        );

        // Backend/model-specific reasoning suggestions: agy gemini-3.8-flash omits xhigh/max,
        // while compact-reasoning follows compact_backend/compact_model override when configured.
        let flash_cr: Vec<String> =
            compute_repl_suggestions("/settings compact-reasoning ", &flash_ctx)
                .into_iter()
                .map(|s| s.fill)
                .collect();
        assert_eq!(
            flash_cr,
            vec![
                "/settings compact-reasoning default",
                "/settings compact-reasoning low",
                "/settings compact-reasoning medium",
                "/settings compact-reasoning high",
            ]
        );
        let compact_claude_settings = HarnessSettings {
            compact_backend: Some("claude".to_string()),
            compact_model: Some("opus".to_string()),
            ..Default::default()
        };
        let compact_override_ctx = ReplSuggestionCtx {
            settings: &compact_claude_settings,
            ..flash_ctx
        };
        let override_cr: Vec<String> =
            compute_repl_suggestions("/settings compact-reasoning ", &compact_override_ctx)
                .into_iter()
                .map(|s| s.fill)
                .collect();
        assert!(override_cr.contains(&"/settings compact-reasoning max".to_string()));

        // /subagent
        let subs: Vec<String> = compute_repl_suggestions("/subagent c", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert!(subs.contains(&"/subagent claude".to_string()));
        assert!(compute_repl_suggestions("/subagent claude ", &ctx).is_empty());

        // /workers and /fleet
        let top_w: Vec<String> = compute_repl_suggestions("/w", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert_eq!(top_w, vec!["/workers"]);
        let worker_sugs: Vec<String> = compute_repl_suggestions("/workers ", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert!(worker_sugs.contains(&"/workers all".to_string()));
        assert!(worker_sugs.contains(&"/workers tag:".to_string()));
        let fleet_sugs: Vec<String> = compute_repl_suggestions("/fleet ", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
        assert!(fleet_sugs.contains(&"/fleet all".to_string()));
    }

    #[test]
    fn display_width_and_wrapped_cursor_pos_with_turkish_chars() {
        assert_eq!(char_display_width('ğ'), 1);
        assert_eq!(char_display_width('İ'), 1);
        assert_eq!(char_display_width('\u{0307}'), 0);
        assert_eq!(str_display_width("ğüşçıöİ"), 7);
        assert_eq!(str_display_width("claude[opus] ❯ "), 15);

        // Prompt width 15 + 10 Turkish/ASCII chars = 25 total on a 20-col terminal:
        // row 1, col 5.
        let (plain, _) = format_prompt_parts("claude", "opus", Palette { enabled: false });
        let buf = "ğüşçıöİabc";
        let (total_rows, cursor_row, cursor_col) = compute_cursor_pos(&plain, buf, buf.len(), 20);
        assert_eq!(total_rows, 1);
        assert_eq!(cursor_row, 1);
        assert_eq!(cursor_col, 5);

        // Exact boundary wrap: 15 + 5 = 20 cols -> row 1, col 0.
        let exact = "ğüşçı";
        let (t2, r2, c2) = compute_cursor_pos(&plain, exact, exact.len(), 20);
        assert_eq!((t2, r2, c2), (1, 1, 0));

        // Cursor in middle of wrapped line (after "ğüş"): 15 + 3 = 18 -> row 0, col 18.
        let mid = "ğüş".len();
        let (t3, r3, c3) = compute_cursor_pos(&plain, buf, mid, 20);
        assert_eq!((t3, r3, c3), (1, 0, 18));
    }

    #[test]
    fn line_editor_grapheme_cluster_width_movement_and_deletion() {
        // Compound ZWJ emoji, combining accent, and regional indicator flag.
        assert_eq!(str_display_width("a👩‍💻b"), 4);
        assert_eq!(str_display_width("e\u{0301}"), 1);
        assert_eq!(str_display_width("🇹🇷"), 2);

        let mut ed = LineEditor::new();
        ed.insert_paste("a👩‍💻b");
        assert_eq!(ed.buf, "a👩‍💻b");
        assert_eq!(ed.cursor, ed.buf.len());

        // Stepping left moves across 'b', then the entire "👩‍💻" grapheme, then 'a'.
        ed.move_left();
        assert_eq!(&ed.buf[ed.cursor..], "b");
        ed.move_left();
        assert_eq!(&ed.buf[ed.cursor..], "👩‍💻b");
        ed.move_left();
        assert_eq!(ed.cursor, 0);

        // Stepping right past 'a' and deleting deletes the entire "👩‍💻" cluster at once.
        ed.move_right();
        assert_eq!(&ed.buf[ed.cursor..], "👩‍💻b");
        assert!(ed.delete_char());
        assert_eq!(ed.buf, "ab");
        assert_eq!(ed.cursor, 1);

        // Combining mark grapheme cluster ("e\u{0301}") moves and backspaces as one unit.
        ed.clear_line();
        ed.insert_paste("xe\u{0301}y");
        ed.move_left(); // before 'y'
        assert_eq!(&ed.buf[ed.cursor..], "y");
        assert!(ed.backspace()); // removes "e\u{0301}" in a single backspace
        assert_eq!(ed.buf, "xy");
        assert_eq!(ed.cursor, 1);

        // Flag grapheme cluster ("🇹🇷") deletes as a single unit.
        ed.clear_line();
        ed.insert_paste("🇹🇷!");
        ed.move_left(); // before '!'
        assert!(ed.backspace());
        assert_eq!(ed.buf, "!");
        assert_eq!(ed.cursor, 0);
    }

    #[test]
    fn parse_subagent_args_accepts_role_spec_in_backend_slot() {
        let args = parse_subagent_args("coder/claude fix the bug").unwrap();
        assert_eq!(args.backend.as_deref(), Some("coder/claude"));
        let sel = crate::tools::roles::resolve_role(
            args.role.as_deref(),
            args.backend.as_deref(),
            None,
            None,
            false,
            &HarnessSettings::default(),
            &|_| true,
        )
        .unwrap();
        assert_eq!(
            (sel.role.as_str(), sel.model.as_deref()),
            ("coder", Some("sonnet"))
        );
    }
}
